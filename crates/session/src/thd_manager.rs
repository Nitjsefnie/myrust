// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld_thd_manager.cc, sql/mysqld_thd_manager.h.

//! `Global_THD_manager`: all sessions, and their numbers.

use crate::status_vars::SessionStatus;
use crate::thd::ThdShared;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// The server ends: nobody is let in any more.
pub static CONNECTION_EVENTS_LOOP_ABORTED: AtomicBool = AtomicBool::new(false);

const NUM_PARTITIONS: usize = 8;

#[derive(Default)]
struct Partition {
    list: Mutex<Vec<Arc<ThdShared>>>,
    removed: Condvar,
}

pub struct GlobalThdManager {
    partitions: [Partition; NUM_PARTITIONS],
    thread_ids: Mutex<BTreeSet<u32>>,
    thread_id_counter: AtomicU32,
    count: AtomicUsize,
    num_thread_running: AtomicI32,
    thread_created: AtomicU64,
    /// `global_status_var`: what the sessions that ended have counted.
    finished: Mutex<SessionStatus>,
}

pub static THD_MANAGER: GlobalThdManager = GlobalThdManager {
    partitions: [const {
        Partition {
            list: Mutex::new(Vec::new()),
            removed: Condvar::new(),
        }
    }; NUM_PARTITIONS],
    thread_ids: Mutex::new(BTreeSet::new()),
    thread_id_counter: AtomicU32::new(1),
    count: AtomicUsize::new(0),
    num_thread_running: AtomicI32::new(0),
    thread_created: AtomicU64::new(0),
    finished: Mutex::new(SessionStatus::new()),
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl GlobalThdManager {
    fn partition(&self, thread_id: u32) -> &Partition {
        &self.partitions[thread_id as usize % NUM_PARTITIONS]
    }

    pub fn add_thd(&self, thd: Arc<ThdShared>) {
        lock(&self.partition(thd.thread_id).list).push(thd);
        self.count.fetch_add(1, Relaxed);
    }

    /// The session ends: its counters go to those of the ended ones, so that no sum misses or doubles them.
    pub fn remove_thd(&self, thd: &Arc<ThdShared>) {
        let partition = self.partition(thd.thread_id);
        let finished = lock(&self.finished);
        thd.status.add_to(&finished);
        let mut list = lock(&partition.list);
        let before = list.len();
        list.retain(|t| !Arc::ptr_eq(t, thd));
        self.count.fetch_sub(before - list.len(), Relaxed);
        partition.removed.notify_all();
    }

    pub fn get_new_thread_id(&self) -> u32 {
        let mut ids = lock(&self.thread_ids);
        loop {
            let id = self.thread_id_counter.fetch_add(1, Relaxed);
            // 0 is no session's.
            if id != 0 && ids.insert(id) {
                return id;
            }
        }
    }

    pub fn release_thread_id(&self, thread_id: u32) {
        lock(&self.thread_ids).remove(&thread_id);
    }

    pub fn get_thd_count(&self) -> usize {
        self.count.load(Relaxed)
    }

    /// `get_thread_id`: one more than the last number given, as the status variable `Connections`.
    pub fn next_thread_id(&self) -> u32 {
        self.thread_id_counter.load(Relaxed)
    }

    pub fn inc_thread_running(&self) {
        self.num_thread_running.fetch_add(1, Relaxed);
    }

    pub fn dec_thread_running(&self) {
        self.num_thread_running.fetch_sub(1, Relaxed);
    }

    pub fn get_num_thread_running(&self) -> i32 {
        self.num_thread_running.load(Relaxed)
    }

    pub fn inc_thread_created(&self) {
        self.thread_created.fetch_add(1, Relaxed);
    }

    pub fn get_num_thread_created(&self) -> u64 {
        self.thread_created.load(Relaxed)
    }

    pub fn wait_till_no_thd(&self) {
        for partition in &self.partitions {
            let mut list = lock(&partition.list);
            while !list.is_empty() {
                list = partition.removed.wait(list).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    /// `do_for_all_thd_copy`: a session that ends meanwhile is seen as it was last.
    pub fn all_thds(&self) -> Vec<Arc<ThdShared>> {
        let lists = self.partitions.iter();
        lists.flat_map(|p| lock(&p.list).clone()).collect()
    }

    /// `find_thd(Find_thd_with_id)`
    pub fn find_thd(&self, thread_id: u32) -> Option<Arc<ThdShared>> {
        let list = lock(&self.partition(thread_id).list);
        list.iter().find(|t| t.thread_id == thread_id).cloned()
    }

    /// `calc_sum_of_all_status`: the counters of all sessions, running and ended.
    pub fn sum_of_all_status(&self) -> SessionStatus {
        let sum = SessionStatus::new();
        let finished = lock(&self.finished);
        finished.add_to(&sum);
        for partition in &self.partitions {
            for thd in lock(&partition.list).iter() {
                thd.status.add_to(&sum);
            }
        }
        sum
    }

    /// COM_RESET_CONNECTION, COM_CHANGE_USER, FLUSH STATUS: a session counts from 0 again.
    pub fn add_to_finished(&self, status: &SessionStatus) {
        let finished = lock(&self.finished);
        status.add_to(&finished);
        status.clear();
    }
}
