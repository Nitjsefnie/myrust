// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/trx0sys.h, storage/innobase/include/trx0rseg.h,
// storage/innobase/include/dict0boot.h.
//! Layout of the transaction system page, of rollback segments and of the page with their addresses that begins an undo
//! tablespace; and the transaction system in memory: which transactions are active, and what they may see.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};

use parking_lot::{Mutex, RwLock};

use crate::db0err::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::page0page::FSEG_HEADER_SIZE;
use crate::read0read::*;
use crate::srv0undo::*;
use crate::sync0rw::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::trx0rseg::*;
use crate::trx0trx::*;
use crate::univ::*;
use crate::ut0mem::*;

pub const TRX_SYS_PAGE_NO: page_no_t = FSP_TRX_SYS_PAGE_NO;
pub const TRX_SYS: usize = FSEG_PAGE_DATA;
/// A transaction number no smaller than any given out before the server stopped, less `TRX_SYS_TRX_ID_WRITE_MARGIN`
pub const TRX_SYS_TRX_ID_STORE: usize = 0;
pub const TRX_SYS_TRX_ID_WRITE_MARGIN: trx_id_t = 256;
pub const TRX_SYS_FSEG_HEADER: usize = 8;
pub const TRX_SYS_RSEGS: usize = 8 + FSEG_HEADER_SIZE;
pub const TRX_SYS_RSEG_SPACE: usize = 0;
pub const TRX_SYS_RSEG_PAGE_NO: usize = 4;
pub const TRX_SYS_RSEG_SLOT_SIZE: usize = 8;
pub const TRX_SYS_N_RSEGS: usize = 128;

pub const TRX_SYS_MYSQL_LOG_NAME_LEN: usize = 512;
pub const TRX_SYS_MYSQL_LOG_MAGIC_N: u32 = 873422344;
pub const TRX_SYS_MYSQL_LOG_MAGIC_N_FLD: usize = 0;
pub const TRX_SYS_MYSQL_LOG_OFFSET_HIGH: usize = 4;
pub const TRX_SYS_MYSQL_LOG_OFFSET_LOW: usize = 8;
pub const TRX_SYS_MYSQL_LOG_NAME: usize = 12;
/// Counted from the end of the page
pub const TRX_SYS_MYSQL_LOG_INFO: usize = 1000;
pub const TRX_SYS_TRX_NUM_GTID: usize = TRX_SYS_MYSQL_LOG_INFO - TRX_SYS_MYSQL_LOG_NAME - TRX_SYS_MYSQL_LOG_NAME_LEN;
pub const TRX_SYS_DOUBLEWRITE: usize = 200;
pub const TRX_SYS_DOUBLEWRITE_FSEG: usize = 0;
pub const TRX_SYS_DOUBLEWRITE_MAGIC: usize = FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_BLOCK1: usize = 4 + FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_BLOCK2: usize = 8 + FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_REPEAT: usize = 12;
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED: usize = 24 + FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_MAGIC_N: u32 = 536853855;
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N: u32 = 1783657386;

pub fn trx_sys_read_trx_id_store(page: &[u8]) -> trx_id_t {
    mach_read_from_8(page, TRX_SYS + TRX_SYS_TRX_ID_STORE)
}

/// Space and page of the rollback segment in slot `i`, `None` if the slot is empty
pub fn trx_sysf_rseg_get(page: &[u8], i: usize) -> Option<page_id_t> {
    let o = TRX_SYS + TRX_SYS_RSEGS + i * TRX_SYS_RSEG_SLOT_SIZE;
    let page_no = mach_read_from_4(page, o + TRX_SYS_RSEG_PAGE_NO);
    (page_no != FIL_NULL).then(|| page_id_t::new(mach_read_from_4(page, o + TRX_SYS_RSEG_SPACE), page_no))
}

/// Whether the page has the old doublewrite buffer
pub fn trx_sys_has_doublewrite(page: &[u8]) -> bool {
    mach_read_from_4(page, page.len() - TRX_SYS_DOUBLEWRITE + TRX_SYS_DOUBLEWRITE_MAGIC) == TRX_SYS_DOUBLEWRITE_MAGIC_N
}

