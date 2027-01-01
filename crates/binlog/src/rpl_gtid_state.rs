// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_gtid_state.cc, sql/rpl_gtid_execution.cc, sql/rpl_gtid_owned.cc.

//! The GTIDs of this server: which transactions it has, which of them stand in its logs, and which session is at work on one.
//!
//! MySQL has a lock for each source and a read-write lock for their table. Every change here is a few steps in memory, so one lock guards all of it, and who
//! waits for a transaction waits on one condition.

use crate::{gtid_mode, opt_bin_log};
use binlog_event::gtid::{Gtid, GtidSet, GtidSetText, GtidSpecification, Interval, Malformed, OwnedGtid, Tsid, Uuid};
use error_log::{WARNING_LEVEL, log_err};
use errors::*;
use parking_lot::{Condvar, Mutex, MutexGuard};
use session::{Reported, Thd, ThreadType, stages};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// `GNO_WARNING_THRESHOLD`
const GNO_WARNING_THRESHOLD: i64 = i64::MAX / 100 * 99;

/// `Gtid_table_persistor`: the table `mysql.gtid_executed`, which a higher crate can open.
pub trait GtidTablePersistor: Sync {
    /// Adds the set, in a transaction of its own.
    fn save(&self, gtid_set: &GtidSet) -> Result<(), Reported>;
    /// Adds the GTID in the transaction of the session, which commits it.
    fn save_owned(&self, thd: &mut Thd, gtid: &Gtid) -> Result<(), Reported>;
    /// Empties the table, in a transaction of its own.
    fn reset(&self) -> Result<(), Reported>;
    fn fetch_gtids(&self) -> Result<GtidSet, Reported>;
    fn compress(&self) -> Result<(), Reported>;
}

/// `gtid_table_persistor`
pub static GTID_TABLE_PERSISTOR: OnceLock<&'static dyn GtidTablePersistor> = OnceLock::new();

pub(crate) fn persistor() -> &'static dyn GtidTablePersistor {
    *GTID_TABLE_PERSISTOR.get().expect("set at the start of the server")
}

/// `Gtid_state`
#[derive(Default)]
pub struct GtidState {
    /// What was in logs that are gone, or never in one: `gtid_purged`
    pub lost_gtids: GtidSet,
    pub executed_gtids: GtidSet,
    /// In the table, and in no log
    pub gtids_only_in_table: GtidSet,
    /// What the logs before the current one have
    pub previous_gtids_logged: GtidSet,
    /// `Owned_gtids`, with the thread of each
    owned_gtids: BTreeMap<Gtid, u32>,
    /// From where a free number is looked for
    next_free_gno: BTreeMap<Tsid, i64>,
    server_tsid: Tsid,
}

static STATE: Mutex<Option<Box<GtidState>>> = Mutex::new(None);
/// A GTID was added, or nobody owns it any more.
static COND: Condvar = Condvar::new();

/// The state, and nobody changes it until the guard is gone.
pub struct Locked(MutexGuard<'static, Option<Box<GtidState>>>);

pub fn gtid_state() -> Locked {
    let mut guard = STATE.lock();
    guard.get_or_insert_default();
    Locked(guard)
}

impl std::ops::Deref for Locked {
    type Target = GtidState;
    fn deref(&self) -> &GtidState {
        self.0.as_ref().expect("made when it was locked")
    }
}

impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut GtidState {
        self.0.as_mut().expect("made when it was locked")
    }
}

impl Locked {
    /// `wait_for_sidno`: until the state changes, the session is killed, or the time is over; `false` then.
    fn wait(&mut self, thd: &mut Thd, until: Option<Instant>, tell_stage: bool) -> bool {
        thd.shared.enter_cond(|| {
            let _guard = STATE.lock();
            COND.notify_all();
        });
        let stage = tell_stage.then(|| thd.enter_stage(stages::stage_waiting_for_gtid_to_be_committed));
        let mut in_time = true;
        if thd.shared.killed() == session::KilledState::NotKilled {
            match until {
                Some(until) => in_time = !COND.wait_until(&mut self.0, until).timed_out(),
                None => COND.wait(&mut self.0),
            }
        }
        MutexGuard::unlocked(&mut self.0, || thd.shared.exit_cond());
        if let Some(stage) = stage {
            thd.enter_stage(stage);
        }
        in_time
    }
}

