// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0trx.cc, storage/innobase/include/trx0trx.h.
//! Transactions: beginning, committing, preparing, and finding those that a crash interrupted.
//!
//! A [`trx_t`] belongs to its thread. What others may see of it is in its [`trx_shared_t`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering::*};
use std::time::Duration;

use parking_lot::RwLock;

use crate::db0err::*;
use crate::dict0mem::{dict_table_def, dict_table_state};
use crate::fsp0types::*;
use crate::fts0fts::*;
use crate::lock0lock::*;
use crate::log0log::*;
use crate::mtr0mtr::*;
use crate::read0read::*;
use crate::srv0srv::*;
use crate::sync0sync::*;
use crate::trx0purge::*;
use crate::trx0rseg::*;
use crate::trx0sys::*;
use crate::trx0undo::*;
use crate::undo::*;
use crate::univ::*;

pub type trx_state_t = u8;
pub const TRX_STATE_NOT_STARTED: trx_state_t = 0;
pub const TRX_STATE_ACTIVE: trx_state_t = 2;
pub const TRX_STATE_PREPARED: trx_state_t = 3;
pub const TRX_STATE_COMMITTED_IN_MEMORY: trx_state_t = 4;

/// `innodb_flush_log_at_trx_commit`
pub static srv_flush_log_at_trx_commit: AtomicU8 = AtomicU8::new(1);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum isolation_level_t {
    READ_UNCOMMITTED,
    READ_COMMITTED,
    #[default]
    REPEATABLE_READ,
    SERIALIZABLE,
}
pub use isolation_level_t::*;

/// Seconds since 1970
pub fn unix_time() -> i64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_secs() as i64)
}

pub struct trx_shared_t {
    pub id: AtomicU64,
    state: AtomicU8,
    /// `KILL`: a wait for a lock ends.
    pub killed: AtomicBool,
    /// `trx_t::undo_no`: with the number of locks it says how much a rollback would have to undo.
    pub undo_no: AtomicU64,
    /// READ COMMITTED or less
    pub skip_gap_locks: AtomicBool,
    /// Until the end of the statement gaps are locked even then: a duplicate was looked for.
    pub inherit_all: AtomicBool,
    /// When the transaction and its wait for a lock began, in seconds since 1970
    pub start_time: AtomicI64,
    pub wait_started: AtomicI64,
    /// `trx_t::isolation_level`, for others to see
    pub isolation_level: AtomicU8,
    pub wait_cond: ib_cond_t,
}

impl trx_shared_t {
    pub fn state(&self) -> trx_state_t {
        self.state.load(Acquire)
    }
}

/// The undo logs of a transaction in one rollback segment
#[derive(Default)]
pub struct trx_undo_ptr_t {
    pub rseg: Option<rseg_ref_t>,
    pub insert_undo: Option<trx_undo_t>,
    pub update_undo: Option<trx_undo_t>,
}

impl trx_undo_ptr_t {
    pub fn is_updated(&self) -> bool {
        self.insert_undo.is_some() || self.update_undo.is_some()
    }

    fn logs(&mut self) -> impl Iterator<Item = &mut trx_undo_t> {
        [&mut self.insert_undo, &mut self.update_undo].into_iter().flatten()
    }
}

/// Places in `trx_t::rsegs`: undo logs with redo, and those of temporary tables, which need none
pub const M_REDO: usize = 0;
pub const M_NOREDO: usize = 1;

/// `trx_named_savept_t`
pub struct trx_named_savept_t {
    pub name: String,
    pub least_undo_no: undo_no_t,
    pub mysql_binlog_cache_pos: i64,
}

/// The session whose transaction it is
pub trait trx_owner_t: Send + Sync {
    /// `thd_killed`
    fn is_killed(&self) -> bool;
    /// A wait for a lock begins: until [`trx_owner_t::wait_ends`] a kill calls `lock_trx_kill`.
    fn wait_begins(&self);
    fn wait_ends(&self);
}