pub const TRX_RSEG: usize = FSEG_PAGE_DATA;
pub const TRX_RSEG_MAX_SIZE: usize = 0;
pub const TRX_RSEG_HISTORY_SIZE: usize = 4;
pub const TRX_RSEG_HISTORY: usize = 8;
pub const TRX_RSEG_FSEG_HEADER: usize = 8 + FLST_BASE_NODE_SIZE;
pub const TRX_RSEG_UNDO_SLOTS: usize = 8 + FLST_BASE_NODE_SIZE + FSEG_HEADER_SIZE;
pub const TRX_RSEG_SLOT_SIZE: usize = 4;

pub const fn trx_rseg_n_slots(page_size: usize) -> usize {
    page_size / 16
}

/// First page of the undo segment in slot `n`, `FIL_NULL` if the slot is empty
pub fn trx_rsegf_get_nth_undo(page: &[u8], n: usize) -> page_no_t {
    mach_read_from_4(page, TRX_RSEG + TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE)
}

/// Largest transaction number in the segment's history: `TRX_RSEG_MAX_TRX_NO`
pub fn trx_rseg_max_trx_no(page: &[u8]) -> trx_id_t {
    let o = TRX_RSEG + TRX_RSEG_UNDO_SLOTS + trx_rseg_n_slots(page.len()) * TRX_RSEG_SLOT_SIZE;
    mach_read_from_8(page, o)
}

pub const RSEG_ARRAY_HEADER: usize = FSEG_PAGE_DATA;
pub const RSEG_ARRAY_VERSION: u32 = 0x5253_4547 + 1;
pub const RSEG_ARRAY_VERSION_OFFSET: usize = 0;
pub const RSEG_ARRAY_SIZE_OFFSET: usize = 4;
pub const RSEG_ARRAY_FSEG_HEADER_OFFSET: usize = 8;
pub const RSEG_ARRAY_PAGES_OFFSET: usize = 8 + FSEG_HEADER_SIZE;
pub const RSEG_ARRAY_RESERVED_BYTES: usize = 200;
pub const RSEG_ARRAY_SLOT_SIZE: usize = 4;

/// Pages of an undo tablespace's rollback segments; `None` if this is no such page
pub fn trx_rseg_array_read(page: &[u8]) -> Option<Vec<page_no_t>> {
    if fil_page_get_type(page) != FIL_PAGE_TYPE_RSEG_ARRAY
        || mach_read_from_4(page, RSEG_ARRAY_HEADER + RSEG_ARRAY_VERSION_OFFSET) != RSEG_ARRAY_VERSION
    {
        return None;
    }
    let slot = |i| {
        mach_read_from_4(
            page,
            RSEG_ARRAY_HEADER + RSEG_ARRAY_PAGES_OFFSET + i * RSEG_ARRAY_SLOT_SIZE,
        )
    };
    Some(
        (0..FSP_MAX_ROLLBACK_SEGMENTS)
            .map(slot)
            .take_while(|&p| p != FIL_NULL)
            .collect(),
    )
}

/// Page 7 of the system tablespace: the next numbers to give out
pub mod dict_hdr {
    use super::*;
    pub const DICT_HDR: usize = FSEG_PAGE_DATA;
    pub const DICT_HDR_ROW_ID: usize = 0;
    pub const DICT_HDR_TABLE_ID: usize = 8;
    pub const DICT_HDR_INDEX_ID: usize = 16;
    pub const DICT_HDR_MAX_SPACE_ID: usize = 24;
    pub const DICT_HDR_MIX_ID_LOW: usize = 28;
    pub const DICT_HDR_FSEG_HEADER: usize = 56;
    /// `DB_ROW_ID` is written to the page once in so many numbers.
    pub const DICT_HDR_ROW_ID_WRITE_MARGIN: u64 = 256;
}

/// Under the mutex of the transaction system
#[derive(Default)]
pub struct trx_sys_inner {
    /// Active transactions that have a number, in order
    pub rw_trx_ids: Vec<trx_id_t>,
    /// `MVCC`: the open read views, the oldest first
    views: Vec<Arc<ReadView>>,
}

