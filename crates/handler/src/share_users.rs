// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.cc (TABLE_SHARE::increment_ref_count, decrement_ref_count, wait_for_old_version).

//! Who has a table open, and who waits until nobody has.

use crate::TableShare;
use parking_lot::Mutex;
use std::sync::Arc;

/// Called once nobody uses the share any more.
type FlushTicket = (u32, Box<dyn FnOnce() + Send>);

#[derive(Default)]
struct Users {
    threads: Vec<u32>,
    /// `m_flush_tickets`, by the thread that waits.
    tickets: Vec<FlushTicket>,
}

/// `m_ref_count`: the threads that have a table of the share open, each as often as it has one.
#[derive(Default)]
pub struct ShareUsers(Mutex<Users>);

/// Nobody uses the copy.
impl Clone for ShareUsers {
    fn clone(&self) -> ShareUsers {
        ShareUsers::default()
    }
}

impl std::fmt::Debug for ShareUsers {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.0.lock().threads.fmt(f)
    }
}

impl ShareUsers {
    pub fn threads(&self) -> Vec<u32> {
        self.0.lock().threads.clone()
    }

    pub fn count(&self) -> usize {
        self.0.lock().threads.len()
    }

    /// `false`, and no ticket, if nobody uses the share.
    pub fn add_ticket(&self, thread_id: u32, wake: impl FnOnce() + Send + 'static) -> bool {
        let mut users = self.0.lock();
        if users.threads.is_empty() {
            return false;
        }
        users.tickets.push((thread_id, Box::new(wake)));
        true
    }

    /// Afterwards nobody calls it any more.
    pub fn remove_ticket(&self, thread_id: u32) {
        self.0.lock().tickets.retain(|(of, _)| *of != thread_id);
    }
}

/// A thread uses a share as long as this is there.
pub struct ShareUse {
    share: Arc<TableShare>,
    thread_id: u32,
}

impl ShareUse {
    pub fn new(share: Arc<TableShare>, thread_id: u32) -> ShareUse {
        share.users.0.lock().threads.push(thread_id);
        ShareUse { share, thread_id }
    }

    pub fn share(&self) -> &Arc<TableShare> {
        &self.share
    }
}

impl Drop for ShareUse {
    fn drop(&mut self) {
        let mut users = self.share.users.0.lock();
        if let Some(i) = users.threads.iter().rposition(|t| *t == self.thread_id) {
            users.threads.swap_remove(i);
        }
        if users.threads.is_empty() {
            users.tickets.drain(..).for_each(|(_, wake)| wake());
        }
    }
}
