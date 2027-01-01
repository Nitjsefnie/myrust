// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/sync/sync0rw.cc, storage/innobase/include/sync0rw.h,
// storage/innobase/include/sync0rw.ic.
//! The read-write latch of pages and index trees. S goes with S and SX, SX with S only, X with nothing. The thread that
//! holds X or SX may take either again; X taken over SX waits for the readers to leave.
//!
//! `lock_word`: `X_LOCK_DECR` when free, less 1 for each reader, less `X_LOCK_HALF_DECR` for SX, less `X_LOCK_DECR` for X.

use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering::*};
use std::time::Duration;

use crate::sync0debug::*;
use crate::sync0types::*;

pub const X_LOCK_DECR: i32 = 0x2000_0000;
pub const X_LOCK_HALF_DECR: i32 = 0x1000_0000;
/// Rounds of spinning before a thread sleeps
const N_SPIN_WAIT_ROUNDS: u32 = 30;
/// `srv_fatal_semaphore_wait_threshold`, for debug builds only: a deadlock of latches ends the test that has it.
const FATAL_SEMAPHORE_WAIT: Duration = Duration::from_secs(60);

pub const RW_S_LATCH: u32 = 1;
pub const RW_X_LATCH: u32 = 2;
pub const RW_SX_LATCH: u32 = 4;
pub const RW_NO_LATCH: u32 = 8;

pub struct rw_lock_t {
    lock_word: AtomicI32,
    /// How often the owner has SX
    sx_recursive: AtomicU32,
    waiters: AtomicU32,
    level: latch_level_t,
    mutex: parking_lot::Mutex<()>,
    cond: parking_lot::Condvar,
    /// The thread that has X or SX, 0 if none
    writer_thread: AtomicUsize,
}

/// A number no other living thread has
#[inline]
pub fn os_thread_id() -> usize {
    thread_local!(static ID: u8 = const { 0 });
    ID.with(|x| &raw const *x as usize)
}

impl rw_lock_t {
    pub const fn new(level: latch_level_t) -> Self {
        rw_lock_t {
            lock_word: AtomicI32::new(X_LOCK_DECR),
            sx_recursive: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
            level,
            mutex: parking_lot::Mutex::new(()),
            cond: parking_lot::Condvar::new(),
            writer_thread: AtomicUsize::new(0),
        }
    }

    fn addr(&self) -> usize {
        &raw const *self as usize
    }

    fn word_decr(&self, amount: i32, threshold: i32) -> bool {
        let mut w = self.lock_word.load(Relaxed);
        while w > threshold {
            match self.lock_word.compare_exchange_weak(w, w - amount, SeqCst, Relaxed) {
                Ok(_) => return true,
                Err(now) => w = now,
            }
        }
        false
    }

    #[inline]
    fn is_owner(&self) -> bool {
        self.writer_thread.load(Relaxed) == os_thread_id()
    }

    /// Repeats `f` until it succeeds, first spinning for as long as `hopeless` says, then asleep.
    fn wait_until(&self, f: impl Fn() -> bool, hopeless: impl Fn(i32) -> bool) {
        for _ in 0..N_SPIN_WAIT_ROUNDS {
            if !hopeless(self.lock_word.load(Relaxed)) && f() {
                return;
            }
            std::hint::spin_loop();
        }
        self.waiters.fetch_add(1, SeqCst);
        let mut g = self.mutex.lock();
        while !f() {
            if !cfg!(debug_assertions) {
                self.cond.wait(&mut g);
            } else if self.cond.wait_for(&mut g, FATAL_SEMAPHORE_WAIT).timed_out() {
                if f() {
                    break;
                }
                sync_long_wait(self.level, self.lock_word.load(Relaxed));
            }
        }
        drop(g);
        self.waiters.fetch_sub(1, SeqCst);
    }

    #[inline]
    fn wake(&self) {
        if self.waiters.load(SeqCst) != 0 {
            drop(self.mutex.lock());
            self.cond.notify_all();
        }
    }

    #[inline]
    pub fn s_lock_nowait(&self) -> bool {
        let ok = self.word_decr(1, 0);
        if ok {
            sync_check_relock(self.addr(), self.level);
        }
        ok
    }

