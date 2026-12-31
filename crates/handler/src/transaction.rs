// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/transaction_info.h, sql/handler.cc (trans_register_ha, ha_commit_low, ha_rollback_low,
// ha_savepoint and their kind).

//! Which engines take part in the statement and in the transaction of a session, and telling them how it ends. The binary
//! log and the two phases that it needs come on top.

use crate::{HaResult, Handlerton};
use session::{Slot, Thd};
use std::sync::Arc;

/// `Transaction_ctx`
#[derive(Default)]
pub struct TransactionCtx {
    stmt: Vec<Arc<dyn Handlerton>>,
    session: Vec<Arc<dyn Handlerton>>,
    /// Savepoints, the oldest first, with the number of engines that took part then
    savepoints: Vec<(String, usize)>,
    /// An engine has rolled back the whole transaction, or wants it: `THD::transaction_rollback_request`.
    pub rollback_request: bool,
}

impl Slot for TransactionCtx {}

/// `trans_register_ha`: the engine takes part in the statement, or with `all` in the transaction.
pub fn trans_register_ha(thd: &mut Thd, all: bool, hton: &Arc<dyn Handlerton>) {
    let t = thd.slot::<TransactionCtx>();
    let list = if all { &mut t.session } else { &mut t.stmt };
    if !list.iter().any(|h| Arc::ptr_eq(h, hton)) {
        list.push(hton.clone());
    }
}

/// `thd_mark_transaction_to_rollback`
pub fn mark_transaction_to_rollback(thd: &mut Thd, all: bool) {
    thd.slot::<TransactionCtx>().rollback_request |= all;
}

impl TransactionCtx {
    fn take(&mut self, all: bool) -> Vec<Arc<dyn Handlerton>> {
        if !all {
            return std::mem::take(&mut self.stmt);
        }
        self.savepoints.clear();
        self.rollback_request = false;
        let mut list = std::mem::take(&mut self.session);
        for h in std::mem::take(&mut self.stmt) {
            if !list.iter().any(|l| Arc::ptr_eq(l, &h)) {
                list.push(h);
            }
        }
        list
    }
}

/// `ha_commit_low`: the statement, or with `all` the transaction, stays.
pub fn ha_commit_low(thd: &mut Thd, all: bool) -> HaResult<()> {
    let engines = thd.slot::<TransactionCtx>().take(all);
    engines.iter().try_for_each(|h| h.commit(thd, all))
}

/// `ha_rollback_low`: it goes.
pub fn ha_rollback_low(thd: &mut Thd, all: bool) -> HaResult<()> {
    let engines = thd.slot::<TransactionCtx>().take(all);
    let mut result = Ok(());
    for h in engines {
        result = result.and(h.rollback(thd, all));
    }
    result
}

/// `ha_savepoint`. One of the same name goes.
pub fn ha_savepoint(thd: &mut Thd, name: &str) -> HaResult<()> {
    let t = thd.slot::<TransactionCtx>();
    t.savepoints.retain(|s| !s.0.eq_ignore_ascii_case(name));
    let engines = t.session.clone();
    engines.iter().try_for_each(|h| h.savepoint_set(thd, name))?;
    let t = thd.slot::<TransactionCtx>();
    t.savepoints.push((name.to_owned(), engines.len()));
    Ok(())
}

/// Whether there is a savepoint of that name
pub fn has_savepoint(thd: &mut Thd, name: &str) -> bool {
    let t = thd.slot::<TransactionCtx>();
    t.savepoints.iter().any(|s| s.0.eq_ignore_ascii_case(name))
}

/// `ha_rollback_to_savepoint`: engines that came later roll back wholly.
pub fn ha_rollback_to_savepoint(thd: &mut Thd, name: &str) -> HaResult<()> {
    let t = thd.slot::<TransactionCtx>();
    let Some(i) = t.savepoints.iter().position(|s| s.0.eq_ignore_ascii_case(name)) else {
        return Err(errors::HaError::NO_SAVEPOINT);
    };
    t.savepoints.truncate(i + 1);
    let n = t.savepoints[i].1;
    let engines = t.session.clone();
    t.session.truncate(n);
    engines[..n].iter().try_for_each(|h| h.savepoint_rollback(thd, name))?;
    engines[n..].iter().try_for_each(|h| h.rollback(thd, true))
}

/// `ha_release_savepoint`
pub fn ha_release_savepoint(thd: &mut Thd, name: &str) -> HaResult<()> {
    let t = thd.slot::<TransactionCtx>();
    let Some(i) = t.savepoints.iter().position(|s| s.0.eq_ignore_ascii_case(name)) else {
        return Err(errors::HaError::NO_SAVEPOINT);
    };
    let n = t.savepoints.remove(i).1;
    let engines = t.session[..n].to_vec();
    engines.iter().try_for_each(|h| h.savepoint_release(thd, name))
}
