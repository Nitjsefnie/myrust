// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (show_thread_id_count, show_starttime, show_flushstatustime and the like).

//! Status variables that are computed when they are asked for.

use crate::sql_prepare::prepared_stmt_count;
use session::status_vars::register_status;
use session::thd_manager::THD_MANAGER;
use session::{Thd, Value};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::SystemTime;

static SERVER_START_TIME: AtomicI64 = AtomicI64::new(0);
static FLUSH_STATUS_TIME: AtomicI64 = AtomicI64::new(0);

fn now() -> i64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs() as i64)
}

/// FLUSH STATUS sets `Uptime_since_flush_status` to 0.
pub fn status_is_flushed() {
    FLUSH_STATUS_TIME.store(now(), Relaxed);
}

/// `SET timestamp` changes it, as in MySQL, even to less than nothing.
fn since(thd: &mut Thd, start: &AtomicI64) -> Value {
    Value::Int(thd.query_start_in_secs() - start.load(Relaxed))
}

pub fn register() {
    SERVER_START_TIME.store(now(), Relaxed);
    status_is_flushed();
    register_status("Connections", |_| {
        Value::Uint(THD_MANAGER.next_thread_id().saturating_sub(1).into())
    });
    register_status("Prepared_stmt_count", |_| Value::Uint(prepared_stmt_count().into()));
    register_status("Threads_created", |_| {
        Value::Uint(THD_MANAGER.get_num_thread_created())
    });
    register_status("Threads_running", |_| {
        Value::Uint(THD_MANAGER.get_num_thread_running().max(0) as u64)
    });
    register_status("Uptime", |thd| since(thd, &SERVER_START_TIME));
    register_status("Uptime_since_flush_status", |thd| since(thd, &FLUSH_STATUS_TIME));
}