    #[inline]
    pub fn s_lock(&self) {
        debug_assert!(!self.own(RW_X_LATCH), "S asked for by the thread that has X");
        sync_check_lock(self.addr(), self.level);
        if !self.word_decr(1, 0) {
            self.wait_until(|| self.word_decr(1, 0), |w| w <= 0);
        }
    }

    #[inline]
    pub fn s_unlock(&self) {
        sync_check_unlock(self.addr());
        let w = self.lock_word.fetch_add(1, SeqCst) + 1;
        if w == 0 || w == -X_LOCK_HALF_DECR {
            self.wake();
        }
    }

    fn x_lock_low(&self) -> bool {
        if self.word_decr(X_LOCK_DECR, X_LOCK_HALF_DECR) {
            self.writer_thread.store(os_thread_id(), Relaxed);
            let free = |w| w >= 0;
            if !free(self.lock_word.load(SeqCst)) {
                self.wait_until(|| free(self.lock_word.load(SeqCst)), |_| false);
            }
        } else if self.is_owner() {
            if self.word_decr(X_LOCK_DECR, 0) {
                // The thread had SX: the readers are still to leave.
                let free = |w| w >= -X_LOCK_HALF_DECR;
                if !free(self.lock_word.load(SeqCst)) {
                    self.wait_until(|| free(self.lock_word.load(SeqCst)), |_| false);
                }
            } else {
                let w = self.lock_word.load(Relaxed);
                let less = if w == 0 || w == -X_LOCK_HALF_DECR {
                    X_LOCK_DECR
                } else {
                    1
                };
                self.lock_word.fetch_sub(less, SeqCst);
            }
        } else {
            return false;
        }
        true
    }

    #[inline]
    pub fn x_lock(&self) {
        if self.is_owner() {
            sync_check_relock(self.addr(), self.level);
        } else {
            sync_check_lock(self.addr(), self.level);
        }
        if !self.x_lock_low() {
            self.wait_until(|| self.x_lock_low_queued(), |w| w <= X_LOCK_HALF_DECR);
            let free = || self.lock_word.load(SeqCst) >= 0;
            if !free() {
                self.wait_until(free, |_| false);
            }
        }
    }

    /// Reserves the latch for writing; readers may still be in.
    fn x_lock_low_queued(&self) -> bool {
        let ok = self.word_decr(X_LOCK_DECR, X_LOCK_HALF_DECR);
        if ok {
            self.writer_thread.store(os_thread_id(), Relaxed);
        }
        ok
    }

    pub fn x_lock_nowait(&self) -> bool {
        if self.lock_word.compare_exchange(X_LOCK_DECR, 0, SeqCst, Relaxed).is_ok() {
            self.writer_thread.store(os_thread_id(), Relaxed);
        } else if self.is_owner() && self.own(RW_X_LATCH) {
            let w = self.lock_word.load(Relaxed);
            let less = if w == 0 || w == -X_LOCK_HALF_DECR {
                X_LOCK_DECR
            } else {
                1
            };
            self.lock_word.fetch_sub(less, SeqCst);
        } else {
            return false;
        }
        sync_check_relock(self.addr(), self.level);
        true
    }

    pub fn x_unlock(&self) {
        debug_assert!(self.own(RW_X_LATCH));
        sync_check_unlock(self.addr());
        let w = self.lock_word.load(Relaxed);
        if w == 0 {
            self.writer_thread.store(0, Relaxed);
        }
        // Between -2 X and -(2 X + SX) every further X counted 1.
        let more = if w == 0 || w == -X_LOCK_HALF_DECR || w == -X_LOCK_DECR || w == -(X_LOCK_DECR + X_LOCK_HALF_DECR) {
            X_LOCK_DECR
        } else {
            1
        };
        let now = self.lock_word.fetch_add(more, SeqCst) + more;
        if now > 0 {
            self.wake();
        }
    }

    fn sx_lock_low(&self) -> bool {
        if self.word_decr(X_LOCK_HALF_DECR, X_LOCK_HALF_DECR) {
            self.writer_thread.store(os_thread_id(), Relaxed);
            self.sx_recursive.store(1, Relaxed);
            return true;
        }
        if self.is_owner() {
            if self.sx_recursive.fetch_add(1, Relaxed) == 0 {
                self.lock_word.fetch_sub(X_LOCK_HALF_DECR, SeqCst);
            }
            return true;
        }
        false
    }

