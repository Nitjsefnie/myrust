// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lock/lock0lock.cc, storage/innobase/include/lock0lock.h,
// storage/innobase/include/lock0priv.h, storage/innobase/lock/lock0wait.cc, storage/innobase/include/lock0types.h.
//! Locks on records and tables. A record is named by its page and its number in the page's heap, a lock covers any
//! number of records of one page. When records move, their locks move with them: the B-tree says so.
//!
//! A change that no other transaction has asked about needs no lock object: the record's transaction number, or that of
//! the page in a secondary index, tells who made it. Who comes across such a change makes the lock for the other.
//!
//! shortcut: one mutex for all locks where C++ has 512 shards, to be split when profiles show it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::time::{Duration, Instant};

use crate::db0err::*;
use crate::dict0mem::*;
use crate::mtr0mtr::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::row0vers::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::trx0sys::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `lock_mode`
pub const LOCK_IS: u32 = 0;
pub const LOCK_IX: u32 = 1;
pub const LOCK_S: u32 = 2;
pub const LOCK_X: u32 = 3;
pub const LOCK_AUTO_INC: u32 = 4;
pub const LOCK_NONE: u32 = 5;
const LOCK_MODE_MASK: u32 = 0xF;
const LOCK_WAIT: u32 = 256;
/// The record and the gap before it
pub const LOCK_ORDINARY: u32 = 0;
/// Only the gap before the record
pub const LOCK_GAP: u32 = 512;
pub const LOCK_REC_NOT_GAP: u32 = 1024;
/// A gap lock of an insert that waits: it does not get in the way of others like it.
pub const LOCK_INSERT_INTENTION: u32 = 2048;

/// `lock_compatibility_matrix`
fn lock_mode_compatible(a: u32, b: u32) -> bool {
    const T: bool = true;
    const F: bool = false;
    const M: [[bool; 5]; 5] = [
        [T, T, T, F, T],
        [T, T, F, F, T],
        [T, F, T, F, F],
        [F, F, F, F, F],
        [T, T, F, F, F],
    ];
    M[(a & LOCK_MODE_MASK) as usize][(b & LOCK_MODE_MASK) as usize]
}

/// `lock_strength_matrix`: whether `a` allows all that `b` does
fn lock_mode_stronger_or_eq(a: u32, b: u32) -> bool {
    match (a & LOCK_MODE_MASK, b & LOCK_MODE_MASK) {
        (a, b) if a == b => true,
        (LOCK_X, b) => b != LOCK_AUTO_INC,
        (LOCK_S | LOCK_IX, LOCK_IS) => true,
        _ => false,
    }
}

/// `select_mode`: what a locking read does where it would have to wait
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum select_mode {
    #[default]
    SELECT_ORDINARY,
    SELECT_SKIP_LOCKED,
    SELECT_NOWAIT,
}
pub use select_mode::*;

struct lock_t {
    trx: Arc<trx_shared_t>,
    type_mode: u32,
    bits: Vec<u64>,
    /// `m_immutable_id`: no other lock ever has it.
    number: u64,
    /// Who has asked for it: the number of the thread and of its event, for `data_locks`
    psi: (u64, u64),
}

static NEXT_NUMBER: AtomicU64 = AtomicU64::new(1);

impl lock_t {
    fn new(trx: &Arc<trx_shared_t>, type_mode: u32) -> lock_t {
        let asks =
            psi::current_thread().map(|thread| (thread.thread_internal_id, thread.events.lock().current_event_id()));
        lock_t {
            trx: trx.clone(),
            type_mode,
            bits: Vec::new(),
            number: NEXT_NUMBER.fetch_add(1, Relaxed),
            psi: asks.unwrap_or_default(),
        }
    }

    fn has(&self, heap_no: usize) -> bool {
        self.bits
            .get(heap_no / 64)
            .is_some_and(|w| w >> (heap_no % 64) & 1 != 0)
    }

    fn set(&mut self, heap_no: usize) {
        if self.bits.len() <= heap_no / 64 {
            self.bits.resize(heap_no / 64 + 1, 0);
        }
        self.bits[heap_no / 64] |= 1 << (heap_no % 64);
    }

    fn reset(&mut self, heap_no: usize) {
        self.bits[heap_no / 64] &= !(1 << (heap_no % 64));
    }

    fn is_waiting(&self) -> bool {
        self.type_mode & LOCK_WAIT != 0
    }

