// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/transaction_info.h, sql/handler.cc (trans_register_ha, ha_commit_low, ha_rollback_low,
// ha_savepoint and their kind).

//! Which engines take part in the statement and in the transaction of a session, and telling them how it ends. The binary
//! log and the two phases that it needs come on top.

use crate::{HaResult, Handlerton, installed_engines};
use errors::{ER_CHECK_NOT_IMPLEMENTED, ER_ERROR_DURING_COMMIT, ER_ERROR_DURING_ROLLBACK, ER_GET_ERRNO, HaError};
use session::{Reported, SERVER_STATUS_IN_TRANS, SERVER_STATUS_IN_TRANS_READONLY, Severity, Slot, Thd};
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `Ha_trx_info`
#[derive(Clone, Debug)]
struct HaTrxInfo {
    ht: Arc<dyn Handlerton>,
    /// It has changed a table that others see.
    read_write: bool,
}

struct Savepoint {
    name: String,
    /// What the engines know it by.
    engine_name: String,
    /// Whether it is one of the transaction, or of the statement that a function or trigger runs in; and how many engines took part then
    all: bool,
    engines: usize,
    /// How many locks on names the session had: `mdl_savepoint`, of the owner of those.
    mdl: (usize, usize),
}

/// `Transaction_ctx`
#[derive(Default)]
pub struct TransactionCtx {
    stmt: Vec<HaTrxInfo>,
    session: Vec<HaTrxInfo>,
    /// The oldest first
    savepoints: Vec<Savepoint>,
    /// Where those of the function or trigger that runs begin: it does not see the others (`reset_sub_statement_state`).
    level_start: usize,
    /// An engine has rolled back the whole transaction, or wants it: `THD::transaction_rollback_request`.
    pub rollback_request: bool,
    /// An engine has to be told how a statement of DDL ends.
    ddl: bool,
}

impl Slot for TransactionCtx {}

fn same_name(a: &str, b: &str) -> bool {
    system_charset_info.strnncoll(a.as_bytes(), b.as_bytes(), false) == 0
}

/// `trans_register_ha`: the engine takes part in the statement, or with `all` in the transaction.
pub fn trans_register_ha(thd: &mut Thd, all: bool, hton: &Arc<dyn Handlerton>) {
    if all {
        thd.server_status |= SERVER_STATUS_IN_TRANS;
        if thd.tx_read_only {
            thd.server_status |= SERVER_STATUS_IN_TRANS_READONLY;
        }
    }
    thd.start_transaction_psi();
    let t = thd.slot::<TransactionCtx>();
    let list = if all { &mut t.session } else { &mut t.stmt };
    if !list.iter().any(|h| Arc::ptr_eq(&h.ht, hton)) {
        list.push(HaTrxInfo {
            ht: hton.clone(),
            read_write: false,
        });
    }
}

/// `handler::mark_trx_read_write`: the engine has changed a table of the statement.
pub fn mark_trx_read_write(thd: &mut Thd, hton: &Arc<dyn Handlerton>) {
    let mut list = thd.slot::<TransactionCtx>().stmt.iter_mut();
    if let Some(h) = list.find(|h| Arc::ptr_eq(&h.ht, hton)) {
        h.read_write = true;
    }
}

/// `XID`, as an application names a transaction
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct XaXid {
    pub format_id: i32,
    pub gtrid: Vec<u8>,
    pub bqual: Vec<u8>,
}

/// `commit_list` of `ha_recover`: the transactions that the binary log has and the engines may have prepared only. Set before the engines start.
pub static COMMITTED_XIDS: OnceLock<HashSet<u64>> = OnceLock::new();

/// `ha_prepare_low`: each engine can commit from now on, also after a crash.
pub fn ha_prepare_low(thd: &mut Thd, all: bool) -> Result<(), Reported> {
    let engines = thd.slot::<TransactionCtx>().list(all).clone();
    each(thd, &engines, ER_ERROR_DURING_COMMIT, |thd, h| {
        thd.shared.status.ha_prepare_count.add(1);
        h.prepare(thd, all)
    })
}

/// `set_prepared_in_tc_in_engines`: the transaction can be committed from now on, whatever happens.
pub fn ha_prepare_xa(thd: &mut Thd, xid: &XaXid) -> Result<(), Reported> {
    let engines = thd.slot::<TransactionCtx>().session.clone();
    each(thd, &engines, ER_ERROR_DURING_COMMIT, |thd, h| h.prepare_xa(thd, xid))
}

/// `detach_native_trx_one_ht`: the engines keep the transaction, and the session is rid of it.
pub fn ha_detach_xa(thd: &mut Thd, xid: &XaXid) {
    let t = thd.slot::<TransactionCtx>();
    t.stmt.clear();
    for h in std::mem::take(&mut t.session) {
        h.ht.detach_xa(thd, xid);
    }
}

