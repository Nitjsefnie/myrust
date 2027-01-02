// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lock/lock0prdt.cc, storage/innobase/include/lock0prdt.h.
//! Predicate locks: a locking search of an R-tree keeps others from inserting what it would find. It leaves its rectangle on every page that
//! it reads, and an insert into a leaf waits for those who have there one that would meet the new entry.
//!
//! C++ has a second kind, on whole pages (`LOCK_PRDT_PAGE`), which keeps pages in the tree that searches have still to read. Here the
//! searches say so themselves: see `rtr_page_is_wanted`.

use std::collections::HashSet;
use std::sync::Arc;

use gis::Mbr;
use gis::rtree_support::*;

use crate::db0err::*;
use crate::lock0lock::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::trx0trx::*;
use crate::univ::*;

/// A lock of type `LOCK_PREDICATE` with its `lock_prdt_t`
pub(crate) struct prdt_lock_t {
    pub trx: Arc<trx_shared_t>,
    pub waiting: bool,
    mbr: Mbr,
    /// What is searched for; `None`: the lock of an insert, `LOCK_X | LOCK_INSERT_INTENTION`
    op: Option<page_cur_mode_t>,
}

/// `lock_prdt_consistent`. The systems of reference do not matter: every index lies in a plane.
fn consistent(a: &Mbr, b: &Mbr, op: page_cur_mode_t) -> bool {
    match op {
        PAGE_CUR_CONTAIN => mbr_contain_cmp(None, a, b),
        PAGE_CUR_DISJOINT => mbr_disjoint_cmp(None, a, b),
        PAGE_CUR_MBR_EQUAL => mbr_equal_logically(None, a, b),
        PAGE_CUR_INTERSECT => mbr_intersect_cmp(None, a, b),
        _ => mbr_within_cmp(None, a, b),
    }
}

impl prdt_lock_t {
    fn is(&self, trx: &Arc<trx_shared_t>) -> bool {
        Arc::ptr_eq(&self.trx, trx)
    }

    /// `lock_prdt_has_to_wait`, for an insert; searches never wait.
    fn blocks(&self, trx: &Arc<trx_shared_t>, mbr: &Mbr) -> bool {
        !self.is(trx) && self.op.is_some_and(|op| consistent(&self.mbr, mbr, op))
    }
}

impl Locks {
    fn prdt_on(&self, id: page_id_t) -> impl Iterator<Item = &prdt_lock_t> {
        self.prdt.get(&id).into_iter().flatten()
    }

    /// `lock_prdt_add_to_queue`
    fn prdt_add(&mut self, id: page_id_t, l: prdt_lock_t) {
        let same =
            |o: &prdt_lock_t| o.is(&l.trx) && !o.waiting && o.op == l.op && mbr_equal_logically(None, &o.mbr, &l.mbr);
        let mine = self.of(&l.trx);
        mine.prdt_pages.insert(id);
        if l.waiting {
            mine.waiting = Some(Waiting::Prdt(id));
        } else if let Some(o) = self.prdt.entry(id).or_default().iter_mut().find(|o| same(o)) {
            o.mbr.join(&l.mbr);
            return;
        }
        self.prdt.entry(id).or_default().push(l);
    }

    /// Who is in the way of the insert that `trx` waits for on that page
    pub(crate) fn prdt_blocker(&self, id: page_id_t, trx: &Arc<trx_shared_t>) -> Option<Arc<trx_shared_t>> {
        let me = self.prdt_on(id).find(|l| l.is(trx) && l.waiting)?;
        let blocker = self.prdt_on(id).find(|l| !l.waiting && l.blocks(trx, &me.mbr));
        blocker.map(|l| l.trx.clone())
    }

    pub(crate) fn prdt_cancel_wait(&mut self, id: page_id_t, trx: &Arc<trx_shared_t>) {
        self.prdt.entry(id).or_default().retain(|l| !(l.waiting && l.is(trx)));
        self.prdt_grant(id);
    }

    /// Gives their locks to those whom none is in the way of any more.
    fn prdt_grant(&mut self, id: page_id_t) {
        let waiting: Vec<_> = self.prdt_on(id).filter(|l| l.waiting).map(|l| l.trx.clone()).collect();
        for trx in waiting {
            if let Some(b) = self.prdt_blocker(id, &trx) {
                self.wait_for(&trx, b);
                continue;
            }
            let locks = self.prdt.get_mut(&id).into_iter().flatten();
            locks
                .filter(|l| l.waiting && l.is(&trx))
                .for_each(|l| l.waiting = false);
            self.granted(&trx);
        }
        if self.prdt.get(&id).is_some_and(|l| l.is_empty()) {
            self.prdt.remove(&id);
        }
    }