    pub fn sx_lock(&self) {
        if self.is_owner() {
            sync_check_relock(self.addr(), self.level);
        } else {
            sync_check_lock(self.addr(), self.level);
        }
        if !self.sx_lock_low() {
            self.wait_until(|| self.sx_lock_low(), |w| w <= X_LOCK_HALF_DECR);
        }
    }

    pub fn sx_lock_nowait(&self) -> bool {
        let ok = self.sx_lock_low();
        if ok {
            sync_check_relock(self.addr(), self.level);
        }
        ok
    }

    pub fn sx_unlock(&self) {
        debug_assert!(self.own(RW_SX_LATCH));
        sync_check_unlock(self.addr());
        if self.sx_recursive.fetch_sub(1, Relaxed) == 1 {
            // Under X the owner stays.
            if self.lock_word.load(Relaxed) > 0 {
                self.writer_thread.store(0, Relaxed);
            }
            if self.lock_word.fetch_add(X_LOCK_HALF_DECR, SeqCst) > 0 {
                self.wake();
            }
        }
    }

    /// `rw_lock_own` for X and SX, whose owner is known
    pub fn own(&self, latch: u32) -> bool {
        if !self.is_owner() {
            return false;
        }
        match latch {
            RW_X_LATCH => self.lock_word.load(Relaxed) <= 0,
            RW_SX_LATCH => self.sx_recursive.load(Relaxed) > 0,
            _ => false,
        }
    }

    /// Whether any thread has the latch
    pub fn is_locked(&self) -> bool {
        self.lock_word.load(SeqCst) != X_LOCK_DECR
    }

    pub fn lock(&self, latch: u32) {
        match latch {
            RW_S_LATCH => self.s_lock(),
            RW_X_LATCH => self.x_lock(),
            RW_SX_LATCH => self.sx_lock(),
            _ => (),
        }
    }

    pub fn lock_nowait(&self, latch: u32) -> bool {
        match latch {
            RW_S_LATCH => self.s_lock_nowait(),
            RW_X_LATCH => self.x_lock_nowait(),
            RW_SX_LATCH => self.sx_lock_nowait(),
            _ => true,
        }
    }

    pub fn unlock(&self, latch: u32) {
        match latch {
            RW_S_LATCH => self.s_unlock(),
            RW_X_LATCH => self.x_unlock(),
            RW_SX_LATCH => self.sx_unlock(),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// Writers under X and under SX+X add to two numbers which readers must see equal.
    #[test]
    fn many_threads() {
        let l = rw_lock_t::new(SYNC_NO_ORDER_CHECK);
        let (a, b) = (AtomicU64::new(0), AtomicU64::new(0));
        let add = || {
            let v = a.load(Relaxed) + 1;
            a.store(v, Relaxed);
            std::hint::spin_loop();
            b.store(v, Relaxed);
        };
        std::thread::scope(|s| {
            for t in 0..8 {
                let (l, a, b, add) = (&l, &a, &b, &add);
                s.spawn(move || {
                    for i in 0..5000 {
                        match (i + t) % 5 {
                            0 => {
                                l.x_lock();
                                l.x_lock();
                                l.sx_lock();
                                add();
                                l.x_unlock();
                                l.sx_unlock();
                                l.x_unlock();
                            }
                            1 => {
                                l.sx_lock();
                                let v = a.load(Relaxed);
                                l.x_lock();
                                assert_eq!(v, a.load(Relaxed));
                                l.x_lock();
                                add();
                                l.x_unlock();
                                l.x_unlock();
                                l.sx_unlock();
                            }
                            2 if l.x_lock_nowait() => {
                                add();
                                l.x_unlock();
                            }
                            _ => {
                                l.s_lock();
                                assert_eq!(a.load(Relaxed), b.load(Relaxed));
                                l.s_unlock();
                            }
                        }
                    }
                });
            }
        });
        assert!(!l.is_locked());
        assert!(a.load(Relaxed) >= 8 * 2000);
    }
}