pub struct trx_t {
    pub shared: Arc<trx_shared_t>,
    /// 0 until the transaction changes something
    pub id: trx_id_t,
    /// Number of the next undo record
    pub undo_no: undo_no_t,
    pub rsegs: [trx_undo_ptr_t; 2],
    /// `undo_no` when the statement began
    pub last_sql_stat_start: undo_no_t,
    pub trx_savepoints: Vec<trx_named_savept_t>,
    /// The tables with changed rows, for `update_time`
    mod_tables: Vec<Arc<dict_table_state>>,
    pub(crate) undo_buf: Vec<u8>,
    pub read_view: Option<Arc<ReadView>>,
    pub isolation_level: isolation_level_t,
    pub is_recovered: bool,
    /// REPLACE or ON DUPLICATE KEY UPDATE: the row that is in the way will be changed.
    pub allow_duplicates: bool,
    /// `innodb_lock_wait_timeout`
    pub lock_wait_timeout: Duration,
    /// The index with the duplicate of the last `DB_DUPLICATE_KEY`
    pub error_index: Option<index_id_t>,
    /// End of the redo of the last commit
    pub commit_lsn: lsn_t,
    /// `HA_IGNORE_DURABILITY`: the binary log flushes the redo log itself, and brings the transaction back after a crash.
    pub ignore_durability: bool,
    /// `mysql_thd`
    pub owner: Option<Box<dyn trx_owner_t>>,
    /// What it has done to documents of FULLTEXT indexes
    pub fts_trx: Option<Box<fts_trx_t>>,
}

impl Default for trx_t {
    fn default() -> Self {
        Self::new()
    }
}

impl trx_t {
    pub fn new() -> Self {
        trx_t {
            shared: Arc::new(trx_shared_t {
                id: AtomicU64::new(0),
                state: AtomicU8::new(TRX_STATE_NOT_STARTED),
                killed: AtomicBool::new(false),
                undo_no: AtomicU64::new(0),
                skip_gap_locks: AtomicBool::new(false),
                inherit_all: AtomicBool::new(false),
                start_time: AtomicI64::new(0),
                wait_started: AtomicI64::new(0),
                isolation_level: AtomicU8::new(0),
                wait_cond: ib_cond_t::new(),
            }),
            id: 0,
            undo_no: 0,
            rsegs: Default::default(),
            last_sql_stat_start: 0,
            trx_savepoints: Vec::new(),
            mod_tables: Vec::new(),
            undo_buf: Vec::new(),
            read_view: None,
            isolation_level: REPEATABLE_READ,
            owner: None,
            is_recovered: false,
            allow_duplicates: false,
            lock_wait_timeout: Duration::from_secs(50),
            error_index: None,
            commit_lsn: 0,
            ignore_durability: false,
            fts_trx: None,
        }
    }

    pub fn state(&self) -> trx_state_t {
        self.shared.state()
    }

    /// The transaction and the number of its last undo record, as pages of external values remember who wrote them
    pub fn last_undo(&self) -> (trx_id_t, undo_no_t) {
        (self.id, self.undo_no.wrapping_sub(1))
    }

    /// `trx_start_if_not_started`. With `read_write` the transaction gets its number; otherwise with its first change.
    pub fn start_if_not_started(&mut self, read_write: bool) -> DbResult<()> {
        if self.state() == TRX_STATE_NOT_STARTED {
            self.undo_no = 0;
            self.last_sql_stat_start = 0;
            self.shared.undo_no.store(0, Relaxed);
            self.shared.start_time.store(unix_time(), Relaxed);
            self.shared.isolation_level.store(self.isolation_level as u8, Relaxed);
            self.shared
                .skip_gap_locks
                .store(self.isolation_level <= READ_COMMITTED, Relaxed);
            self.shared.state.store(TRX_STATE_ACTIVE, Release);
        }
        if read_write && self.id == 0 && !srv_read_only_mode() {
            // `trx_set_rw_mode`
            // No rollback segment was read, and nothing is written that would need one.
            if srv_force_recovery() < SRV_FORCE_NO_UNDO_LOG_SCAN {
                self.rsegs[M_REDO].rseg = Some(undo_spaces().get_next_redo_rseg()?);
            }
            self.id = trx_sys().register(&self.shared);
        }
        Ok(())
    }