/// `commit_by_xid`, `rollback_by_xid`. `None`: no engine knows the transaction.
pub fn ha_second_phase_xa(xid: &XaXid, commits: bool) -> Option<HaResult<()>> {
    installed_engines()
        .iter()
        .filter_map(|h| h.second_phase_xa(xid, commits))
        .reduce(|a, b| a.and(b))
}

/// `recover`: the transactions that are prepared
pub fn ha_recover_xa() -> Vec<XaXid> {
    let mut all: Vec<XaXid> = installed_engines().iter().flat_map(|h| h.recover_xa()).collect();
    all.dedup();
    all
}

/// The engine wants `Handlerton::post_ddl` at the end of the statement.
pub fn register_ddl(thd: &mut Thd) {
    thd.slot::<TransactionCtx>().ddl = true;
}

/// `handlerton::post_ddl` of each engine, if one has asked for it. `committed`: the dictionary has the changes.
pub fn ha_post_ddl(thd: &mut Thd, committed: bool) {
    if std::mem::take(&mut thd.slot::<TransactionCtx>().ddl) {
        installed_engines().iter().for_each(|h| h.post_ddl(thd, committed));
    }
}

/// `thd_mark_transaction_to_rollback`
pub fn mark_transaction_to_rollback(thd: &mut Thd, all: bool) {
    thd.slot::<TransactionCtx>().rollback_request |= all;
}

impl TransactionCtx {
    fn list(&mut self, all: bool) -> &mut Vec<HaTrxInfo> {
        if all { &mut self.session } else { &mut self.stmt }
    }

    /// `is_active`: an engine takes part.
    pub fn is_active(&self, all: bool) -> bool {
        !if all { &self.session } else { &self.stmt }.is_empty()
    }

    /// `ha_check_and_coalesce_trx_read_only`: how many engines have changed something. What the statement did the transaction has done.
    pub fn rw_ha_count(&mut self, all: bool) -> usize {
        if !all {
            for h in &self.stmt {
                if let Some(whole) = self.session.iter_mut().find(|s| Arc::ptr_eq(&s.ht, &h.ht)) {
                    whole.read_write |= h.read_write;
                }
            }
        }
        self.list(all).iter().filter(|h| h.read_write).count()
    }

    /// `cleanup`
    pub fn cleanup(&mut self) {
        self.savepoints.clear();
    }

    fn find_savepoint(&self, name: &str) -> Option<usize> {
        let own = &self.savepoints[self.level_start.min(self.savepoints.len())..];
        let place = own.iter().rposition(|s| same_name(&s.name, name))?;
        Some(self.level_start + place)
    }

    /// `reset_sub_statement_state`: gives what `leave_savepoint_level` wants.
    pub fn enter_savepoint_level(&mut self) -> usize {
        std::mem::replace(&mut self.level_start, self.savepoints.len())
    }

    /// Whether there is a savepoint of that name
    pub fn has_savepoint(&self, name: &str) -> bool {
        self.find_savepoint(name).is_some()
    }

    /// The locks on names that there were at the savepoint
    pub fn mdl_savepoint(&self, name: &str) -> Option<(usize, usize)> {
        self.find_savepoint(name).map(|i| self.savepoints[i].mdl)
    }
}

fn failed(thd: &mut Thd, code: u32, e: HaError) -> Reported {
    let text = error_log::my_strerror(&std::io::Error::from_raw_os_error(e.0));
    thd.my_error(code, &[e.0.into(), (&text).into()])
}

/// Asks each engine; what one has against it does not stop the others.
fn each(
    thd: &mut Thd,
    engines: &[HaTrxInfo],
    code: u32,
    mut f: impl FnMut(&mut Thd, &dyn Handlerton) -> HaResult<()>,
) -> Result<(), Reported> {
    let mut result = Ok(());
    for h in engines {
        if let Err(e) = f(thd, &*h.ht) {
            result = Err(failed(thd, code, e));
        }
    }
    result
}

/// `ha_commit_low`: what the statement, or with `all` the transaction, has done stays.
pub fn ha_commit_low(thd: &mut Thd, all: bool) -> Result<(), Reported> {
    let engines = std::mem::take(thd.slot::<TransactionCtx>().list(all));
    let result = each(thd, &engines, ER_ERROR_DURING_COMMIT, |thd, h| {
        thd.shared.status.ha_commit_count.add(1);
        h.commit(thd, all)
    });
    if all {
        thd.slot::<TransactionCtx>().cleanup();
    }
    result
}

/// `ha_rollback_low`: it goes.
pub fn ha_rollback_low(thd: &mut Thd, all: bool) -> Result<(), Reported> {
    let engines = std::mem::take(thd.slot::<TransactionCtx>().list(all));
    each(thd, &engines, ER_ERROR_DURING_ROLLBACK, |thd, h| {
        thd.shared.status.ha_rollback_count.add(1);
        h.rollback(thd, all)
    })
}

