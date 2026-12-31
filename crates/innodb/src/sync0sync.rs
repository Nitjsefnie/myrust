// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/sync/sync0sync.cc, storage/innobase/include/ib0mutex.h.
//! Mutexes with a place in the latching order.

use std::ops::{Deref, DerefMut};
use std::time::Duration;

use crate::sync0debug::*;
use crate::sync0types::*;

pub struct ib_mutex_t<T> {
    level: latch_level_t,
    mutex: parking_lot::Mutex<T>,
}

pub struct ib_mutex_guard<'a, T> {
    addr: usize,
    guard: parking_lot::MutexGuard<'a, T>,
}

impl<T> ib_mutex_t<T> {
    pub const fn new(level: latch_level_t, value: T) -> Self {
        ib_mutex_t {
            level,
            mutex: parking_lot::Mutex::new(value),
        }
    }

    fn addr(&self) -> usize {
        &raw const self.mutex as *const u8 as usize
    }

    #[inline]
    pub fn enter(&self) -> ib_mutex_guard<'_, T> {
        sync_check_lock(self.addr(), self.level);
        ib_mutex_guard {
            addr: self.addr(),
            guard: self.mutex.lock(),
        }
    }

    pub fn try_enter(&self) -> Option<ib_mutex_guard<'_, T>> {
        let guard = self.mutex.try_lock()?;
        sync_check_relock(self.addr(), self.level);
        Some(ib_mutex_guard {
            addr: self.addr(),
            guard,
        })
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.mutex.get_mut()
    }
}

impl<T> Drop for ib_mutex_guard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        sync_check_unlock(self.addr);
    }
}

impl<T> Deref for ib_mutex_guard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for ib_mutex_guard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

/// `os_event_t` of those who wait for a state that a mutex guards.
#[derive(Default)]
pub struct ib_cond_t(parking_lot::Condvar);

impl ib_cond_t {
    pub const fn new() -> Self {
        ib_cond_t(parking_lot::Condvar::new())
    }

    pub fn wait<T>(&self, g: &mut ib_mutex_guard<'_, T>) {
        self.0.wait(&mut g.guard);
    }

    /// False when the time is over.
    pub fn wait_for<T>(&self, g: &mut ib_mutex_guard<'_, T>, d: Duration) -> bool {
        !self.0.wait_for(&mut g.guard, d).timed_out()
    }

    pub fn notify_all(&self) {
        self.0.notify_all();
    }

    pub fn notify_one(&self) {
        self.0.notify_one();
    }
}

/// `os_event_t` with a counter: `set()` wakes who waits now or comes later, `wait_for()` resets it.
#[derive(Default)]
pub struct os_event_t {
    set: parking_lot::Mutex<bool>,
    cond: parking_lot::Condvar,
}

impl os_event_t {
    pub const fn new() -> Self {
        os_event_t {
            set: parking_lot::Mutex::new(false),
            cond: parking_lot::Condvar::new(),
        }
    }

    pub fn set(&self) {
        let mut s = self.set.lock();
        if !*s {
            *s = true;
            self.cond.notify_all();
        }
    }

    /// Waits until the event is set or the time over, then resets it.
    pub fn wait_for(&self, d: Duration) -> bool {
        let mut s = self.set.lock();
        if !*s {
            self.cond.wait_for(&mut s, d);
        }
        std::mem::take(&mut *s)
    }
}