pub struct trx_sys_t {
    /// Numbers of transactions and of their commits come from the same counter.
    next_trx_id_or_no: AtomicU64,
    pub inner: ib_mutex_t<trx_sys_inner>,
    /// `serialisation_list`: commit numbers of transactions that have one and have not ended
    serialisation: ib_mutex_t<BTreeSet<trx_id_t>>,
    /// Active transactions by number: who made a change that has no explicit lock
    active_rw_trxs: RwLock<HashMap<trx_id_t, Arc<trx_shared_t>>>,
    /// Every transaction with a smaller number has ended.
    min_active_id: AtomicU64,
    /// Undo logs in all histories
    pub rseg_history_len: AtomicU64,
    /// Rollback segments of the system tablespace, which transactions are given when there is no undo tablespace
    pub sys_rsegs: Vec<Arc<trx_rseg_t>>,
    /// The same for temporary tables, whose undo logs are not redone
    pub tmp_rsegs: Vec<Arc<trx_rseg_t>>,
    next_rseg: AtomicUsize,
    next_tmp_rseg: AtomicUsize,
    /// By their numbers
    pub undo_spaces: RwLock<Vec<Arc<undo_space_t>>>,
    /// `undo::ddl_mutex`: one at a time makes, truncates or drops an undo tablespace.
    pub undo_ddl_mutex: Mutex<()>,
}

static trx_sys_global: Global<trx_sys_t> = Global::new();

#[inline]
pub fn trx_sys() -> &'static trx_sys_t {
    trx_sys_global.get()
}

/// `undo::id2num`: number of an undo tablespace in roll pointers
pub fn undo_id2num(space_id: space_id_t) -> u8 {
    if space_id == TRX_SYS_SPACE || fsp_is_system_temporary(space_id) {
        return 0;
    }
    ((DICT_LOG_SPACE_ID - 1 - space_id) % FSP_MAX_UNDO_TABLESPACES as u32 + 1) as u8
}

/// `trx_undo_num_to_space_id`
pub fn trx_undo_num_to_space_id(num: u8, is_temp: bool) -> DbResult<space_id_t> {
    if is_temp {
        return Ok(SRV_TMP_SPACE_ID);
    }
    if num == 0 {
        return Ok(TRX_SYS_SPACE);
    }
    let spaces = trx_sys().undo_spaces.read();
    let space = spaces.iter().find(|s| s.num == num).map(|s| s.id);
    space.ok_or(dberr_t::DB_CORRUPTION)
}

impl trx_sys_t {
    /// `trx_sys_init_at_db_start`, the first part: the next number of a transaction. The rollback segments follow.
    pub fn new(max_trx_id: trx_id_t) -> Self {
        trx_sys_t {
            next_trx_id_or_no: AtomicU64::new(max_trx_id),
            inner: ib_mutex_t::new(SYNC_TRX_SYS, Default::default()),
            serialisation: ib_mutex_t::new(SYNC_TRX_SYS_SERIALISATION, Default::default()),
            active_rw_trxs: Default::default(),
            min_active_id: AtomicU64::new(0),
            rseg_history_len: AtomicU64::new(0),
            sys_rsegs: Vec::new(),
            tmp_rsegs: Vec::new(),
            next_rseg: AtomicUsize::new(0),
            next_tmp_rseg: AtomicUsize::new(0),
            undo_spaces: Default::default(),
            undo_ddl_mutex: Mutex::new(()),
        }
    }

    pub fn next_trx_id(&self) -> trx_id_t {
        self.next_trx_id_or_no.load(Acquire)
    }

    /// `trx_sys_allocate_trx_id_or_no`. Every so many numbers the counter goes to the disk.
    fn allocate(&self) -> trx_id_t {
        let id = self.next_trx_id_or_no.fetch_add(1, AcqRel);
        if id.is_multiple_of(TRX_SYS_TRX_ID_WRITE_MARGIN) {
            trx_sys_write_max_trx_id(id + 1).expect("the transaction system page");
        }
        id
    }

