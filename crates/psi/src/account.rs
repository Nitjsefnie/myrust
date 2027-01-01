// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_account.cc, pfs_user.cc, pfs_host.cc.

//! The accounts, users and hosts that sessions came from, with what those did that have ended.

use crate::stat::{Aggregate, Stats};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};

/// What belongs to nobody any more: `global_instr_class_…_array`
pub static GLOBAL_STATS: LazyLock<Mutex<Stats>> = LazyLock::new(Mutex::default);

/// `None` is a thread of the server.
type Name = Option<Box<[u8]>>;

/// `PFS_account`, `PFS_user` or `PFS_host`
#[derive(Debug)]
pub struct Counted {
    pub user: Name,
    pub host: Name,
    pub current_connections: AtomicU64,
    pub total_connections: AtomicU64,
    pub stats: Mutex<Stats>,
}

/// One of the three tables
pub struct Table {
    rows: Mutex<BTreeMap<(Name, Name), Arc<Counted>>>,
    /// The option that says how many there may be
    pub size: AtomicUsize,
    pub lost: AtomicU64,
}

impl Table {
    const fn new() -> Table {
        Table {
            rows: Mutex::new(BTreeMap::new()),
            size: AtomicUsize::new(usize::MAX),
            lost: AtomicU64::new(0),
        }
    }

    fn connect(&self, user: Option<&[u8]>, host: Option<&[u8]>) -> Option<Arc<Counted>> {
        let key = (user.map(Into::into), host.map(Into::into));
        let mut rows = self.rows.lock();
        let row = match rows.get(&key) {
            Some(row) => row.clone(),
            None => {
                if rows.len() >= self.size.load(Relaxed) {
                    self.lost.fetch_add(1, Relaxed);
                    return None;
                }
                let row = Arc::new(Counted {
                    user: key.0.clone(),
                    host: key.1.clone(),
                    current_connections: AtomicU64::new(0),
                    total_connections: AtomicU64::new(0),
                    stats: Mutex::default(),
                });
                rows.insert(key, row.clone());
                row
            }
        };
        row.current_connections.fetch_add(1, Relaxed);
        row.total_connections.fetch_add(1, Relaxed);
        Some(row)
    }

    pub fn rows(&self) -> Vec<Arc<Counted>> {
        self.rows.lock().values().cloned().collect()
    }

    /// TRUNCATE: who is not connected goes, and the others begin to count anew.
    fn purge(&self) {
        self.rows.lock().retain(|_, row| {
            let current = row.current_connections.load(Relaxed);
            row.total_connections.store(current, Relaxed);
            current > 0
        });
    }
}

pub static ACCOUNTS: Table = Table::new();
pub static USERS: Table = Table::new();
pub static HOSTS: Table = Table::new();

/// Where a session is counted. An account that found no place leaves the sums to its user and its host.
#[derive(Debug)]
pub struct Connection {
    pub user_name: Name,
    pub host_name: Name,
    pub account: Option<Arc<Counted>>,
    pub user: Option<Arc<Counted>>,
    pub host: Option<Arc<Counted>>,
}

impl Connection {
    /// `set_thread_account`
    pub(crate) fn new(user: Option<&[u8]>, host: Option<&[u8]>) -> Connection {
        let account = ACCOUNTS.connect(user, host);
        Connection {
            user_name: user.map(Into::into),
            host_name: host.map(Into::into),
            account,
            user: USERS.connect(user, None),
            host: HOSTS.connect(None, host),
        }
    }

    pub(crate) fn aggregate(&self, stats: &Stats) {
        match &self.account {
            Some(account) => account.stats.lock().aggregate(stats),
            None => aggregate_to_user_and_host(self.user.as_deref(), self.host.as_deref(), stats),
        }
    }

    pub(crate) fn disconnect(&self) {
        for row in [&self.account, &self.user, &self.host].into_iter().flatten() {
            row.current_connections.fetch_sub(1, Relaxed);
        }
    }
}

/// Both get it: nobody adds the two up. Without a host it goes to the sums of the server.
fn aggregate_to_user_and_host(user: Option<&Counted>, host: Option<&Counted>, stats: &Stats) {
    if let Some(user) = user {
        user.stats.lock().aggregate(stats);
    }
    match host {
        Some(host) => host.stats.lock().aggregate(stats),
        None => GLOBAL_STATS.lock().aggregate(stats),
    }
}

/// `PFS_account::aggregate`: what `take` takes of the sums of every account goes to its user and its host.
pub fn flush_accounts(take: impl Fn(&mut Stats) -> Stats) {
    for account in ACCOUNTS.rows() {
        let stats = take(&mut account.stats.lock());
        let (users, hosts) = (USERS.rows(), HOSTS.rows());
        let user = users.iter().find(|user| user.user == account.user);
        let host = hosts.iter().find(|host| host.host == account.host);
        aggregate_to_user_and_host(user.map(|u| &**u), host.map(|h| &**h), &stats);
    }
}

/// What `take` takes of the users is gone: the hosts have the same.
pub fn flush_users(take: impl Fn(&mut Stats) -> Stats) {
    USERS.rows().iter().for_each(|user| drop(take(&mut user.stats.lock())));
}

pub fn flush_hosts(take: impl Fn(&mut Stats) -> Stats) {
    for host in HOSTS.rows() {
        let stats = take(&mut host.stats.lock());
        GLOBAL_STATS.lock().aggregate(&stats);
    }
}

/// `purge_all_account`, `purge_all_user`, `purge_all_host`
pub fn purge_accounts() {
    flush_accounts(std::mem::take);
    ACCOUNTS.purge();
}
pub fn purge_users() {
    flush_users(std::mem::take);
    USERS.purge();
}
pub fn purge_hosts() {
    flush_hosts(std::mem::take);
    HOSTS.purge();
}