    /// The rollback segment for changes of temporary tables or of others
    pub(crate) fn rseg(&mut self, which: usize) -> DbResult<rseg_ref_t> {
        if which == M_NOREDO && self.rsegs[which].rseg.is_none() {
            // `trx_assign_rseg_temp`
            self.rsegs[which].rseg = Some(trx_sys().assign_temp_rseg()?);
        }
        self.rsegs[which].rseg.clone().ok_or(dberr_t::DB_ERROR)
    }

    /// `trx_mark_sql_stat_end`: a statement is over, or begins.
    pub fn mark_sql_stat_end(&mut self) {
        self.last_sql_stat_start = self.undo_no;
        self.shared.inherit_all.store(false, Relaxed);
        if let Some(f) = &mut self.fts_trx {
            f.laststmt_refresh();
        }
    }

    /// `trx_is_rseg_updated`
    pub fn is_rseg_updated(&self) -> bool {
        self.rsegs.iter().any(trx_undo_ptr_t::is_updated)
    }

    /// `trx_is_started`
    pub fn is_started(&self) -> bool {
        self.state() != TRX_STATE_NOT_STARTED
    }

    /// `trx_is_interrupted`
    pub fn is_interrupted(&self) -> bool {
        self.owner.as_ref().is_some_and(|o| o.is_killed())
    }

    /// `trx_assign_read_view`
    pub fn assign_read_view(&mut self) -> Arc<ReadView> {
        self.read_view
            .get_or_insert_with(|| trx_sys().view_open(self.id))
            .clone()
    }

    /// At the end of a statement with READ COMMITTED
    pub fn close_read_view(&mut self) {
        if let Some(v) = self.read_view.take() {
            trx_sys().view_close(&v);
        }
    }

    /// Whether a consistent read of this transaction sees changes of transaction `id`
    #[inline]
    pub fn sees(&self, view: &ReadView, id: trx_id_t) -> bool {
        id == self.id && id != 0 || view.changes_visible(id)
    }

    /// `mod_tables.insert`
    #[inline]
    pub(crate) fn modifies(&mut self, table: &dict_table_def) {
        let state = &table.state;
        let is_last = self.mod_tables.last().is_some_and(|t| Arc::ptr_eq(t, state));
        // `skip_alter_undo`: an ALTER TABLE that copies the rows does not count.
        if !is_last && !self.mod_tables.iter().any(|t| Arc::ptr_eq(t, state)) && !table.name.contains("/#sql") {
            self.mod_tables.push(state.clone());
        }
    }

    /// `trx_commit`: the changes stay. On the disk when it returns, if `srv_flush_log_at_trx_commit` is 1.
    pub fn commit(&mut self) -> DbResult<()> {
        // `trx_update_mod_tables_timestamp`
        if !self.mod_tables.is_empty() {
            let now = unix_time();
            for table in self.mod_tables.drain(..) {
                table.update_time.store(now, Relaxed);
            }
        }
        self.commit_low()?;
        self.flush_log();
        self.ignore_durability = false;
        Ok(())
    }

    /// `trx_flush_log_if_needed`
    pub fn flush_log(&self) {
        if self.commit_lsn == 0 || self.ignore_durability {
            return;
        }
        match srv_flush_log_at_trx_commit.load(Relaxed) {
            1 => log_sys().write_up_to(self.commit_lsn, true),
            2 => log_sys().write_up_to(self.commit_lsn, false),
            _ => (),
        }
    }

    /// `trx_commit_low`, without waiting for the disk
    pub fn commit_low(&mut self) -> DbResult<()> {
        if !self.is_started() {
            return Ok(());
        }
        if self.undo_no != 0 {
            fts_commit(self);
        }
        self.fts_trx = None;
        let (lsn, no) = self.write_serialisation_history()?;
        // From here on others see the changes, and only then may they get the locks.
        self.shared.state.store(TRX_STATE_COMMITTED_IN_MEMORY, Release);
        if self.id != 0 {
            trx_sys().erase(self.id);
        }
        if let Some(no) = no {
            trx_sys().serialisation_erase(no);
        }
        lock_trx_release_locks(&self.shared);
        self.close_read_view();
        for p in &mut self.rsegs {
            if let (Some(rseg), Some(undo)) = (p.rseg.take(), p.insert_undo.take()) {
                trx_undo_insert_cleanup(&rseg, undo)?;
            }
        }
        self.commit_lsn = lsn;
        self.id = 0;
        self.undo_no = 0;
        self.is_recovered = false;
        self.trx_savepoints.clear();
        self.mod_tables.clear();
        self.shared.id.store(0, Release);
        self.shared.inherit_all.store(false, Relaxed);
        self.shared.state.store(TRX_STATE_NOT_STARTED, Release);
        Ok(())
    }

