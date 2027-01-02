// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.cc (User_level_lock and the functions on it).

//! The locks on names that sessions take with `GET_LOCK`. They are metadata locks in MySQL, exclusive and explicit.
//! shortcut: they have a table of their own, so a deadlock between them and the locks on tables is not seen; move them into the metadata
//! locks of crate `sql` once those stand.

use session::{KilledState, Reported, Slot, Thd};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Who has a name, and what each waiting session waits for.
#[derive(Default)]
struct Table {
    owners: HashMap<Vec<u8>, u32>,
    waiting: HashMap<u32, Vec<u8>>,
}

struct Shared {
    table: Mutex<Table>,
    changed: Condvar,
}

fn shared() -> &'static Shared {
    static SHARED: std::sync::LazyLock<Shared> = std::sync::LazyLock::new(|| Shared {
        table: Mutex::default(),
        changed: Condvar::new(),
    });
    &SHARED
}

fn lock() -> MutexGuard<'static, Table> {
    shared().table.lock().unwrap_or_else(|e| e.into_inner())
}

/// `THD::ull_hash`: the names this session has, and how often it took each. They are free when the session ends.
#[derive(Default)]
pub struct UserLocks(HashMap<Vec<u8>, u32>);

impl Slot for UserLocks {}

impl UserLocks {
    /// `RELEASE_ALL_LOCKS()`: how many were released.
    pub fn release_all(&mut self) -> i64 {
        if self.0.is_empty() {
            return 0;
        }
        let mut table = lock();
        for name in self.0.keys() {
            table.owners.remove(name);
        }
        shared().changed.notify_all();
        self.0.drain().map(|(_, refs)| refs as i64).sum()
    }
}

impl Drop for UserLocks {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// The session that has the name.
pub fn user_lock_owner(name: &[u8]) -> Option<u32> {
    lock().owners.get(name).copied()
}

/// `GET_LOCK`: 1, or 0 when it took longer than `timeout` seconds.
pub fn get_user_lock(thd: &mut Thd, name: Vec<u8>, timeout: u32) -> Result<i64, Reported> {
    if let Some(refs) = thd.slot::<UserLocks>().0.get_mut(&name) {
        *refs += 1;
        return Ok(1);
    }
    let me = thd.shared.thread_id;
    let mut table = lock();
    if table.owners.contains_key(&name) {
        // Whoever closes a circle is the one that gives up.
        let mut next = table.owners.get(&name);
        while let Some(owner) = next {
            if *owner == me {
                drop(table);
                return Err(thd.my_error(errors::ER_USER_LOCK_DEADLOCK, &[]));
            }
            next = table.waiting.get(owner).and_then(|name| table.owners.get(name));
        }
        let session = Arc::clone(&thd.shared);
        session.enter_cond(|| {
            let _guard = lock();
            shared().changed.notify_all();
        });
        let before = thd.enter_stage(session::stages::stage_user_lock);
        table.waiting.insert(me, name.clone());
        let end = Instant::now() + Duration::from_secs(timeout.into());
        let mut result = None;
        loop {
            if !table.owners.contains_key(&name) {
                result = Some(1);
                break;
            }
            if session.killed() != KilledState::NotKilled {
                break;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                result = Some(0);
                break;
            }
            let (held, timeout) = match shared().changed.wait_timeout(table, left.min(Duration::from_secs(1))) {
                Ok(woken) => woken,
                Err(e) => e.into_inner(),
            };
            table = held;
            // `needs_connection_check`
            if timeout.timed_out() && !thd.is_connected() {
                break;
            }
        }
        table.waiting.remove(&me);
        if result == Some(1) {
            table.owners.insert(name.clone(), me);
        }
        drop(table);
        session.exit_cond();
        thd.enter_stage(before);
        match result {
            None => return Err(thd.lock_wait_killed()),
            Some(0) => return Ok(0),
            Some(_) => {}
        }
    } else {
        table.owners.insert(name.clone(), me);
        drop(table);
    }
    thd.slot::<UserLocks>().0.insert(name, 1);
    Ok(1)
}

/// `RELEASE_LOCK`: 1; 0 when another session has it; `None` when nobody has.
pub fn release_user_lock(thd: &mut Thd, name: &[u8]) -> Option<i64> {
    let mine = &mut thd.slot::<UserLocks>().0;
    let Some(refs) = mine.get_mut(name) else {
        return user_lock_owner(name).map(|_| 0);
    };
    *refs -= 1;
    if *refs == 0 {
        mine.remove(name);
        lock().owners.remove(name);
        shared().changed.notify_all();
    }
    Some(1)
}
