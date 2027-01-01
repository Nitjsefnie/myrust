// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_instr.cc, storage/perfschema/pfs.cc (the threads).

//! The threads: each has a number of its own, and says whether it is measured.

use crate::{ThreadClass, classes, lookup_setup_actor};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// `PFS_thread`
#[derive(Debug)]
pub struct PfsThread {
    /// `THREAD_ID`
    pub thread_internal_id: u64,
    /// `PROCESSLIST_ID`, of a session
    pub processlist_id: Option<u64>,
    pub parent_thread_internal_id: Option<u64>,
    /// `THREAD_OS_ID`
    thread_os_id: AtomicU64,
    /// `None`: it found no place among the kinds of threads.
    pub class: Option<&'static ThreadClass>,
    enabled: AtomicBool,
    history: AtomicBool,
}

static THREADS: Mutex<BTreeMap<u64, Arc<PfsThread>>> = Mutex::new(BTreeMap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// `THR_PFS`
    static CURRENT: RefCell<Option<Arc<PfsThread>>> = const { RefCell::new(None) };
}

/// `pfs_new_thread`: a thread that there is going to be, or a session. It stands in the list until [`PfsThread::delete`].
pub fn new_thread(class: &str, processlist_id: Option<u64>) -> Arc<PfsThread> {
    let class = classes().find_thread(class);
    let thread = Arc::new(PfsThread {
        thread_internal_id: NEXT_ID.fetch_add(1, Relaxed),
        processlist_id,
        parent_thread_internal_id: current_thread().map(|t| t.thread_internal_id),
        thread_os_id: AtomicU64::new(0),
        class,
        enabled: class.is_none_or(ThreadClass::is_enabled).into(),
        history: class.is_none_or(ThreadClass::has_history).into(),
    });
    THREADS.lock().insert(thread.thread_internal_id, thread.clone());
    thread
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

/// All threads, by their number
pub fn threads() -> Vec<Arc<PfsThread>> {
    THREADS.lock().values().cloned().collect()
}

/// The thread of a session
pub fn find_session(processlist_id: u64) -> Option<Arc<PfsThread>> {
    let threads = THREADS.lock();
    threads
        .values()
        .find(|t| t.processlist_id == Some(processlist_id))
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

fn run<R>(thread: Arc<PfsThread>, body: impl FnOnce() -> R) -> R {
    struct End(Arc<PfsThread>);
    impl Drop for End {
        fn drop(&mut self) {
            set_thread(None);
            self.0.delete();
        }
    }
    let end = End(thread);
    set_thread(Some(end.0.clone()));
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

    /// `pfs_set_thread_account`: who the session is for; `setup_actors` says whether it is measured.
    pub fn set_account(&self, user: &[u8], host: &[u8]) {
        let (enabled, history) = match user.is_empty() || host.is_empty() {
            true => (true, true),
            false => lookup_setup_actor(user, host),
        };
        self.set_enabled(enabled);
        self.set_history(history);
    }

    /// `pfs_delete_thread`
    pub fn delete(&self) {
        THREADS.lock().remove(&self.thread_internal_id);
    }
}