    /// `trx_write_serialisation_history`: this mini-transaction is the commit. The undo log of updates goes to the history,
    /// for purge.
    fn write_serialisation_history(&mut self) -> DbResult<(lsn_t, Option<trx_id_t>)> {
        if !self.is_rseg_updated() {
            return Ok((0, None));
        }
        let [redo, noredo] = &mut self.rsegs;
        let mut mtr = mtr_t::start();
        let mut temp_mtr = mtr_t::start_for(true);
        let mut no = None;
        // Both segments are latched before a page of either.
        let rsegs = [&*redo, &*noredo].map(|p| p.rseg.clone().filter(|_| p.is_updated()));
        let inners = rsegs
            .each_ref()
            .map(|rseg| Some((rseg.as_ref()?, rseg.as_ref()?.inner.enter())));
        for ((p, mtr), latched) in [(redo, &mut mtr), (noredo, &mut temp_mtr)].into_iter().zip(inners) {
            let Some((rseg, mut inner)) = latched else { continue };
            if let Some(u) = &mut p.insert_undo {
                trx_undo_set_state_at_finish(mtr, u)?;
            }
            if let Some(mut u) = p.update_undo.take() {
                let no = *no.get_or_insert_with(|| trx_sys().serialisation_number());
                let page = trx_undo_set_state_at_finish(mtr, &mut u)?;
                trx_purge_add_update_undo_to_history(mtr, rseg, &mut inner, &u, page, no)?;
                if u.state == TRX_UNDO_CACHED {
                    inner.update_undo_cached.push_front(u);
                }
            }
        }
        temp_mtr.commit();
        mtr.commit();
        Ok((mtr.commit_lsn(), no))
    }

    fn set_state_at_prepare(&mut self, xid: &Xid, rollback: bool) -> DbResult<lsn_t> {
        let mut lsn = 0;
        for (i, p) in self.rsegs.iter_mut().enumerate() {
            let (true, Some(rseg)) = (p.is_updated(), p.rseg.clone()) else {
                continue;
            };
            let mut mtr = mtr_t::start_for(i == M_NOREDO);
            let inner = rseg.inner.enter();
            for u in p.logs() {
                trx_undo_set_state_at_prepare(&mut mtr, u, xid, rollback)?;
            }
            drop(inner);
            mtr.commit();
            lsn = lsn.max(mtr.commit_lsn());
        }
        Ok(lsn)
    }

    /// `trx_prepare`: from now on the transaction survives a crash until it is told to commit or to roll back.
    pub fn prepare(&mut self, xid: &Xid) -> DbResult<()> {
        let lsn = self.set_state_at_prepare(xid, false)?;
        self.shared.state.store(TRX_STATE_PREPARED, Release);
        self.commit_lsn = lsn;
        self.flush_log();
        Ok(())
    }

    /// A prepared transaction that is to be rolled back is active again.
    pub(crate) fn unprepare(&mut self) -> DbResult<()> {
        if self.state() == TRX_STATE_PREPARED {
            self.set_state_at_prepare(&Xid::default(), true)?;
            self.shared.state.store(TRX_STATE_ACTIVE, Release);
        }
        Ok(())
    }

    pub fn xid(&self) -> Option<&Xid> {
        let logs = self.rsegs.iter().flat_map(|p| [&p.insert_undo, &p.update_undo]);
        logs.flatten().map(|u| &u.xid).next()
    }

    /// Leaves the transaction to the next start of the server.
    pub fn forget(&mut self) {
        self.shared.state.store(TRX_STATE_NOT_STARTED, Release);
        lock_trx_release_locks(&self.shared);
        self.close_read_view();
    }