impl GtidState {
    /// `init`: the server's own GTIDs begin with `server_uuid`.
    pub fn init(&mut self, server_uuid: &[u8]) -> Result<(), Malformed> {
        let uuid = Uuid::parse(server_uuid)?;
        self.server_tsid = Tsid {
            uuid,
            tag: String::new(),
        };
        self.next_free_gno.clear();
        Ok(())
    }

    /// `clear`
    fn forget(&mut self) {
        let server_tsid = std::mem::take(&mut self.server_tsid);
        let owned_gtids = std::mem::take(&mut self.owned_gtids);
        *self = GtidState {
            server_tsid,
            owned_gtids,
            ..GtidState::default()
        };
    }

    pub fn server_tsid(&self) -> &Tsid {
        &self.server_tsid
    }

    fn is_executed(&self, gtid: &Gtid) -> bool {
        self.executed_gtids.contains_gtid(&gtid.tsid, gtid.gno)
    }

    /// `owned_gtids.to_string`: each number with its thread, as `@@GLOBAL.gtid_owned` shows it
    pub fn owned_gtids_text(&self) -> String {
        let (mut text, mut before) = (String::new(), None);
        for (gtid, owner) in &self.owned_gtids {
            if before != Some(&gtid.tsid) {
                text += if before.is_some() { ",\n" } else { "" };
                text += &gtid.tsid.to_string();
                before = Some(&gtid.tsid);
            }
            text += &format!(":{}#{owner}", gtid.gno);
        }
        text
    }

    pub fn owned_gtids(&self) -> GtidSet {
        let mut set = GtidSet::default();
        self.owned_gtids.keys().for_each(|g| set.add_gtid(&g.tsid, g.gno));
        set
    }

    /// `acquire_ownership`
    fn acquire_ownership(&mut self, thd: &mut Thd, gtid: Gtid) {
        self.owned_gtids.insert(gtid.clone(), thd.shared.thread_id);
        thd.owned_gtid = OwnedGtid::Gtid(gtid);
    }

    /// `get_automatic_gno`; `None` when all numbers are taken
    fn get_automatic_gno(&self, tsid: &Tsid) -> Option<i64> {
        let mut candidate = self.next_free_gno.get(tsid).copied().unwrap_or(1);
        for iv in self.executed_gtids.intervals(tsid).iter().chain([&Interval {
            start: i64::MAX,
            end: i64::MAX,
        }]) {
            while candidate < iv.start {
                let gtid = Gtid {
                    tsid: tsid.clone(),
                    gno: candidate,
                };
                if !self.owned_gtids.contains_key(&gtid) {
                    return Some(candidate);
                }
                candidate += 1;
            }
            candidate = candidate.max(iv.end);
        }
        None
    }

    /// `assign_automatic_gtids_to_flush_group`, for the session that writes for another; `None` when the numbers are taken.
    pub fn assign_gtid(&mut self, thread_id: u32, next: &GtidSpecification) -> Option<OwnedGtid> {
        if gtid_mode::get() < gtid_mode::ON_PERMISSIVE || !next.is_automatic() {
            return Some(OwnedGtid::Anonymous);
        }
        let tag = match next {
            GtidSpecification::Automatic(tag) => tag.clone(),
            _ => String::new(),
        };
        let tsid = Tsid {
            uuid: self.server_tsid.uuid,
            tag,
        };
        let gno = self.get_automatic_gno(&tsid)?;
        match self.next_free_gno.get_mut(&tsid) {
            Some(next) => *next = gno + 1,
            None => drop(self.next_free_gno.insert(tsid.clone(), gno + 1)),
        }
        let gtid = Gtid { tsid, gno };
        self.owned_gtids.insert(gtid.clone(), thread_id);
        Some(OwnedGtid::Gtid(gtid))
    }

    /// `update_gtids_impl`: the transaction of the session has ended. Tells that the numbers run out.
    pub fn update_gtids(&mut self, thd: &mut Thd, is_commit: bool) -> bool {
        let mut breach = false;
        match std::mem::take(&mut thd.owned_gtid) {
            OwnedGtid::Gtid(gtid) => {
                breach = gtid.gno > GNO_WARNING_THRESHOLD;
                self.owned_gtids.remove(&gtid);
                if is_commit {
                    self.executed_gtids.add_gtid(&gtid.tsid, gtid.gno);
                } else {
                    let next = self.next_free_gno.entry(gtid.tsid).or_insert(1);
                    *next = (*next).min(gtid.gno);
                }
            }
            OwnedGtid::None | OwnedGtid::Anonymous => {}
        }
        if let GtidSpecification::Assigned(gtid) = &thd.gtid_next {
            thd.gtid_next = GtidSpecification::Undefined(gtid.clone());
        }
        breach
    }

