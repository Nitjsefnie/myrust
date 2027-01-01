// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/thr_lock.cc, include/thr_lock.h.

//! Locks on whole tables, for engines that lock no rows. Of two kinds, for reading and for writing; who writes goes before who reads, but for
//! `LOW_PRIORITY` and `HIGH_PRIORITY`.
//!
//! An engine may let rows be added at the end of a table while others read (`WriteConcurrentInsert`): who has the lock then sees as much of the
//! table as there was when he got it (`ThrLockStatus`).

use crate::ThrLockType;
use session::{KilledState, Thd, stages};
use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `enum_thr_lock_result`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThrLockResult {
    Success,
    Aborted,
    WaitTimeout,
    Deadlock,
}

/// `locks_immediate`, `locks_waited`: `Table_locks_immediate`, `Table_locks_waited`.
pub static LOCKS_IMMEDIATE: AtomicU64 = AtomicU64::new(0);
pub static LOCKS_WAITED: AtomicU64 = AtomicU64::new(0);

/// A lock that is held or waited for.
#[derive(Clone, Copy, Debug)]
struct Holder {
    /// The number of its `ThrLockData`.
    id: u64,
    /// The session.
    owner: u32,
    lock_type: ThrLockType,
}

#[derive(Debug, Default)]
struct Queues {
    read_wait: VecDeque<Holder>,
    read: Vec<Holder>,
    write_wait: VecDeque<Holder>,
    write: Vec<Holder>,
    write_lock_count: u64,
    read_no_write_count: u32,
}

/// What an engine remembers of a table for one opening of it: how many rows there are, how long the files.
pub type LockedStatus = Arc<dyn Any + Send + Sync>;

/// `THR_LOCK::check_status`, `get_status`, `update_status`: the table's side of a concurrent insert, asked while the lock's own mutex is held.
pub trait ThrLockStatus: Send + Sync + std::fmt::Debug {
    /// Rows cannot be added at the end now: a concurrent insert becomes a write.
    fn check_status(&self) -> bool;
    /// A copy of what the table has.
    fn get_status(&self) -> LockedStatus;
    /// The table takes over what the writer's copy has become.
    fn update_status(&self, status: &LockedStatus);
}

/// `THR_LOCK`: the lock of a table, one for all who have it open.
#[derive(Debug, Default)]
pub struct ThrLock {
    queues: Mutex<Queues>,
    changed: Condvar,
    status: Option<Box<dyn ThrLockStatus>>,
}

/// `THR_LOCK_DATA`: the lock as one opening of the table holds it.
#[derive(Debug)]
pub struct ThrLockData {
    lock: Arc<ThrLock>,
    id: u64,
    /// What is wanted, or held.
    pub lock_type: ThrLockType,
    /// What the holder sees of the table; `None`: the table as it is.
    pub status: Option<LockedStatus>,
    /// The holder adds rows at the end only.
    pub concurrent_insert: bool,
    /// `m_psi`: who measures the waits for it
    pub psi: Option<Arc<psi::TableHandle>>,
    /// `status` is another than the engine knows; it sets this back.
    pub status_changed: bool,
}

fn owned_by(list: &[Holder], owner: u32) -> bool {
    list.iter().any(|h| h.owner == owner)
}

fn take(list: &mut VecDeque<Holder>, id: u64) -> bool {
    let place = list.iter().position(|h| h.id == id);
    place.map(|i| list.remove(i)).is_some()
}

impl ThrLock {
    pub fn new() -> Arc<ThrLock> {
        Arc::default()
    }

    /// A lock whose table can have rows added while it is read.
    pub fn with_status(status: Box<dyn ThrLockStatus>) -> Arc<ThrLock> {
        Arc::new(ThrLock {
            status: Some(status),
            ..ThrLock::default()
        })
    }

    fn check_status(&self) -> bool {
        self.status.as_ref().is_none_or(|status| status.check_status())
    }