    /// A transaction that goes away without an end is rolled back by its owner before; here nothing may be left.
    fn is_idle(&self) -> bool {
        self.state() == TRX_STATE_NOT_STARTED
    }
}

impl Drop for trx_t {
    fn drop(&mut self) {
        debug_assert!(
            self.is_idle() || std::thread::panicking(),
            "a transaction was dropped in the middle"
        );
        self.close_read_view();
    }
}

/// `trx_sys_init_at_db_start`, `trx_lists_init_at_db_start`: reads all rollback segments. Returns the transactions that
/// had not ended: those to be rolled back and the prepared ones.
/// `temp_rsegs` are the pages of the rollback segments in the temporary tablespace.
pub fn trx_sys_init_at_db_start(temp_rsegs: &[page_no_t]) -> DbResult<Vec<trx_t>> {
    let pool = crate::buf0buf::buf_pool();
    let id = page_id_t::new(TRX_SYS_SPACE, TRX_SYS_PAGE_NO);
    let stored = crate::fil0fil::PageSource::with_page(&pool, id, trx_sys_read_trx_id_store)?;
    let margin = TRX_SYS_TRX_ID_WRITE_MARGIN;
    trx_sys_set(trx_sys_t::new(2 * margin + stored.next_multiple_of(margin)));
    let mut found: BTreeMap<trx_id_t, trx_t> = BTreeMap::new();
    let mut max_id = 0;
    let mut all = Vec::new();
    let mut read = |space: space_id_t| -> DbResult<Vec<Arc<trx_rseg_t>>> {
        let mut of_space = Vec::new();
        if srv_force_recovery() >= SRV_FORCE_NO_UNDO_LOG_SCAN {
            return Ok(of_space);
        }
        for page in trx_rsegs_of(space)? {
            let (rseg, active) = trx_rseg_mem_create(page)?;
            for undo in active {
                if undo.state == TRX_UNDO_TO_FREE {
                    // The transaction had committed.
                    if !srv_read_only_mode() {
                        trx_undo_free_at_startup(&rseg, &undo)?;
                    }
                    continue;
                }
                max_id = max_id.max(undo.trx_id);
                let trx = found.entry(undo.trx_id).or_default();
                trx.id = undo.trx_id;
                trx.is_recovered = true;
                trx.rsegs[M_REDO].rseg = Some(rseg_ref_t::new(rseg.clone()));
                trx.undo_no = trx.undo_no.max(undo.top.map_or(0, |t| t.2 + 1));
                let prepared = matches!(
                    undo.state,
                    TRX_UNDO_PREPARED_80028 | TRX_UNDO_PREPARED | TRX_UNDO_PREPARED_IN_TC
                );
                let state = if prepared { TRX_STATE_PREPARED } else { TRX_STATE_ACTIVE };
                trx.shared.state.store(state, Release);
                if undo.typ == TRX_UNDO_INSERT {
                    trx.rsegs[M_REDO].insert_undo = Some(undo);
                } else {
                    trx.rsegs[M_REDO].update_undo = Some(undo);
                }
            }
            of_space.push(rseg);
        }
        all.extend(of_space.iter().cloned());
        Ok(of_space)
    };
    let sys_rsegs = read(TRX_SYS_SPACE)?;
    undo_spaces().read_rsegs(read)?;
    let history = trx_sys().rseg_history_len.load(Relaxed);
    let mut sys = trx_sys_t::new(trx_sys().next_trx_id().max(max_id + 1));
    sys.rseg_history_len = history.into();
    sys.sys_rsegs = sys_rsegs;
    let tmp_rsegs = temp_rsegs.iter().map(|&page_no| {
        let page = page_id_t::new(SRV_TMP_SPACE_ID, page_no);
        Ok(trx_rseg_mem_create(page)?.0)
    });
    sys.tmp_rsegs = RwLock::new(tmp_rsegs.collect::<DbResult<_>>()?);
    trx_sys_close();
    trx_sys_set(sys);
    for (id, trx) in &found {
        trx_sys().resurrect(*id, &trx.shared);
    }
    trx_purge_sys_initialize(&all);
    Ok(found.into_values().collect())
}