/// `ha_savepoint`. One of the same name goes.
pub fn ha_savepoint(thd: &mut Thd, name: &str, mdl: (usize, usize)) -> Result<(), Reported> {
    if let Some(i) = thd.slot::<TransactionCtx>().find_savepoint(name) {
        release(thd, i)?;
        thd.slot::<TransactionCtx>().savepoints.remove(i);
    }
    let all = thd.in_sub_stmt == 0;
    let t = thd.slot::<TransactionCtx>();
    let engines = t.list(all).clone();
    let engine_name = match t.level_start {
        0 => name.to_owned(),
        level => format!("{name}\0{level}"),
    };
    let mut result = Ok(());
    for h in &engines {
        match h.ht.savepoint_set(thd, &engine_name) {
            Ok(()) => {}
            Err(HaError::UNSUPPORTED) => return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["SAVEPOINT".into()])),
            Err(e) => result = Err(failed(thd, ER_GET_ERRNO, e)),
        }
        thd.shared.status.ha_savepoint_count.add(1);
    }
    result?;
    thd.slot::<TransactionCtx>().savepoints.push(Savepoint {
        name: name.to_owned(),
        engine_name,
        all,
        engines: engines.len(),
        mdl,
    });
    Ok(())
}

/// `ha_rollback_to_savepoint`: engines that came later roll back wholly. The savepoints after it are gone.
pub fn ha_rollback_to_savepoint(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    let t = thd.slot::<TransactionCtx>();
    let i = t.find_savepoint(name).expect("the caller has looked");
    t.savepoints.truncate(i + 1);
    let (n, name, all) = (
        t.savepoints[i].engines,
        t.savepoints[i].engine_name.clone(),
        t.savepoints[i].all,
    );
    let engines = t.list(all).clone();
    t.list(all).truncate(n);
    let result = each(thd, &engines[..n], ER_ERROR_DURING_ROLLBACK, |thd, h| {
        thd.shared.status.ha_savepoint_rollback_count.add(1);
        h.savepoint_rollback(thd, &name)
    });
    let later = each(thd, &engines[n..], ER_ERROR_DURING_ROLLBACK, |thd, h| {
        thd.shared.status.ha_rollback_count.add(1);
        h.rollback(thd, all)
    });
    result.and(later)
}

/// `ha_rollback_to_savepoint_can_release_mdl`
pub fn ha_rollback_to_savepoint_can_release_mdl(thd: &mut Thd) -> bool {
    let engines = thd.slot::<TransactionCtx>().session.clone();
    engines.iter().all(|h| h.ht.savepoint_rollback_can_release_mdl(thd))
}

/// `restore_sub_statement_state`: the savepoints that the function or trigger leaves behind are gone.
pub fn leave_savepoint_level(thd: &mut Thd, outer: usize) {
    let t = thd.slot::<TransactionCtx>();
    let start = std::mem::replace(&mut t.level_start, outer);
    if start < t.savepoints.len() {
        let _ = release(thd, start);
        thd.slot::<TransactionCtx>().savepoints.truncate(start);
    }
}

/// Tells the engines that a savepoint goes.
fn release(thd: &mut Thd, i: usize) -> Result<(), Reported> {
    let t = thd.slot::<TransactionCtx>();
    let (n, name, all) = (
        t.savepoints[i].engines,
        t.savepoints[i].engine_name.clone(),
        t.savepoints[i].all,
    );
    let engines: Vec<HaTrxInfo> = t.list(all).iter().take(n).cloned().collect();
    each(thd, &engines, ER_GET_ERRNO, |thd, h| h.savepoint_release(thd, &name))
}

/// `ha_release_savepoint`; those after it are gone as well.
pub fn ha_release_savepoint(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    let found = thd.slot::<TransactionCtx>().find_savepoint(name);
    let i = found.expect("the caller has looked");
    let result = release(thd, i);
    thd.slot::<TransactionCtx>().savepoints.truncate(i);
    result
}

/// `ha_start_consistent_snapshot`
pub fn ha_start_consistent_snapshot(thd: &mut Thd) {
    let mut none = true;
    for h in installed_engines() {
        none &= matches!(h.start_consistent_snapshot(thd, &h), Err(HaError::UNSUPPORTED));
    }
    if none {
        let text = b"This MySQL server does not support any consistent-read capable storage engine";
        thd.push_warning_text(Severity::Warning, errors::ER_UNKNOWN_ERROR, text.to_vec());
    }
}

/// `ha_close_connection`
pub fn ha_close_connection(thd: &mut Thd) {
    installed_engines().iter().for_each(|h| h.close_connection(thd));
}
