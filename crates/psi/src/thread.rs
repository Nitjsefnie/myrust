// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_instr.cc, storage/perfschema/pfs.cc (the threads).

//! The threads: each has a number of its own, and says whether it is measured.

use crate::account::{Connection, GLOBAL_STATS};
use crate::events::ThreadEvents;
use crate::stat::{Aggregate, Stats};
use crate::{ThreadClass, classes, lookup_setup_actor};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// `PFS_thread`
#[derive(Debug)]
pub struct PfsThread {
    /// `THREAD_ID`
    pub thread_internal_id: u64,
    /// `PROCESSLIST_ID` of the session that it serves; 0 is none.
    processlist_id: AtomicU64,
    pub parent_thread_internal_id: Option<u64>,
    /// `THREAD_OS_ID`
    thread_os_id: AtomicU64,
    /// `None`: it found no place among the kinds of threads.
    pub class: Option<&'static ThreadClass>,
    enabled: AtomicBool,
    history: AtomicBool,
    /// It is in a stage that is measured.
    pub(crate) in_stage: AtomicBool,
    pub events: Mutex<ThreadEvents>,
    /// Whose sums get those of the thread when it ends
    account: Mutex<Option<Connection>>,
    /// `session_connect_attrs`, as the client sent them, and the number of their collation
    pub connect_attrs: Mutex<(Vec<u8>, u32)>,
}

static THREADS: Mutex<BTreeMap<u64, Arc<PfsThread>>> = Mutex::new(BTreeMap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// `THR_PFS`
    static CURRENT: RefCell<Option<Arc<PfsThread>>> = const { RefCell::new(None) };
}

/// `performance_schema_max_thread_instances`
pub static MAX_THREADS: AtomicUsize = AtomicUsize::new(usize::MAX);
/// `global_thread_container.m_lost`
pub static THREAD_LOST: AtomicU64 = AtomicU64::new(0);

/// `pfs_new_thread`: a thread that there is going to be, or a session. It stands in the list until [`PfsThread::delete`]. `None`: there is no
/// room for it, and nobody sees what it does.
pub fn new_thread(class: &str, processlist_id: Option<u64>) -> Option<Arc<PfsThread>> {
    if THREADS.lock().len() >= MAX_THREADS.load(Relaxed) {
        THREAD_LOST.fetch_add(1, Relaxed);
        return None;
    }
    let class = classes().find_thread(class);
    let thread = Arc::new(PfsThread {
        thread_internal_id: NEXT_ID.fetch_add(1, Relaxed),
        processlist_id: AtomicU64::new(processlist_id.unwrap_or(0)),
        parent_thread_internal_id: current_thread().map(|t| t.thread_internal_id),
        thread_os_id: AtomicU64::new(0),
        class,
        enabled: class.is_none_or(ThreadClass::is_enabled).into(),
        history: class.is_none_or(ThreadClass::has_history).into(),
        in_stage: AtomicBool::new(false),
        events: Mutex::default(),
        account: Mutex::new(None),
        connect_attrs: Mutex::default(),
    });
    THREADS.lock().insert(thread.thread_internal_id, thread.clone());
    Some(thread)
}

/// `pfs_set_thread`: what this thread does from now on is done by `thread`.
pub fn set_thread(thread: Option<Arc<PfsThread>>) {
    if let Some(thread) = &thread {
        thread.thread_os_id.store(os_id(), Relaxed);
    }
    CURRENT.set(thread);
}

pub fn current_thread() -> Option<Arc<PfsThread>> {
    CURRENT.with_borrow(Clone::clone)
}

/// Shows the thread that runs to `look`, without counting a reference.
#[inline]
pub(crate) fn with_current_thread(look: impl FnOnce(&PfsThread)) {
    CURRENT.with_borrow(|thread| {
        if let Some(thread) = thread {
            look(thread);
        }
    });
}

/// All threads, by their number
pub fn threads() -> Vec<Arc<PfsThread>> {
    THREADS.lock().values().cloned().collect()
}