    /// `add_lost_gtids`, but for the table: `SET GLOBAL gtid_purged`. Gives what is new.
    fn check_lost_gtids(&self, thd: &mut Thd, text: GtidSetText) -> Result<GtidSet, Reported> {
        let mut set = text.set;
        let mut refuse = |why: &str| {
            let args = [why.into()];
            Err(thd.my_error(ER_CANT_SET_GTID_PURGED_DUE_SETS_CONSTRAINTS, &args))
        };
        if !text.starts_with_plus {
            if !self.lost_gtids.is_subset(&set) {
                return refuse("the new value must be a superset of the old value");
            }
            set.remove_gtid_set(&self.lost_gtids);
        }
        if self.executed_gtids.is_intersection_nonempty(&set) {
            return refuse("the added gtid set must not overlap with @@GLOBAL.GTID_EXECUTED");
        }
        if self.owned_gtids().is_intersection_nonempty(&set) {
            return refuse("the added gtid set must not overlap with @@GLOBAL.GTID_OWNED");
        }
        Ok(set)
    }
}

/// `clear`: RESET BINARY LOGS AND GTIDS. What the table has against it is no error of the statement.
pub fn clear() {
    gtid_state().forget();
    let _ = persistor().reset();
}

/// `add_lost_gtids`
pub fn add_lost_gtids(thd: &mut Thd, text: GtidSetText) -> Result<(), Reported> {
    let mut state = gtid_state();
    let set = state.check_lost_gtids(thd, text)?;
    persistor().save(&set).map_err(|_| {
        thd.my_error(
            ER_DA_RPL_GTID_TABLE_CANNOT_OPEN,
            &["mysql".into(), "gtid_executed".into()],
        )
    })?;
    state.gtids_only_in_table.add_gtid_set(&set);
    state.lost_gtids.add_gtid_set(&set);
    state.executed_gtids.add_gtid_set(&set);
    drop(state);
    COND.notify_all();
    // MySQL has a thread for it. What goes wrong is no error of the statement.
    let _ = persistor().compress();
    Ok(())
}

/// `save_gtids_of_last_binlog_into_table`: the log is full, or the server stops.
pub fn save_gtids_of_last_binlog_into_table() -> Result<(), Reported> {
    let mut state = gtid_state();
    let mut logged = state.executed_gtids.clone();
    logged.remove_gtid_set(&state.previous_gtids_logged);
    logged.remove_gtid_set(&state.gtids_only_in_table);
    if logged.is_empty() {
        return Ok(());
    }
    state.previous_gtids_logged.add_gtid_set(&logged);
    drop(state);
    persistor().save(&logged)?;
    persistor().compress()
}

/// `update_on_commit`, `update_on_rollback`
pub fn update_on_end(thd: &mut Thd, is_commit: bool) {
    if thd.owned_gtid == OwnedGtid::Anonymous {
        thd.owned_gtid = OwnedGtid::None;
        return;
    }
    if thd.owned_gtid == OwnedGtid::None && !matches!(thd.gtid_next, GtidSpecification::Assigned(_)) {
        return;
    }
    let breach = gtid_state().update_gtids(thd, is_commit);
    COND.notify_all();
    if breach {
        log_err!(WARNING_LEVEL, ER_WARN_GTID_THRESHOLD_BREACH);
    }
}

/// Whether the GTID of a transaction ends with its place in the log. Otherwise it goes into the table, and ends with the commit.
pub fn ends_in_log(thd: &Thd) -> bool {
    let is_applier = matches!(thd.system_thread, ThreadType::SlaveSql | ThreadType::SlaveWorker);
    opt_bin_log() && (!is_applier || session::GLOBAL.log_replica_updates.get())
}

/// `commit_owned_gtids` without a binary log: an assigned GTID goes into the table with the transaction.
pub fn save_owned_gtid(thd: &mut Thd) -> Result<(), Reported> {
    match &thd.owned_gtid {
        OwnedGtid::Gtid(gtid) => {
            let gtid = gtid.clone();
            persistor().save_owned(thd, &gtid)
        }
        _ => Ok(()),
    }
}