    pub(crate) fn prdt_number_of(&self, trx: &Arc<trx_shared_t>, pages: &HashSet<page_id_t>) -> usize {
        pages
            .iter()
            .map(|&p| self.prdt_on(p).filter(|l| l.is(trx)).count())
            .sum()
    }

    pub(crate) fn prdt_release(&mut self, id: page_id_t, trx: &Arc<trx_shared_t>) {
        if let Some(l) = self.prdt.get_mut(&id) {
            l.retain(|l| !l.is(trx));
            self.prdt_grant(id);
        }
    }
}

/// `lock_prdt_lock`: for a search, which never waits
pub fn lock_prdt_lock(id: page_id_t, mbr: &Mbr, mode: page_cur_mode_t, trx: &Arc<trx_shared_t>) {
    let mut l = LOCKS.enter();
    // `lock_prdt_has_lock`
    let has = |o: &prdt_lock_t| o.is(trx) && !o.waiting && o.op == Some(mode) && consistent(&o.mbr, mbr, mode);
    if !l.prdt_on(id).any(has) {
        let lock = prdt_lock_t {
            trx: trx.clone(),
            waiting: false,
            mbr: *mbr,
            op: Some(mode),
        };
        l.prdt_add(id, lock);
    }
}

/// `lock_prdt_insert_check_and_lock`: whether the insert into the leaf has to wait
pub fn lock_prdt_insert_check_and_lock(mtr: &mut mtr_t, b: block_t, mbr: &Mbr, trx: &trx_t) -> DbResult<()> {
    let (id, t) = (mtr.id(b), &trx.shared);
    let mut l = LOCKS.enter();
    let blocker = l.prdt_on(id).find(|l| !l.waiting && l.blocks(t, mbr));
    if let Some(b) = blocker.map(|l| l.trx.clone()) {
        let lock = prdt_lock_t {
            trx: t.clone(),
            waiting: true,
            mbr: *mbr,
            op: None,
        };
        return Err(l.wait_or(t, SELECT_ORDINARY, b, |l| l.prdt_add(id, lock)));
    }
    drop(l);
    let (page, log) = mtr.page_mut(b);
    page_update_max_trx_id(page, trx.id, log);
    Ok(())
}

/// Gives to `to` the locks of the searches on `from` that may find something in `mbr`.
fn copy_locks(l: &mut Locks, from: page_id_t, to: page_id_t, mbr: &Mbr) {
    let wanted = |l: &&prdt_lock_t| l.op.is_some() && !mbr_disjoint_cmp(None, &l.mbr, mbr);
    let copy = |l: &prdt_lock_t| prdt_lock_t {
        trx: l.trx.clone(),
        waiting: false,
        mbr: l.mbr,
        op: l.op,
    };
    let locks: Vec<_> = l.prdt_on(from).filter(wanted).map(copy).collect();
    locks.into_iter().for_each(|lock| l.prdt_add(to, lock));
}

/// `lock_prdt_update_split`: entries of `b` have gone to `new`, where they lie in `new_mbr`.
pub(crate) fn lock_prdt_update_split(b: page_id_t, new: page_id_t, new_mbr: &Mbr) {
    copy_locks(&mut LOCKS.enter(), b, new, new_mbr);
}

/// `lock_prdt_update_parent`: after a split searches that have read `father` may find something in the halves.
pub(crate) fn lock_prdt_update_parent(father: page_id_t, left: (page_id_t, &Mbr), right: (page_id_t, &Mbr)) {
    let mut l = LOCKS.enter();
    for (id, mbr) in [left, right] {
        copy_locks(&mut l, father, id, mbr);
    }
}

/// `lock_prdt_rec_move`
pub(crate) fn lock_prdt_rec_move(to: page_id_t, from: page_id_t) {
    let mut l = LOCKS.enter();
    for lock in l.prdt.remove(&from).unwrap_or_default() {
        l.prdt_add(to, lock);
    }
}

/// `lock_prdt_page_free_from_discard`: who waits for a lock on the page looks for the leaf again.
pub(crate) fn lock_prdt_page_free_from_discard(id: page_id_t) {
    let mut l = LOCKS.enter();
    for lock in l.prdt.remove(&id).unwrap_or_default() {
        if lock.waiting {
            l.granted(&lock.trx);
        }
    }
}