/// The thread of a session
pub fn find_session(processlist_id: u64) -> Option<Arc<PfsThread>> {
    let threads = THREADS.lock();
    threads
        .values()
        .find(|t| t.processlist_id() == Some(processlist_id))
        .cloned()
}

/// Runs `body` as a thread of this class, which there is until it ends: what `spawn_thread` gives a new thread to do.
pub fn run_thread<R>(class: &str, body: impl FnOnce() -> R) -> R {
    run(new_thread(class, None), body)
}

/// `run_thread` for a session that is no client's
pub fn run_session<R>(class: &str, processlist_id: u32, body: impl FnOnce() -> R) -> R {
    run(new_thread(class, Some(processlist_id.into())), body)
}

fn run<R>(thread: Option<Arc<PfsThread>>, body: impl FnOnce() -> R) -> R {
    struct End(Option<Arc<PfsThread>>);
    impl Drop for End {
        fn drop(&mut self) {
            set_thread(None);
            self.0.iter().for_each(|thread| thread.delete());
        }
    }
    let end = End(thread);
    set_thread(end.0.clone());
    body()
}

/// The number that the operating system gives the thread: `/proc/thread-self` is a link to it.
fn os_id() -> u64 {
    let link = std::fs::read_link("/proc/thread-self").unwrap_or_default();
    let id = link.file_name().and_then(|name| name.to_str()?.parse().ok());
    id.unwrap_or(0)
}

impl PfsThread {
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Relaxed)
    }
    pub fn has_history(&self) -> bool {
        self.history.load(Relaxed)
    }
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Relaxed);
    }
    pub fn set_history(&self, on: bool) {
        self.history.store(on, Relaxed);
    }
    pub fn thread_os_id(&self) -> u64 {
        self.thread_os_id.load(Relaxed)
    }

    pub fn processlist_id(&self) -> Option<u64> {
        Some(self.processlist_id.load(Relaxed)).filter(|&id| id != 0)
    }
    /// `pfs_set_thread_id`: the thread serves one session after the other.
    pub fn set_processlist_id(&self, id: Option<u64>) {
        self.processlist_id.store(id.unwrap_or(0), Relaxed);
    }

    /// `pfs_set_thread_connect_attrs`: no more of them than `performance_schema_session_connect_attrs_size`
    pub fn set_connect_attrs(&self, attributes: &[u8], cs: u32, max: i64) {
        let max = usize::try_from(max).unwrap_or(512);
        *self.connect_attrs.lock() = (attributes[..attributes.len().min(max)].to_vec(), cs);
    }

    /// `pfs_set_thread_account`: who the session is for; `setup_actors` says whether it is measured. A thread without a user is the server's own.
    pub fn set_account(&self, user: Option<&[u8]>, host: Option<&[u8]>) {
        self.leave_account();
        let (enabled, history) = match (user, host) {
            (Some(user), Some(host)) if !user.is_empty() && !host.is_empty() => lookup_setup_actor(user, host),
            _ => (true, true),
        };
        *self.account.lock() = Some(Connection::new(user, host));
        self.set_enabled(enabled);
        self.set_history(history);
    }

    pub fn with_account<R>(&self, look: impl FnOnce(Option<&Connection>) -> R) -> R {
        look(self.account.lock().as_ref())
    }

    /// `aggregate_thread`: its sums become those of its account.
    pub fn flush_stats(&self, take: impl FnOnce(&mut Stats) -> Stats) {
        let stats = take(&mut self.events.lock().stats);
        match &*self.account.lock() {
            Some(account) => account.aggregate(&stats),
            None => GLOBAL_STATS.lock().aggregate(&stats),
        }
    }

    fn leave_account(&self) {
        self.flush_stats(std::mem::take);
        if let Some(account) = self.account.lock().take() {
            account.disconnect();
        }
    }

    /// `pfs_delete_thread`
    pub fn delete(&self) {
        self.leave_account();
        THREADS.lock().remove(&self.thread_internal_id);
    }
}