    /// Gives a transaction its number and makes it known.
    pub fn register(&self, trx: &Arc<trx_shared_t>) -> trx_id_t {
        let mut inner = self.inner.enter();
        let id = self.allocate();
        trx.id.store(id, Release);
        inner.rw_trx_ids.push(id);
        self.active_rw_trxs.write().insert(id, trx.clone());
        id
    }

    /// The same for one found in the undo logs at startup
    pub fn resurrect(&self, id: trx_id_t, trx: &Arc<trx_shared_t>) {
        let mut inner = self.inner.enter();
        trx.id.store(id, Release);
        if let Err(i) = inner.rw_trx_ids.binary_search(&id) {
            inner.rw_trx_ids.insert(i, id);
        }
        self.active_rw_trxs.write().insert(id, trx.clone());
    }

    /// From now on new read views see the transaction's changes.
    pub fn erase(&self, id: trx_id_t) {
        let mut inner = self.inner.enter();
        if let Ok(i) = inner.rw_trx_ids.binary_search(&id) {
            inner.rw_trx_ids.remove(i);
        }
        let min = inner.rw_trx_ids.first().copied();
        self.min_active_id
            .store(min.unwrap_or_else(|| self.next_trx_id()), Release);
        drop(inner);
        self.active_rw_trxs.write().remove(&id);
    }

    /// `trx_rw_is_active`
    pub fn rw_is_active(&self, id: trx_id_t) -> Option<Arc<trx_shared_t>> {
        if id < self.min_active_id.load(Acquire) {
            return None;
        }
        self.active_rw_trxs.read().get(&id).cloned()
    }

    /// `trx_rw_min_trx_id`, a lower bound of it: every transaction with a smaller number has ended.
    pub fn rw_min_trx_id(&self) -> trx_id_t {
        self.min_active_id.load(Acquire)
    }

    pub fn n_active(&self) -> usize {
        self.active_rw_trxs.read().len()
    }

    pub fn active(&self) -> Vec<Arc<trx_shared_t>> {
        self.active_rw_trxs.read().values().cloned().collect()
    }

    /// `trx_serialisation_number_get`: the number a transaction commits with, in the order of its rollback segment's
    /// history.
    pub fn serialisation_number(&self) -> trx_id_t {
        let mut s = self.serialisation.enter();
        let no = self.allocate();
        s.insert(no);
        no
    }

    pub fn serialisation_erase(&self, no: trx_id_t) {
        self.serialisation.enter().remove(&no);
    }

    /// `MVCC::view_open`
    pub fn view_open(&self, creator: trx_id_t) -> Arc<ReadView> {
        let mut inner = self.inner.enter();
        let view = Arc::new(self.make_view(&inner, creator));
        inner.views.push(view.clone());
        view
    }

    fn make_view(&self, inner: &trx_sys_inner, creator: trx_id_t) -> ReadView {
        let min_no = self.serialisation.enter().first().copied();
        ReadView::new(creator, &inner.rw_trx_ids, self.next_trx_id(), min_no)
    }

    pub fn view_close(&self, view: &Arc<ReadView>) {
        let mut inner = self.inner.enter();
        inner.views.retain(|v| !Arc::ptr_eq(v, view));
    }

    /// `MVCC::clone_oldest_view`: what purge has to leave alone
    pub fn clone_oldest_view(&self) -> ReadView {
        let inner = self.inner.enter();
        match inner.views.first() {
            // The creator's own changes are not to be purged.
            Some(v) => {
                let mut v = ReadView::clone(v);
                if v.creator_trx_id != 0 && v.creator_trx_id < v.low_limit_id {
                    if let Err(i) = v.ids.binary_search(&v.creator_trx_id) {
                        v.ids.insert(i, v.creator_trx_id);
                    }
                    v.up_limit_id = v.up_limit_id.min(v.creator_trx_id);
                }
                v.creator_trx_id = 0;
                v
            }
            None => self.make_view(&inner, 0),
        }
    }