/// `read_gtid_executed_from_table`, and the rest of the start without a log
pub fn read_gtid_executed_from_table() -> Result<(), Reported> {
    let set = persistor().fetch_gtids()?;
    gtid_state().executed_gtids.add_gtid_set(&set);
    Ok(())
}

/// `set_gtid_next`. Waits while another session is at work on the same GTID.
pub fn set_gtid_next(thd: &mut Thd, spec: GtidSpecification) -> Result<(), Reported> {
    if thd.owned_gtid != OwnedGtid::None {
        let owned = thd.owned_gtid.to_string();
        return Err(thd.my_error(ER_CANT_SET_GTID_NEXT_WHEN_OWNING_GTID, &[(&owned).into()]));
    }
    let mode = gtid_mode::get();
    match &spec {
        GtidSpecification::Automatic(tag) => {
            if !tag.is_empty() && mode < gtid_mode::ON_PERMISSIVE {
                return Err(thd.my_error(ER_CANT_SET_GTID_NEXT_TO_AUTOMATIC_TAGGED_WHEN_GTID_MODE_IS_OFF, &[]));
            }
        }
        GtidSpecification::Anonymous => {
            if mode == gtid_mode::ON {
                return Err(thd.my_error(ER_CANT_SET_GTID_NEXT_TO_ANONYMOUS_WHEN_GTID_MODE_IS_ON, &[]));
            }
            thd.owned_gtid = OwnedGtid::Anonymous;
        }
        GtidSpecification::Assigned(gtid) => {
            let mut state = gtid_state();
            loop {
                if gtid_mode::get() == gtid_mode::OFF {
                    let code = match gtid.tsid.is_tagged() {
                        true => ER_GTID_NEXT_TAG_GTID_MODE_OFF,
                        false => ER_CANT_SET_GTID_NEXT_TO_GTID_WHEN_GTID_MODE_IS_OFF,
                    };
                    return Err(thd.my_error(code, &[]));
                }
                if state.is_executed(gtid) {
                    break;
                }
                if !state.owned_gtids.contains_key(gtid) {
                    state.acquire_ownership(thd, gtid.clone());
                    break;
                }
                state.wait(thd, None, true);
                thd.check_killed()?;
            }
        }
        GtidSpecification::Undefined(_) | GtidSpecification::NotYetDetermined => {}
    }
    thd.gtid_next = spec;
    Ok(())
}

/// `wait_for_gtid_set`: `true` when the time was over first. Without a time it waits for ever.
pub fn wait_for_gtid_set(thd: &mut Thd, wait_for: &GtidSet, timeout: f64, tell_stage: bool) -> Result<bool, Reported> {
    let until = (timeout > 0.0).then(|| Instant::now().checked_add(Duration::from_secs_f64(timeout.min(1e9))));
    let mut state = gtid_state();
    while !wait_for.is_subset(&state.executed_gtids) {
        let in_time = state.wait(thd, until.flatten(), tell_stage);
        thd.check_killed()?;
        if !in_time {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What `gtid_pre_statement_checks` says of a statement
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GtidStatementStatus {
    Execute,
    /// The transaction is in the log already.
    Skip,
}

/// `gtid_pre_statement_checks`, of a statement that is neither COMMIT, BEGIN, ROLLBACK nor one that changes nothing.
pub fn gtid_pre_statement_checks(thd: &mut Thd) -> Result<GtidStatementStatus, Reported> {
    match &thd.gtid_next {
        GtidSpecification::Undefined(gtid) => {
            let gtid = gtid.to_string();
            Err(thd.my_error(ER_GTID_NEXT_TYPE_UNDEFINED_GTID, &[(&gtid).into()]))
        }
        GtidSpecification::Assigned(_) if thd.owned_gtid == OwnedGtid::None => Ok(GtidStatementStatus::Skip),
        _ => Ok(GtidStatementStatus::Execute),
    }
}

/// `gtid_reacquire_ownership_if_anonymous`
pub fn gtid_reacquire_ownership_if_anonymous(thd: &mut Thd) -> Result<(), Reported> {
    let wanted = match thd.gtid_next {
        GtidSpecification::NotYetDetermined => true,
        GtidSpecification::Anonymous => thd.owned_gtid == OwnedGtid::None,
        _ => false,
    };
    match wanted {
        true => set_gtid_next(thd, GtidSpecification::Anonymous),
        false => Ok(()),
    }
}