    fn queues(&self) -> MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Queues {
    fn grant_read(&mut self, holder: Holder) {
        self.read_no_write_count += u32::from(holder.lock_type == ThrLockType::ReadNoInsert);
        self.read.push(holder);
    }

    /// The first half of `thr_lock`: takes the lock if it is free. `Some(false)`: it cannot be had at all.
    fn try_lock(&mut self, holder: Holder) -> Option<bool> {
        use ThrLockType::*;
        let (lock_type, owner) = (holder.lock_type, holder.owner);
        if lock_type <= ReadNoInsert {
            if let Some(write) = self.write.first() {
                if write.owner == owner
                    || write.lock_type < WriteConcurrentInsert
                    || (write.lock_type == WriteConcurrentInsert && lock_type <= ReadHighPriority)
                {
                    self.grant_read(holder);
                    return Some(true);
                }
                if write.lock_type == WriteOnly {
                    return Some(false);
                }
            } else if self.write_wait.front().is_none_or(|w| w.lock_type <= WriteLowPriority)
                || lock_type == ReadHighPriority
                || owned_by(&self.read, owner)
            {
                self.grant_read(holder);
                return Some(true);
            }
            return None;
        }
        if let Some(write) = self.write.first() {
            if write.lock_type == WriteOnly && write.owner != owner {
                return Some(false);
            }
            let beside =
                lock_type == WriteAllowWrite && self.write_wait.is_empty() && write.lock_type == WriteAllowWrite;
            if beside || owned_by(&self.write, owner) {
                self.write.push(holder);
                return Some(true);
            }
        } else if self.write_wait.is_empty() && self.may_write_beside_readers(lock_type) {
            self.write.push(holder);
            return Some(true);
        }
        None
    }

    fn may_write_beside_readers(&self, lock_type: ThrLockType) -> bool {
        self.read.is_empty()
            || (lock_type <= ThrLockType::WriteConcurrentInsert
                && (lock_type < ThrLockType::WriteAllowWrite || self.read_no_write_count == 0))
    }

    /// `free_all_read_locks`: lets all in who wait to read, but for those that no insert may disturb, if one goes on.
    fn free_all_read_locks(&mut self, using_concurrent_insert: bool) {
        for holder in std::mem::take(&mut self.read_wait) {
            if using_concurrent_insert && holder.lock_type == ThrLockType::ReadNoInsert {
                self.read_wait.push_back(holder);
            } else {
                self.grant_read(holder);
            }
        }
        if self.read_wait.is_empty() {
            self.write_lock_count = 0;
        }
    }

    /// `wake_up_waiters`: a lock has been given back.
    fn wake_up_waiters(&mut self, lock: &ThrLock) {
        use ThrLockType::*;
        if !self.write.is_empty() {
            return;
        }
        let mut next = self.write_wait.front().map(|h| h.lock_type);
        if self.read.is_empty() {
            let readers_first = |q: &Queues| q.read_wait.front().is_some_and(|r| r.lock_type >= ReadHighPriority);
            if let Some(first) = next
                && (first != WriteLowPriority || !readers_first(self))
            {
                let max = session::GLOBAL.max_write_lock_count.get();
                self.write_lock_count += 1;
                if self.write_lock_count - 1 > max {
                    self.write_lock_count = 0;
                    if !self.read_wait.is_empty() {
                        return self.free_all_read_locks(false);
                    }
                }
                while let Some(mut holder) = self.write_wait.pop_front() {
                    if holder.lock_type == WriteConcurrentInsert && lock.check_status() {
                        holder.lock_type = Write;
                    }
                    self.write.push(holder);
                    next = Some(holder.lock_type);
                    let another = self.write_wait.front().is_some_and(|w| w.lock_type == WriteAllowWrite);
                    if holder.lock_type != WriteAllowWrite || !another {
                        break;
                    }
                }
                if next >= Some(WriteLowPriority) {
                    return;
                }
            }
            if !self.read_wait.is_empty() {
                self.free_all_read_locks(matches!(next, Some(WriteConcurrentInsert | WriteAllowWrite)));
            }
        } else if let Some(lock_type) = next {
            if lock_type > WriteConcurrentInsert || !self.may_write_beside_readers(lock_type) {
                return;
            }
            if lock_type == WriteConcurrentInsert && lock.check_status() {
                self.write_wait[0].lock_type = Write;
                if !self.read_wait.is_empty() {
                    self.free_all_read_locks(false);
                }
                return;
            }
            while let Some(holder) = self.write_wait.pop_front() {
                self.write.push(holder);
                let another = self.write_wait.front().is_some_and(|w| w.lock_type == WriteAllowWrite);
                if lock_type != WriteAllowWrite || !another {
                    break;
                }
            }
            if !self.read_wait.is_empty() {
                self.free_all_read_locks(matches!(lock_type, WriteConcurrentInsert | WriteAllowWrite));
            }
        } else if !self.read_wait.is_empty() {
            self.free_all_read_locks(false);
        }
    }
}

impl ThrLockData {
    /// `thr_lock_data_init`
    pub fn new(lock: Arc<ThrLock>) -> ThrLockData {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        ThrLockData {
            lock,
            id: NEXT.fetch_add(1, Relaxed),
            lock_type: ThrLockType::Unlock,
            status: None,
            concurrent_insert: false,
            psi: None,
            status_changed: false,
        }
    }

    /// `get_status`: under the mutex of the lock.
    fn get_status(&mut self, concurrent_insert: bool) {
        if let Some(hooks) = &self.lock.status {
            self.status = Some(hooks.get_status());
            self.concurrent_insert = concurrent_insert;
            self.status_changed = true;
        }
    }