    fn is(&self, trx: &Arc<trx_shared_t>) -> bool {
        Arc::ptr_eq(&self.trx, trx)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Waiting {
    Rec(page_id_t, usize),
    Table(table_id_t),
}

/// The locks of one transaction, to be found at its end
#[derive(Default)]
struct trx_locks_t {
    pages: HashSet<page_id_t>,
    tables: HashSet<table_id_t>,
    waiting: Option<Waiting>,
    /// `blocking_trx`: who is in the way; one of several
    blocking: Option<Arc<trx_shared_t>>,
    /// The order in which waits began
    reservation_no: u64,
    victim: bool,
}

#[derive(Default)]
struct Locks {
    /// Of each page: granted locks, the newest first, then the waiting ones as they came
    rec: HashMap<page_id_t, Vec<lock_t>>,
    tables: HashMap<table_id_t, Vec<lock_t>>,
    trx: HashMap<usize, trx_locks_t>,
    n_reservations: u64,
}

static LOCKS: std::sync::LazyLock<ib_mutex_t<Locks>> =
    std::sync::LazyLock::new(|| ib_mutex_t::new(SYNC_LOCK_SYS_GLOBAL, Locks::default()));

fn key(trx: &Arc<trx_shared_t>) -> usize {
    Arc::as_ptr(trx) as usize
}

/// `innodb_deadlock_detect`
pub static innobase_deadlock_detect: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Conflict {
    HAS_TO_WAIT,
    NO_CONFLICT,
    /// The other waits for a lock that this transaction has: it goes first.
    CAN_BYPASS,
}
use Conflict::*;

impl Locks {
    fn of(&mut self, trx: &Arc<trx_shared_t>) -> &mut trx_locks_t {
        self.trx.entry(key(trx)).or_default()
    }

    fn on(&self, id: page_id_t, heap_no: usize) -> impl Iterator<Item = &lock_t> {
        self.rec.get(&id).into_iter().flatten().filter(move |l| l.has(heap_no))
    }

    /// `lock_rec_has_expl`
    fn has_expl(&self, id: page_id_t, heap_no: usize, precise: u32, trx: &Arc<trx_shared_t>) -> Option<&lock_t> {
        let sup = heap_no == PAGE_HEAP_NO_SUPREMUM;
        self.on(id, heap_no).find(|l| {
            l.is(trx)
                && l.type_mode & (LOCK_INSERT_INTENTION | LOCK_WAIT) == 0
                && lock_mode_stronger_or_eq(l.type_mode, precise)
                && (sup || l.type_mode & LOCK_REC_NOT_GAP == 0 || precise & LOCK_REC_NOT_GAP != 0)
                && (sup || l.type_mode & LOCK_GAP == 0 || precise & LOCK_GAP != 0)
        })
    }

    /// `rec_lock_check_conflict`
    fn conflict(
        &self,
        id: page_id_t,
        heap_no: usize,
        type_mode: u32,
        trx: &Arc<trx_shared_t>,
        l2: &lock_t,
    ) -> Conflict {
        let (insert, gap) = (type_mode & LOCK_INSERT_INTENTION != 0, type_mode & LOCK_GAP != 0);
        if l2.is(trx)
            || lock_mode_compatible(type_mode, l2.type_mode)
            // Gap locks keep out inserts only.
            || (heap_no == PAGE_HEAP_NO_SUPREMUM || gap) && !insert
            || !insert && l2.type_mode & LOCK_GAP != 0
            || gap && l2.type_mode & LOCK_REC_NOT_GAP != 0
            || l2.type_mode & LOCK_INSERT_INTENTION != 0
        {
            return NO_CONFLICT;
        }
        let x = |m| m & LOCK_MODE_MASK == LOCK_X;
        if !insert
            && l2.is_waiting()
            && x(l2.type_mode)
            && x(type_mode)
            && self.has_expl(id, heap_no, LOCK_S | LOCK_REC_NOT_GAP, trx).is_some()
        {
            return CAN_BYPASS;
        }
        HAS_TO_WAIT
    }

    /// `lock_rec_other_has_conflicting`: whom a request has to wait for, and whether one that waits was passed by
    fn conflicting(
        &self,
        id: page_id_t,
        heap_no: usize,
        type_mode: u32,
        trx: &Arc<trx_shared_t>,
    ) -> (Option<Arc<trx_shared_t>>, bool) {
        let mut bypassed = false;
        let wait_for = self.on(id, heap_no).find(|l| {
            let c = self.conflict(id, heap_no, type_mode, trx, l);
            bypassed |= c == CAN_BYPASS;
            c == HAS_TO_WAIT
        });
        (wait_for.map(|l| l.trx.clone()), bypassed)
    }

    /// `lock_rec_add_to_queue`
    fn add_rec(&mut self, id: page_id_t, heap_no: usize, mut type_mode: u32, trx: &Arc<trx_shared_t>) {
        if heap_no == PAGE_HEAP_NO_SUPREMUM {
            type_mode &= !(LOCK_GAP | LOCK_REC_NOT_GAP);
        }
        self.of(trx).pages.insert(id);
        let locks = self.rec.entry(id).or_default();
        if type_mode & LOCK_WAIT == 0
            && let Some(l) = locks.iter_mut().find(|l| l.is(trx) && l.type_mode == type_mode)
        {
            return l.set(heap_no);
        }
        let mut l = lock_t::new(trx, type_mode);
        l.set(heap_no);
        if type_mode & LOCK_WAIT == 0 {
            locks.insert(0, l);
        } else {
            locks.push(l);
            self.of(trx).waiting = Some(Waiting::Rec(id, heap_no));
        }
    }

    /// Whom a waiting transaction waits for in its queue: `lock_has_to_wait_in_queue`
    fn blocker_in_queue(&self, trx: &Arc<trx_shared_t>) -> Option<Arc<trx_shared_t>> {
        let mine = |l: &&lock_t| l.is(trx) && l.is_waiting();
        match self.trx.get(&key(trx))?.waiting? {
            Waiting::Rec(id, heap_no) => {
                let me = self.on(id, heap_no).find(mine)?;
                let before = self.on(id, heap_no).take_while(|l| !std::ptr::eq(*l, me));
                let mut before = before.filter(|l| self.conflict(id, heap_no, me.type_mode, trx, l) == HAS_TO_WAIT);
                before.next().map(|l| l.trx.clone())
            }
            Waiting::Table(id) => {
                let locks = self.tables.get(&id)?;
                let me = locks.iter().find(mine)?;
                let mut before = locks.iter().take_while(|l| !std::ptr::eq(*l, me));
                before
                    .find(|l| !l.is(trx) && !lock_mode_compatible(me.type_mode, l.type_mode))
                    .map(|l| l.trx.clone())
            }
        }
    }

    /// `TRX_WEIGHT`
    fn weight(&self, trx: &Arc<trx_shared_t>) -> u64 {
        trx.undo_no.load(Relaxed) + self.number_of(trx).0 as u64
    }

    fn number_of(&self, trx: &Arc<trx_shared_t>) -> (usize, bool) {
        let Some(mine) = self.trx.get(&key(trx)) else {
            return (0, false);
        };
        let of = |v: Option<&Vec<lock_t>>| v.into_iter().flatten().filter(|l| l.is(trx)).count();
        let n = mine.pages.iter().map(|p| of(self.rec.get(p))).sum::<usize>()
            + mine.tables.iter().map(|t| of(self.tables.get(t))).sum::<usize>();
        (n, mine.waiting.is_some())
    }

    /// `lock_create_wait_for_edge`, `lock_update_wait_for_edge`: `trx` waits for `blocking`. If that closes a circle, one of
    /// it is given up: the one that has changed and locked least, of equals the one that came last
    /// (`lock_wait_choose_victim`). True if it is `trx`.
    fn wait_for(&mut self, trx: &Arc<trx_shared_t>, blocking: Arc<trx_shared_t>) -> bool {
        self.of(trx).blocking = Some(blocking);
        if !innobase_deadlock_detect.load(Relaxed) {
            return false;
        }
        let mut cycle = vec![trx.clone()];
        loop {
            let next = self.trx.get(&key(cycle.last().unwrap()));
            let next = next.filter(|t| t.waiting.is_some()).and_then(|t| t.blocking.clone());
            match next {
                None => return false,
                Some(t) if Arc::ptr_eq(&t, trx) => break,
                // A circle that `trx` is not in has been dealt with.
                Some(t) if cycle.iter().any(|c| Arc::ptr_eq(c, &t)) => return false,
                Some(t) => cycle.push(t),
            }
        }
        let latest = (0..cycle.len()).max_by_key(|&i| self.trx[&key(&cycle[i])].reservation_no);
        let n = cycle.len();
        cycle.rotate_left((latest.unwrap() + 1) % n);
        let mut victim = &cycle[0];
        for t in &cycle[1..] {
            if self.weight(victim) >= self.weight(t) {
                victim = t;
            }
        }
        let victim = victim.clone();
        self.of(&victim).victim = true;
        self.cancel_wait(&victim);
        Arc::ptr_eq(&victim, trx)
    }

    /// `lock_cancel_waiting_and_release`: takes the waiting request out of its queue and wakes the thread, which looks at
    /// how that came about.
    fn cancel_wait(&mut self, trx: &Arc<trx_shared_t>) {
        let t = self.of(trx);
        t.blocking = None;
        let Some(w) = t.waiting.take() else { return };
        let mine = |l: &lock_t| l.is(trx) && l.is_waiting();
        match w {
            Waiting::Rec(id, heap_no) => {
                self.rec.entry(id).or_default().retain(|l| !mine(l));
                self.grant_rec(id, heap_no, trx);
                self.tidy(id);
            }
            Waiting::Table(id) => {
                self.tables.entry(id).or_default().retain(|l| !mine(l));
                self.grant_table(id, trx);
            }
        }
        trx.wait_cond.notify_all();
    }

    fn tidy(&mut self, id: page_id_t) {
        if self.rec.get(&id).is_some_and(|l| l.is_empty()) {
            self.rec.remove(&id);
        }
    }

    /// `lock_grant`
    fn granted(&mut self, trx: &Arc<trx_shared_t>) {
        let t = self.of(trx);
        (t.waiting, t.blocking) = (None, None);
        trx.wait_cond.notify_all();
    }

    /// `lock_rec_grant_by_heap_no`: gives those their locks who waited for `released` and whom no granted lock is in the
    /// way of any more. Who waits and came earlier does not count.
    fn grant_rec(&mut self, id: page_id_t, heap_no: usize, released: &Arc<trx_shared_t>) {
        let waits = |l: &&lock_t| {
            l.is_waiting()
                && self
                    .trx
                    .get(&key(&l.trx))
                    .is_some_and(|t| !t.victim && t.blocking.as_ref().is_some_and(|b| Arc::ptr_eq(b, released)))
        };
        let waiting: Vec<_> = self.on(id, heap_no).filter(waits).map(|l| l.trx.clone()).collect();
        for trx in waiting {
            // A deadlock found meanwhile may have ended the wait.
            let mine = |l: &&lock_t| l.is(&trx) && l.is_waiting();
            let Some(me) = self.on(id, heap_no).find(mine) else {
                continue;
            };
            let blocks =
                |l: &&lock_t| !l.is_waiting() && self.conflict(id, heap_no, me.type_mode, &trx, l) == HAS_TO_WAIT;
            let blocker = self.on(id, heap_no).find(blocks).map(|l| l.trx.clone());
            if let Some(b) = blocker {
                self.wait_for(&trx, b);
                continue;
            }
            let locks = self.rec.get_mut(&id).unwrap();
            let at = locks.iter().position(|l| l.is(&trx) && l.is_waiting()).unwrap();
            let mut l = locks.remove(at);
            l.type_mode &= !LOCK_WAIT;
            locks.insert(0, l);
            self.granted(&trx);
        }
    }

    /// `lock_table_dequeue`, after the lock of `released` has gone
    fn grant_table(&mut self, id: table_id_t, released: &Arc<trx_shared_t>) {
        let waiting = |l: &Vec<lock_t>| {
            let w = l.iter().filter(|l| l.is_waiting());
            w.map(|l| l.trx.clone()).collect::<Vec<_>>()
        };
        for trx in self.tables.get(&id).map(waiting).unwrap_or_default() {
            let t = self.of(&trx);
            if t.waiting.is_none() || t.blocking.as_ref().is_some_and(|b| !Arc::ptr_eq(b, released)) {
                continue;
            }
            if let Some(b) = self.blocker_in_queue(&trx) {
                self.wait_for(&trx, b);
                continue;
            }
            let locks = self.tables.get_mut(&id).unwrap();
            let l = locks.iter_mut().find(|l| l.is(&trx) && l.is_waiting());
            l.unwrap().type_mode &= !LOCK_WAIT;
            self.granted(&trx);
        }
        if self.tables.get(&id).is_some_and(|l| l.is_empty()) {
            self.tables.remove(&id);
        }
    }

    /// `add` puts the request into the queue.
    fn wait_or(
        &mut self,
        trx: &Arc<trx_shared_t>,
        sel: select_mode,
        blocking: Arc<trx_shared_t>,
        add: impl FnOnce(&mut Self),
    ) -> dberr_t {
        match sel {
            SELECT_SKIP_LOCKED => return dberr_t::DB_SKIP_LOCKED,
            SELECT_NOWAIT => return dberr_t::DB_LOCK_NOWAIT,
            SELECT_ORDINARY => (),
        }
        self.n_reservations += 1;
        let n = self.n_reservations;
        let t = self.of(trx);
        (t.victim, t.reservation_no) = (false, n);
        add(self);
        if self.wait_for(trx, blocking) {
            self.of(trx).victim = false;
            return dberr_t::DB_DEADLOCK;
        }
        dberr_t::DB_LOCK_WAIT
    }

    /// `lock_rec_move`: from one record, which has none afterwards, to another
    fn move_rec(&mut self, to: page_id_t, to_heap: usize, from: page_id_t, from_heap: usize) {
        let Some(locks) = self.rec.get_mut(&from) else { return };
        let mut moved = Vec::new();
        for l in locks.iter_mut().filter(|l| l.has(from_heap)) {
            l.reset(from_heap);
            moved.push((l.type_mode, l.trx.clone()));
        }
        locks.retain(|l| l.bits.iter().any(|&w| w != 0));
        moved.into_iter().for_each(|(m, t)| self.add_rec(to, to_heap, m, &t));
    }

    /// `lock_rec_inherit_to_gap`
    fn inherit_to_gap(&mut self, heir: page_id_t, heir_heap: usize, id: page_id_t, heap_no: usize) {
        let inherits = |l: &&lock_t| {
            l.has(heap_no)
                && l.type_mode & LOCK_INSERT_INTENTION == 0
                // READ COMMITTED leaves no gap locked.
                && (!l.trx.skip_gap_locks.load(Relaxed) || l.trx.inherit_all.load(Relaxed))
        };
        let all = self.rec.get(&id).into_iter().flatten().filter(inherits);
        let all: Vec<_> = all.map(|l| (l.type_mode & LOCK_MODE_MASK, l.trx.clone())).collect();
        all.into_iter()
            .for_each(|(m, t)| self.add_rec(heir, heir_heap, LOCK_GAP | m, &t));
    }

    /// `lock_rec_reset_and_release_wait`: who waited for the record looks for it again.
    fn reset(&mut self, id: page_id_t, heap_no: usize) {
        let Some(locks) = self.rec.get_mut(&id) else { return };
        let mut woken = Vec::new();
        for l in locks.iter_mut().filter(|l| l.has(heap_no)) {
            l.reset(heap_no);
            if l.is_waiting() {
                woken.push(l.trx.clone());
            }
        }
        locks.retain(|l| l.bits.iter().any(|&w| w != 0));
        woken.iter().for_each(|t| self.granted(t));
        self.tidy(id);
    }

    /// `lock_rec_free_all_from_discard_page`
    fn discard(&mut self, id: page_id_t) {
        for l in self.rec.remove(&id).unwrap_or_default() {
            if l.is_waiting() {
                self.granted(&l.trx);
            }
        }
    }
}

/// The heap numbers of the records of a page from `rec` on, the supremum too
fn heap_nos(page: &[u8], rec: usize) -> impl Iterator<Item = usize> + '_ {
    let mut r = rec;
    std::iter::from_fn(move || {
        let now = (r != 0).then(|| page_rec_get_heap_no(page, r))?;
        r = if page_rec_is_supremum(r) {
            0
        } else {
            page_rec_get_next(page, r)
        };
        Some(now)
    })
}

/// Runs `f` if any of the pages has locks: most have none.
fn with_locks(mtr: &mtr_t, pages: &[block_t], f: impl FnOnce(&mut Locks)) {
    let mut l = LOCKS.enter();
    if pages.iter().any(|&b| l.rec.contains_key(&mtr.id(b))) {
        f(&mut l);
    }
}

const SUP: usize = PAGE_HEAP_NO_SUPREMUM;

/// The page was reorganized; `old` is what it was before.
pub fn lock_move_reorganize_page(mtr: &mtr_t, b: block_t, old: &[u8]) {
    with_locks(mtr, &[b], |l| {
        let (page, id) = (mtr.page(b), mtr.id(b));
        let map: HashMap<usize, usize> = heap_nos(old, page_get_infimum_offset(old))
            .zip(heap_nos(page, page_get_infimum_offset(page)))
            .collect();
        let mut waits = Vec::new();
        for lock in l.rec.get_mut(&id).into_iter().flatten() {
            let bits = std::mem::take(&mut lock.bits);
            for h in (0..bits.len() * 64).filter(|h| bits[h / 64] >> (h % 64) & 1 != 0) {
                if let Some(&new) = map.get(&h) {
                    lock.set(new);
                    if lock.is_waiting() {
                        waits.push((lock.trx.clone(), new));
                    }
                }
            }
        }
        waits
            .into_iter()
            .for_each(|(t, h)| l.of(&t).waiting = Some(Waiting::Rec(id, h)));
    });
}

/// Records from `rec` on were copied to the start of `new`.
pub fn lock_move_rec_list_end(mtr: &mtr_t, new: block_t, b: block_t, rec: usize) {
    with_locks(mtr, &[b], |l| {
        let (page, new_page) = (mtr.page(b), mtr.page(new));
        let from = if page_rec_is_infimum(rec) {
            page_rec_get_next(page, rec)
        } else {
            rec
        };
        let to = page_rec_get_next(new_page, page_get_infimum_offset(new_page));
        for (o, n) in heap_nos(page, from).zip(heap_nos(new_page, to)).filter(|p| p.0 != SUP) {
            l.move_rec(mtr.id(new), n, mtr.id(b), o);
        }
    });
}

/// Records before `rec` were copied behind `old_end` of `new`.
pub fn lock_move_rec_list_start(mtr: &mtr_t, new: block_t, b: block_t, rec: usize, old_end: usize) {
    with_locks(mtr, &[b], |l| {
        let (page, new_page) = (mtr.page(b), mtr.page(new));
        let from = page_rec_get_next(page, page_get_infimum_offset(page));
        let n = page_rec_get_n_recs_before(page, rec).saturating_sub(1);
        let to = page_rec_get_next(new_page, old_end);
        for (o, n) in heap_nos(page, from).zip(heap_nos(new_page, to)).take(n) {
            l.move_rec(mtr.id(new), n, mtr.id(b), o);
        }
    });
}

pub fn lock_update_split_right(mtr: &mtr_t, right: block_t, left: block_t) {
    with_locks(mtr, &[right, left], |l| {
        l.move_rec(mtr.id(right), SUP, mtr.id(left), SUP);
        l.inherit_to_gap(mtr.id(left), SUP, mtr.id(right), lock_get_min_heap_no(mtr, right));
    });
}

pub fn lock_update_split_left(mtr: &mtr_t, right: block_t, left: block_t) {
    with_locks(mtr, &[right, left], |l| {
        l.inherit_to_gap(mtr.id(left), SUP, mtr.id(right), lock_get_min_heap_no(mtr, right));
    });
}

pub fn lock_update_split_point(mtr: &mtr_t, right: block_t, left: block_t) {
    lock_update_split_left(mtr, right, left);
}

pub fn lock_update_merge_right(mtr: &mtr_t, right: block_t, orig_succ: usize, left: block_t) {
    with_locks(mtr, &[right, left], |l| {
        let heir = page_rec_get_heap_no(mtr.page(right), orig_succ);
        l.inherit_to_gap(mtr.id(right), heir, mtr.id(left), SUP);
        l.reset(mtr.id(left), SUP);
        l.discard(mtr.id(left));
    });
}

pub fn lock_update_merge_left(mtr: &mtr_t, left: block_t, orig_pred: usize, right: block_t) {
    with_locks(mtr, &[right, left], |l| {
        let (page, id) = (mtr.page(left), mtr.id(left));
        let next = page_rec_get_next(page, orig_pred);
        if !page_rec_is_supremum(next) {
            l.inherit_to_gap(id, page_rec_get_heap_no(page, next), id, SUP);
            l.reset(id, SUP);
        }
        l.move_rec(id, SUP, mtr.id(right), SUP);
        l.discard(mtr.id(right));
    });
}

pub fn lock_update_root_raise(mtr: &mtr_t, b: block_t, root: block_t) {
    with_locks(mtr, &[root], |l| l.move_rec(mtr.id(b), SUP, mtr.id(root), SUP));
}

pub fn lock_update_copy_and_discard(mtr: &mtr_t, new: block_t, b: block_t) {
    with_locks(mtr, &[b], |l| {
        l.move_rec(mtr.id(new), SUP, mtr.id(b), SUP);
        l.discard(mtr.id(b));
    });
}

/// All records of `b` go; `heir_heap_no` of `heir` gets their locks as gap locks.
pub fn lock_update_discard(mtr: &mtr_t, heir: block_t, heir_heap_no: usize, b: block_t) {
    with_locks(mtr, &[b], |l| {
        let (page, id) = (mtr.page(b), mtr.id(b));
        for h in heap_nos(page, page_get_infimum_offset(page)) {
            l.inherit_to_gap(mtr.id(heir), heir_heap_no, id, h);
            l.reset(id, h);
        }
        l.discard(id);
    });
}

/// The gap that a new record divides is locked on both sides of it.
pub fn lock_update_insert(mtr: &mtr_t, b: block_t, rec: usize) {
    with_locks(mtr, &[b], |l| {
        let (page, id) = (mtr.page(b), mtr.id(b));
        let (heap_no, next) = (
            page_rec_get_heap_no(page, rec),
            page_rec_get_heap_no(page, page_rec_get_next(page, rec)),
        );
        // `lock_rec_inherit_to_gap_if_gap_lock`
        let gap = |l: &&lock_t| {
            l.has(next)
                && l.type_mode & LOCK_INSERT_INTENTION == 0
                && (next == SUP || l.type_mode & LOCK_REC_NOT_GAP == 0)
        };
        let all = l.rec.get(&id).into_iter().flatten().filter(gap);
        let all: Vec<_> = all.map(|l| (l.type_mode & LOCK_MODE_MASK, l.trx.clone())).collect();
        all.into_iter()
            .for_each(|(m, t)| l.add_rec(id, heap_no, LOCK_GAP | m, &t));
    });
}

pub fn lock_update_delete(mtr: &mtr_t, b: block_t, rec: usize) {
    with_locks(mtr, &[b], |l| {
        let (page, id) = (mtr.page(b), mtr.id(b));
        let (heap_no, next) = (
            page_rec_get_heap_no(page, rec),
            page_rec_get_heap_no(page, page_rec_get_next(page, rec)),
        );
        l.inherit_to_gap(id, next, id, heap_no);
        l.reset(id, heap_no);
    });
}

/// Keeps the locks of a record on the infimum while it is out of the page.
pub fn lock_rec_store_on_page_infimum(mtr: &mtr_t, b: block_t, rec: usize) {
    with_locks(mtr, &[b], |l| {
        let id = mtr.id(b);
        l.move_rec(id, PAGE_HEAP_NO_INFIMUM, id, page_rec_get_heap_no(mtr.page(b), rec));
    });
}

pub fn lock_rec_restore_from_page_infimum(mtr: &mtr_t, b: block_t, rec: usize, donator: page_id_t) {
    let mut l = LOCKS.enter();
    l.move_rec(
        mtr.id(b),
        page_rec_get_heap_no(mtr.page(b), rec),
        donator,
        PAGE_HEAP_NO_INFIMUM,
    );
}

pub fn lock_rec_reset_and_inherit_gap_locks(heir: page_id_t, heir_heap_no: usize, id: page_id_t, heap_no: usize) {
    let mut l = LOCKS.enter();
    l.reset(heir, heir_heap_no);
    l.inherit_to_gap(heir, heir_heap_no, id, heap_no);
}

/// Lowest heap number of a record in use: `lock_get_min_heap_no`
pub fn lock_get_min_heap_no(mtr: &mtr_t, b: block_t) -> usize {
    let page = mtr.page(b);
    page_rec_get_heap_no(page, page_rec_get_next(page, page_get_infimum_offset(page)))
}

/// `lock_rec_lock`. True if a lock was made. `implicit`: none is needed if nobody else has one.
fn lock_rec_lock(
    implicit: bool,
    sel: select_mode,
    mode: u32,
    id: page_id_t,
    heap_no: usize,
    trx: &Arc<trx_shared_t>,
) -> DbResult<bool> {
    let mut l = LOCKS.enter();
    // Who has the record already needs only the gap for a next-key lock.
    let next_key = heap_no != SUP && mode & (LOCK_GAP | LOCK_REC_NOT_GAP) == 0;
    let checked = if next_key { mode | LOCK_REC_NOT_GAP } else { mode };
    if let Some(held) = l.has_expl(id, heap_no, checked, trx) {
        // `lock_reuse_for_next_key_lock`
        if next_key && held.type_mode & LOCK_REC_NOT_GAP != 0 && l.has_expl(id, heap_no, mode | LOCK_GAP, trx).is_none()
        {
            l.add_rec(id, heap_no, mode | LOCK_GAP, trx);
        }
        return Ok(false);
    }
    let (wait_for, bypassed) = l.conflicting(id, heap_no, mode, trx);
    if let Some(b) = wait_for {
        return Err(l.wait_or(trx, sel, b, |l| l.add_rec(id, heap_no, mode | LOCK_WAIT, trx)));
    }
    if !implicit || bypassed {
        l.add_rec(id, heap_no, mode, trx);
        return Ok(true);
    }
    Ok(false)
}

/// `lock_rec_convert_impl_to_expl`: the lock of the transaction that changed the record and has not ended
pub fn lock_rec_convert_impl_to_expl(
    mtr: &mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
) -> DbResult<()> {
    let page = mtr.page(b);
    let found = if index.is_clustered() {
        let id = rec_get_trx_id(page, rec, index);
        trx_sys().rw_is_active(id).map(|t| (id, t))
    } else if page_get_max_trx_id(page) < trx_sys().rw_min_trx_id() {
        // Nobody who is active has changed the page.
        None
    } else {
        row_vers_impl_x_locked(page, rec, index, offsets)?
    };
    let Some((trx_id, trx)) = found else { return Ok(()) };
    let (id, heap_no) = (mtr.id(b), page_rec_get_heap_no(page, rec));
    let mode = LOCK_X | LOCK_REC_NOT_GAP;
    let mut l = LOCKS.enter();
    // Who has ended meanwhile has released his locks, or will come here for them.
    if trx.id.load(Acquire) == trx_id
        && trx.state() != TRX_STATE_COMMITTED_IN_MEMORY
        && l.has_expl(id, heap_no, mode, &trx).is_none()
    {
        l.add_rec(id, heap_no, mode, &trx);
    }
    Ok(())
}

/// `lock_rec_insert_check_and_lock`: whether the insert after `rec` has to wait. Returns whether the new record inherits
/// gap locks.
pub fn lock_rec_insert_check_and_lock(
    mtr: &mut mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    trx: &trx_t,
) -> DbResult<bool> {
    let page = mtr.page(b);
    let (id, next) = (mtr.id(b), page_rec_get_heap_no(page, page_rec_get_next(page, rec)));
    let mut l = LOCKS.enter();
    let any = l.rec.get(&id).is_some_and(|v| v.iter().any(|l| l.has(next)));
    let mode = LOCK_X | LOCK_GAP | LOCK_INSERT_INTENTION;
    let t = &trx.shared;
    if any && let (Some(b), _) = l.conflicting(id, next, mode, t) {
        return Err(l.wait_or(t, SELECT_ORDINARY, b, |l| l.add_rec(id, next, mode | LOCK_WAIT, t)));
    }
    drop(l);
    if !index.is_clustered() {
        let (page, log) = mtr.page_mut(b);
        page_update_max_trx_id(page, trx.id, log);
    }
    Ok(any)
}

pub fn lock_clust_rec_modify_check_and_lock(
    mtr: &mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    trx: &trx_t,
) -> DbResult<()> {
    lock_rec_convert_impl_to_expl(mtr, b, rec, index, offsets)?;
    let heap_no = page_rec_get_heap_no(mtr.page(b), rec);
    lock_rec_lock(
        true,
        SELECT_ORDINARY,
        LOCK_X | LOCK_REC_NOT_GAP,
        mtr.id(b),
        heap_no,
        &trx.shared,
    )
    .map(|_| ())
}

pub fn lock_sec_rec_modify_check_and_lock(
    mtr: &mut mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    trx: &trx_t,
) -> DbResult<()> {
    debug_assert!(!index.is_clustered());
    // The lock of the record in the clustered index is there already: nobody can have changed this one.
    let heap_no = page_rec_get_heap_no(mtr.page(b), rec);
    lock_rec_lock(
        true,
        SELECT_ORDINARY,
        LOCK_X | LOCK_REC_NOT_GAP,
        mtr.id(b),
        heap_no,
        &trx.shared,
    )?;
    let (page, log) = mtr.page_mut(b);
    page_update_max_trx_id(page, trx.id, log);
    Ok(())
}

/// `lock_clust_rec_read_check_and_lock`, `lock_sec_rec_read_check_and_lock`: for a locking read. True if a lock was made.
/// `Err(DB_LOCK_WAIT)`: the caller gives up his latches and waits with [`lock_wait_suspend_thread`].
#[allow(clippy::too_many_arguments)]
pub fn lock_rec_read_check_and_lock(
    mtr: &mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    sel: select_mode,
    mode: u32,
    gap_mode: u32,
    trx: &trx_t,
) -> DbResult<bool> {
    let heap_no = page_rec_get_heap_no(mtr.page(b), rec);
    if heap_no != SUP {
        lock_rec_convert_impl_to_expl(mtr, b, rec, index, offsets)?;
    }
    lock_rec_lock(false, sel, mode | gap_mode, mtr.id(b), heap_no, &trx.shared)
}

/// `lock_rec_unlock`: gives up a lock on a record that turned out not to be wanted.
pub fn lock_rec_unlock(id: page_id_t, heap_no: usize, mode: u32, trx: &Arc<trx_shared_t>) {
    let mut l = LOCKS.enter();
    let locks = l.rec.get_mut(&id).into_iter().flatten();
    let mut mine = locks.filter(|l| l.is(trx) && l.has(heap_no) && l.type_mode == mode | LOCK_REC_NOT_GAP);
    if let Some(lock) = mine.next() {
        lock.reset(heap_no);
        l.rec.get_mut(&id).unwrap().retain(|l| l.bits.iter().any(|&w| w != 0));
        l.grant_rec(id, heap_no, trx);
        l.tidy(id);
    }
}

/// `lock_table`. A transaction that wants to change the table gets its number.
pub fn lock_table(table: &dict_table_def, mode: u32, trx: &mut trx_t, sel: select_mode) -> DbResult<()> {
    if table.is_temporary() {
        return Ok(());
    }
    if matches!(mode, LOCK_IX | LOCK_X) {
        trx.start_if_not_started(true)?;
    }
    let (id, t) = (table.id, &trx.shared);
    let mut l = LOCKS.enter();
    let locks = l.tables.entry(id).or_default();
    if locks
        .iter()
        .any(|l| l.is(t) && !l.is_waiting() && lock_mode_stronger_or_eq(l.type_mode, mode))
    {
        return Ok(());
    }
    // `lock_table_other_has_incompatible`: the last one
    let blocker = locks
        .iter()
        .rev()
        .find(|l| !l.is(t) && !lock_mode_compatible(mode, l.type_mode));
    let blocker = blocker.map(|l| l.trx.clone());
    let wait = blocker.is_some();
    let add = |l: &mut Locks| {
        let type_mode = mode | if wait { LOCK_WAIT } else { 0 };
        l.tables.entry(id).or_default().push(lock_t::new(t, type_mode));
        l.of(t).tables.insert(id);
        if wait {
            l.of(t).waiting = Some(Waiting::Table(id));
        }
    };
    if let Some(b) = blocker {
        return Err(l.wait_or(t, sel, b, add));
    }
    add(&mut l);
    Ok(())
}

/// Whether another transaction has the table's AUTO-INC lock or waits for it: `table->count_by_mode[LOCK_AUTO_INC]`
pub fn lock_table_has_autoinc(id: table_id_t) -> bool {
    let l = LOCKS.enter();
    let mut locks = l.tables.get(&id).into_iter().flatten();
    locks.any(|l| l.type_mode & LOCK_MODE_MASK == LOCK_AUTO_INC)
}

/// Gives up the AUTO-INC locks at the end of a statement: `lock_unlock_table_autoinc`
pub fn lock_unlock_table_autoinc(trx: &trx_t) {
    let mut l = LOCKS.enter();
    let Some(t) = l.trx.get(&key(&trx.shared)) else { return };
    let ids: Vec<_> = t.tables.iter().copied().collect();
    for id in ids {
        let Some(v) = l.tables.get_mut(&id) else { continue };
        let n = v.len();
        v.retain(|l| !(l.is(&trx.shared) && l.type_mode == LOCK_AUTO_INC));
        if v.len() != n {
            l.grant_table(id, &trx.shared);
        }
    }
}

/// `lock_wait_suspend_thread`: after `DB_LOCK_WAIT`, without any latch: until the lock is granted. The caller then does
/// again what he had begun. Errors: `DB_DEADLOCK` (the transaction has to be rolled back), `DB_LOCK_WAIT_TIMEOUT`,
/// `DB_INTERRUPTED`.
pub fn lock_wait_suspend_thread(trx: &trx_t, timeout: Duration) -> DbResult<()> {
    trx.owner.as_ref().inspect(|o| o.wait_begins());
    let waited = lock_wait(trx, timeout);
    trx.owner.as_ref().inspect(|o| o.wait_ends());
    waited
}

fn lock_wait(trx: &trx_t, timeout: Duration) -> DbResult<()> {
    let t = &trx.shared;
    let end = Instant::now() + timeout;
    t.wait_started.store(unix_time(), Relaxed);
    let mut l = LOCKS.enter();
    loop {
        if std::mem::take(&mut l.of(t).victim) {
            return Err(dberr_t::DB_DEADLOCK);
        }
        if l.of(t).waiting.is_none() {
            return Ok(());
        }
        let left = end.saturating_duration_since(Instant::now());
        let killed = t.killed.load(Relaxed);
        if left.is_zero() || killed {
            l.cancel_wait(t);
            return Err(if killed {
                dberr_t::DB_INTERRUPTED
            } else {
                dberr_t::DB_LOCK_WAIT_TIMEOUT
            });
        }
        t.wait_cond.wait_for(&mut l, left);
    }
}

/// `lock_trx_handle_wait` for `KILL`: a wait of the transaction ends.
pub fn lock_trx_kill(trx: &trx_shared_t) {
    trx.killed.store(true, Relaxed);
    let _l = LOCKS.enter();
    trx.wait_cond.notify_all();
}

/// `lock_trx_release_locks`
pub fn lock_trx_release_locks(trx: &Arc<trx_shared_t>) {
    let mut l = LOCKS.enter();
    let Some(mine) = l.trx.remove(&key(trx)) else { return };
    for id in mine.pages {
        let Some(v) = l.rec.get_mut(&id) else { continue };
        let waits = v.iter().any(lock_t::is_waiting);
        let mut bits: Vec<u64> = Vec::new();
        v.retain(|l| {
            if waits && l.is(trx) {
                bits.resize(bits.len().max(l.bits.len()), 0);
                bits.iter_mut().zip(&l.bits).for_each(|(a, b)| *a |= b);
            }
            !l.is(trx)
        });
        for h in (0..bits.len() * 64).filter(|h| bits[h / 64] >> (h % 64) & 1 != 0) {
            l.grant_rec(id, h, trx);
        }
        l.tidy(id);
    }
    for id in mine.tables {
        if let Some(v) = l.tables.get_mut(&id) {
            v.retain(|l| !l.is(trx));
            l.grant_table(id, trx);
        }
    }
}

/// What the monitor and `INNODB_TRX` show of the locks of a transaction
#[derive(Default)]
pub struct trx_lock_info {
    pub n_structs: u64,
    pub n_tables: u64,
    /// Records that are locked, and the bytes that all of it takes
    pub n_rows: u64,
    pub memory: u64,
    /// The lock that it waits for, in words, and as `trx_i_s_create_lock_id` names it
    pub waiting: Option<String>,
    pub lock_id: Option<String>,
}

pub fn lock_trx_info(trx: &Arc<trx_shared_t>) -> trx_lock_info {
    let l = LOCKS.enter();
    let mut out = trx_lock_info::default();
    let Some(mine) = l.trx.get(&key(trx)) else { return out };
    let mode = |m: u32| ["IS", "IX", "S", "X", "AUTO-INC"][(m & LOCK_MODE_MASK).min(4) as usize];
    let of = |v: Option<&Vec<lock_t>>| -> Vec<(u32, u64)> {
        let locks = v.into_iter().flatten().filter(|l| l.is(trx));
        locks
            .map(|l| (l.type_mode, l.bits.iter().map(|w| w.count_ones() as u64).sum()))
            .collect()
    };
    for id in &mine.pages {
        for (type_mode, rows) in of(l.rec.get(id)) {
            out.n_structs += 1;
            out.n_rows += rows;
            if type_mode & LOCK_WAIT != 0 {
                let parts = [
                    (LOCK_GAP, " locks gap before rec"),
                    (LOCK_REC_NOT_GAP, " locks rec but not gap"),
                    (LOCK_INSERT_INTENTION, " insert intention"),
                ];
                let parts = parts.iter().filter(|p| type_mode & p.0 != 0).map(|p| p.1);
                let (mode, parts) = (mode(type_mode), parts.collect::<String>());
                let (space, page) = (id.space, id.page_no);
                let text = format!("RECORD LOCKS space id {space} page no {page} lock_mode {mode}{parts} waiting");
                out.waiting = Some(text);
            }
        }
    }
    for id in &mine.tables {
        for (type_mode, _) in of(l.tables.get(id)) {
            (out.n_structs, out.n_tables) = (out.n_structs + 1, out.n_tables + 1);
            if type_mode & LOCK_WAIT != 0 {
                out.waiting = Some(format!(
                    "TABLE LOCK table id {id} lock mode {} waiting",
                    mode(type_mode)
                ));
            }
        }
    }
    out.lock_id = match mine.waiting {
        Some(Waiting::Rec(id, heap_no)) => Some(format!("{}:{}:{heap_no}", id.space, id.page_no)),
        Some(Waiting::Table(id)) => Some(id.to_string()),
        None => None,
    };
    out.memory = out.n_structs * size_of::<lock_t>() as u64;
    out
}

/// Number of locks of a transaction, waiting ones counted, and whether it waits: for `INNODB_TRX`
pub fn lock_number_of(trx: &Arc<trx_shared_t>) -> (usize, bool) {
    LOCKS.enter().number_of(trx)
}

/// What a lock is on
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum lock_place_t {
    Table(table_id_t),
    /// The page, and the record by its heap number
    Rec(page_id_t, usize),
}

/// A request for one table or record, as the tables of the performance schema show it
pub struct lock_row_t {
    pub trx: Arc<trx_shared_t>,
    pub place: lock_place_t,
    pub number: u64,
    pub psi: (u64, u64),
    type_mode: u32,
}

impl lock_row_t {
    fn of(l: &lock_t, place: lock_place_t) -> lock_row_t {
        lock_row_t {
            trx: l.trx.clone(),
            place,
            number: l.number,
            psi: l.psi,
            type_mode: l.type_mode,
        }
    }