    /// `get_next_redo_rseg`
    pub fn assign_rseg(&self) -> DbResult<Arc<trx_rseg_t>> {
        let n = self.next_rseg.fetch_add(1, Relaxed);
        // One of each tablespace in turn. The lock is held until the segment is taken: then no one throws the tablespace away.
        let spaces = self.undo_spaces.read();
        let usable = |s: &&Arc<undo_space_t>| s.is_active() && !s.rsegs.is_empty();
        for i in 0..spaces.len() {
            if let Some(s) = spaces.get((n + i) % spaces.len()).filter(usable) {
                let most = (srv_rollback_segments.load(Relaxed) as usize).clamp(1, s.rsegs.len());
                return Ok(s.rsegs[n / spaces.len() % most].clone());
            }
        }
        let rseg = self.sys_rsegs.get(n % self.sys_rsegs.len().max(1));
        rseg.cloned().ok_or(dberr_t::DB_READ_ONLY)
    }

    /// Every rollback segment, but for those of temporary tables
    pub fn all_rsegs(&self) -> Vec<Arc<trx_rseg_t>> {
        let spaces = self.undo_spaces.read();
        let of_spaces = spaces.iter().flat_map(|s| &s.rsegs);
        of_spaces.chain(&self.sys_rsegs).cloned().collect()
    }

    /// `get_next_temp_rseg`
    pub fn assign_temp_rseg(&self) -> DbResult<Arc<trx_rseg_t>> {
        let n = self.next_tmp_rseg.fetch_add(1, Relaxed);
        let n = n % self.tmp_rsegs.len().max(1);
        self.tmp_rsegs.get(n).cloned().ok_or(dberr_t::DB_READ_ONLY)
    }
}

/// `trx_sys_write_max_trx_id`
fn trx_sys_write_max_trx_id(id: trx_id_t) -> DbResult<()> {
    let mut mtr = mtr_t::start();
    let b = mtr.page_get(page_id_t::new(TRX_SYS_SPACE, TRX_SYS_PAGE_NO), RW_X_LATCH)?;
    let p = ptr_t::new(b, TRX_SYS + TRX_SYS_TRX_ID_STORE);
    if mtr.read_8(p) < id {
        mtr.write_8(p, id);
    }
    Ok(())
}

pub fn trx_sys_set(sys: trx_sys_t) -> &'static trx_sys_t {
    trx_sys_global.set(sys)
}

pub fn trx_sys_close() {
    trx_sys_global.clear();
}

/// `trx_sysf_create`: the transaction system page of a new system tablespace, with its first rollback segment
pub fn trx_sysf_create(mtr: &mut mtr_t) -> DbResult<()> {
    let b = fseg_create_general(mtr, TRX_SYS_SPACE, None, TRX_SYS + TRX_SYS_FSEG_HEADER, false)?;
    if mtr.id(b).page_no != TRX_SYS_PAGE_NO {
        return Err(dberr_t::DB_ERROR);
    }
    let page = ptr_t::new(b, 0);
    mtr.write_2(page.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_TRX_SYS as usize);
    let magic = page.at(srv_page_size() - TRX_SYS_DOUBLEWRITE + TRX_SYS_DOUBLEWRITE_MAGIC);
    mtr.write_4(magic, 0);
    let sys = page.at(TRX_SYS);
    mtr.write_8(sys.at(TRX_SYS_TRX_ID_STORE), 1);
    // Every slot, also those of old versions, is empty.
    let end = srv_page_size() - TRX_SYS_DOUBLEWRITE;
    let (p, log) = mtr.page_mut(b);
    let from = TRX_SYS + TRX_SYS_RSEGS;
    let slots = from + TRX_SYS_N_RSEGS * 2 * TRX_SYS_RSEG_SLOT_SIZE;
    p[from..slots].fill(0xFF);
    p[slots..end].fill(0);
    crate::mtr0log::mlog_log_string(p, from, end - from, log);
    let page_no = trx_rseg_header_create(mtr, TRX_SYS_SPACE, 0)?;
    if page_no != FSP_FIRST_RSEG_PAGE_NO {
        return Err(dberr_t::DB_ERROR);
    }
    Ok(())
}