    /// `thr_lock`: takes the lock of type `self.lock_type`, or waits for it. Without success it is `Unlock` then.
    pub fn lock(&mut self, thd: &mut Thd, lock_wait_timeout: u64) -> ThrLockResult {
        use ThrLockType::*;
        // `lock_flags_to_lock_type`: its place in `psi::TABLE_LOCKS`
        let kind = match self.lock_type {
            ReadWithSharedLocks => 1,
            ReadHighPriority => 2,
            ReadNoInsert => 3,
            WriteAllowWrite => 5,
            WriteConcurrentInsert => 6,
            WriteLowPriority => 7,
            Write => 8,
            _ => 0,
        };
        match self.psi.clone() {
            Some(handle) => handle.lock_wait(kind, || self.lock_unmeasured(thd, lock_wait_timeout)),
            None => self.lock_unmeasured(thd, lock_wait_timeout),
        }
    }

    fn lock_unmeasured(&mut self, thd: &mut Thd, lock_wait_timeout: u64) -> ThrLockResult {
        let lock = self.lock.clone();
        let mut queues = lock.queues();
        if self.lock_type == ThrLockType::WriteConcurrentInsert
            && (lock.status.is_none()
                || (queues.write.is_empty() && queues.write_wait.is_empty() && lock.check_status()))
        {
            // `thr_upgraded_concurrent_insert_lock`
            self.lock_type = if thd.variables.low_priority_updates {
                ThrLockType::WriteLowPriority
            } else {
                ThrLockType::Write
            };
        }
        let holder = Holder {
            id: self.id,
            owner: thd.shared.thread_id,
            lock_type: self.lock_type,
        };
        let is_alone = queues.write.is_empty();
        let result = match queues.try_lock(holder) {
            Some(true) => {
                self.get_status(is_alone && self.lock_type == ThrLockType::WriteConcurrentInsert);
                LOCKS_IMMEDIATE.fetch_add(1, Relaxed);
                return ThrLockResult::Success;
            }
            Some(false) => ThrLockResult::Aborted,
            None => {
                let reads = self.lock_type <= ThrLockType::ReadNoInsert;
                if reads {
                    queues.read_wait.push_back(holder);
                } else {
                    queues.write_wait.push_back(holder);
                }
                self.wait_for_lock(thd, &lock, queues, reads, lock_wait_timeout)
            }
        };
        if result != ThrLockResult::Success {
            self.lock_type = ThrLockType::Unlock;
        }
        result
    }