    pub fn is_waiting(&self) -> bool {
        self.type_mode & LOCK_WAIT != 0
    }

    /// `lock_get_mode_str`
    pub fn mode(&self) -> String {
        let mode = ["IS", "IX", "S", "X", "AUTO_INC"][(self.type_mode & LOCK_MODE_MASK).min(4) as usize];
        let flags = [
            (LOCK_GAP, ",GAP"),
            (LOCK_REC_NOT_GAP, ",REC_NOT_GAP"),
            (LOCK_INSERT_INTENTION, ",INSERT_INTENTION"),
        ];
        let flags = flags.iter().filter(|flag| self.type_mode & flag.0 != 0);
        std::iter::once(mode).chain(flags.map(|flag| flag.1)).collect()
    }
}

/// `All_locks_iterator`: those on tables, then those on records
pub fn lock_rows() -> Vec<lock_row_t> {
    let l = LOCKS.enter();
    let mut rows = Vec::new();
    for (&id, locks) in &l.tables {
        rows.extend(locks.iter().map(|lock| lock_row_t::of(lock, lock_place_t::Table(id))));
    }
    for (&id, locks) in &l.rec {
        for lock in locks {
            let records = (0..lock.bits.len() * 64).filter(|&heap_no| lock.has(heap_no));
            rows.extend(records.map(|heap_no| lock_row_t::of(lock, lock_place_t::Rec(id, heap_no))));
        }
    }
    rows
}

/// `locksys::find_blockers`, of every request that waits: itself, and one that is in its way
pub fn lock_wait_rows() -> Vec<(lock_row_t, lock_row_t)> {
    let l = LOCKS.enter();
    let mut rows = Vec::new();
    for (&trx, waiting) in l.trx.iter().filter_map(|(trx, t)| Some((trx, t.waiting?))) {
        let (place, locks): (_, Vec<&lock_t>) = match waiting {
            Waiting::Rec(id, heap_no) => (lock_place_t::Rec(id, heap_no), l.on(id, heap_no).collect()),
            Waiting::Table(id) => (
                lock_place_t::Table(id),
                l.tables.get(&id).into_iter().flatten().collect(),
            ),
        };
        let Some(i) = locks.iter().position(|lock| lock.is_waiting() && key(&lock.trx) == trx) else {
            continue;
        };
        let me = locks[i];
        let is_in_the_way = |other: &&&lock_t| match waiting {
            Waiting::Rec(id, heap_no) => l.conflict(id, heap_no, me.type_mode, &me.trx, other) == HAS_TO_WAIT,
            Waiting::Table(_) => !other.is(&me.trx) && !lock_mode_compatible(me.type_mode, other.type_mode),
        };
        let row = |lock: &&lock_t| (lock_row_t::of(me, place), lock_row_t::of(lock, place));
        rows.extend(locks[..i].iter().filter(is_in_the_way).map(row));
    }
    rows
}