    /// `wait_for_lock`
    fn wait_for_lock(
        &mut self,
        thd: &mut Thd,
        lock: &Arc<ThrLock>,
        mut queues: MutexGuard<Queues>,
        reads: bool,
        lock_wait_timeout: u64,
    ) -> ThrLockResult {
        LOCKS_WAITED.fetch_add(1, Relaxed);
        let old_stage = thd.enter_stage(stages::stage_waiting_for_table_level_lock);
        let woken = lock.clone();
        thd.shared.enter_cond(move || {
            drop(woken.queues());
            woken.changed.notify_all();
        });
        let deadline = Instant::now() + Duration::from_secs(lock_wait_timeout);
        let result = loop {
            let wait = if reads { &queues.read_wait } else { &queues.write_wait };
            if !wait.iter().any(|h| h.id == self.id) {
                let held = if reads { &queues.read } else { &queues.write };
                // `thr_abort_locks_for_thread` has taken it from the queue and given it nothing.
                break match held.iter().find(|h| h.id == self.id) {
                    Some(holder) => {
                        self.lock_type = holder.lock_type;
                        self.get_status(false);
                        ThrLockResult::Success
                    }
                    None => ThrLockResult::Aborted,
                };
            }
            if thd.shared.killed() != KilledState::NotKilled {
                break ThrLockResult::Aborted;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break ThrLockResult::WaitTimeout;
            }
            queues = (lock.changed.wait_timeout(queues, left))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        let wait = if reads {
            &mut queues.read_wait
        } else {
            &mut queues.write_wait
        };
        if result != ThrLockResult::Success && take(wait, self.id) {
            queues.wake_up_waiters(lock);
            lock.changed.notify_all();
        }
        drop(queues);
        thd.shared.exit_cond();
        thd.enter_stage(old_stage);
        result
    }

    /// `thr_unlock`; does nothing if the lock is not held.
    pub fn unlock(&mut self) {
        if self.lock_type == ThrLockType::Unlock {
            return;
        }
        let mut queues = self.lock.queues();
        let q = &mut *queues;
        let held = if self.lock_type <= ThrLockType::ReadNoInsert {
            &mut q.read
        } else {
            &mut q.write
        };
        held.retain(|h| h.id != self.id);
        q.read_no_write_count -= u32::from(self.lock_type == ThrLockType::ReadNoInsert);
        if let (Some(hooks), Some(status)) = (&self.lock.status, self.status.take()) {
            if self.lock_type >= ThrLockType::WriteConcurrentInsert {
                hooks.update_status(&status);
            }
            self.concurrent_insert = false;
            self.status_changed = true;
        }
        q.wake_up_waiters(&self.lock);
        self.lock.changed.notify_all();
        self.lock_type = ThrLockType::Unlock;
        if let Some(handle) = self.psi.take() {
            handle.internal_lock.store(psi::NO_LOCK, Relaxed);
        }
    }
}

/// `thr_multi_lock`: takes all locks of a statement, in an order that is the same for everybody, or none.
pub fn thr_multi_lock(thd: &mut Thd, data: &mut [&mut ThrLockData], lock_wait_timeout: u64) -> ThrLockResult {
    // For one table the strongest first.
    data.sort_by_key(|d| (Arc::as_ptr(&d.lock) as usize, std::cmp::Reverse(d.lock_type)));
    for i in 0..data.len() {
        let result = data[i].lock(thd, lock_wait_timeout);
        if result != ThrLockResult::Success {
            data[..i].iter_mut().for_each(|d| d.unlock());
            return result;
        }
    }
    thr_lock_merge_status(data);
    ThrLockResult::Success
}

/// `thr_lock_merge_status`: a table that a statement has locked more than once has one status for all of them, that of the writer.
fn thr_lock_merge_status(data: &mut [&mut ThrLockData]) {
    let mut start = 0;
    while start < data.len() {
        let lock = Arc::as_ptr(&data[start].lock);
        let count = data[start..]
            .iter()
            .take_while(|d| Arc::as_ptr(&d.lock) == lock)
            .count();
        let same = &mut data[start..start + count];
        start += count;
        if count == 1 || same[0].status.is_none() {
            continue;
        }
        // The strongest lock comes first. Readers take over its status; of several writers the last one's counts.
        let writers = same.iter().filter(|d| d.lock_type > ThrLockType::ReadNoInsert).count();
        let status = same[writers.max(1) - 1].status.clone();
        for data in same {
            data.status = status.clone();
            data.status_changed = true;
        }
    }
}

/// `thr_abort_locks_for_thread`: whoever waits in this session gets no lock.
pub fn thr_abort_locks_for_thread(lock: &ThrLock, thread_id: u32) {
    let mut queues = lock.queues();
    queues.read_wait.retain(|h| h.owner != thread_id);
    queues.write_wait.retain(|h| h.owner != thread_id);
    queues.wake_up_waiters(lock);
    lock.changed.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Who holds the lock while others come; the order is that of thr_lock.cc.
    #[test]
    fn writers_go_before_readers() {
        let lock = ThrLock::new();
        let hold = |owner, lock_type| {
            let mut data = ThrLockData::new(lock.clone());
            data.lock_type = lock_type;
            assert_eq!(data.lock(&mut Thd::new(owner), 0), ThrLockResult::Success);
            data
        };
        let mut reader = hold(1, ThrLockType::Read);
        let (sender, order) = mpsc::channel();
        let start = |owner, lock_type| {
            let (mut data, sender) = (ThrLockData::new(lock.clone()), sender.clone());
            let handle = std::thread::spawn(move || {
                data.lock_type = lock_type;
                assert_eq!(data.lock(&mut Thd::new(owner), 60), ThrLockResult::Success);
                sender.send(owner).unwrap();
                data.unlock();
            });
            let waiting = |q: &Queues| q.read_wait.iter().chain(&q.write_wait).any(|h| h.owner == owner);
            while !waiting(&lock.queues()) {
                std::thread::yield_now();
            }
            handle
        };
        let mut waiting = vec![start(2, ThrLockType::Write)];
        // One more reader has to wait behind the writer, but not if it is in a hurry or reads already.
        waiting.push(start(3, ThrLockType::Read));
        hold(4, ThrLockType::ReadHighPriority).unlock();
        hold(1, ThrLockType::Read).unlock();
        waiting.push(start(5, ThrLockType::WriteLowPriority));
        let mut late = ThrLockData::new(lock.clone());
        late.lock_type = ThrLockType::Write;
        assert_eq!(late.lock(&mut Thd::new(6), 0), ThrLockResult::WaitTimeout);
        let killed = &mut Thd::new(7);
        killed.shared.set_killed(KilledState::KillQuery);
        late.lock_type = ThrLockType::Write;
        assert_eq!(late.lock(killed, 60), ThrLockResult::Aborted);
        reader.unlock();
        waiting.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(order.try_iter().collect::<Vec<_>>(), [2, 5, 3]);
    }
}
