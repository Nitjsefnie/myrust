// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0srv.cc (srv_printf_innodb_monitor), storage/innobase/lock/lock0lock.cc
// (lock_print_info_…), storage/innobase/trx/trx0trx.cc (trx_print_low), storage/innobase/trx/trx0i_s.cc, sql/sql_class.cc
// (thd_security_context).

//! SHOW ENGINE INNODB STATUS and `information_schema.INNODB_TRX`: what goes on in the engine at this moment.
//!
//! shortcut: what nothing counts yet (semaphores, file I/O, rows per second) has its heading and no lines; single locks are not listed.

use innodb::buf0buf::buf_pool;
use innodb::lock0lock::{lock_trx_info, trx_lock_info};
use innodb::log0log::log_sys;
use innodb::trx0sys::trx_sys;
use innodb::trx0trx::*;
use innodb::univ::*;
use parking_lot::Mutex;
use perfschema::{Row, Value, text};
use session::ThdShared;
use std::fmt::Write;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Weak};

/// `trx_sys->mysql_trx_list`: the transactions of the sessions, the newest last
static MYSQL_TRX_LIST: Mutex<Vec<(Weak<trx_shared_t>, Weak<ThdShared>)>> = Mutex::new(Vec::new());

pub(crate) fn add_session(trx: &Arc<trx_shared_t>, thd: &Arc<ThdShared>) {
    let mut list = MYSQL_TRX_LIST.lock();
    if list.len().is_power_of_two() {
        list.retain(|(t, _)| t.strong_count() > 0);
    }
    list.push((Arc::downgrade(trx), Arc::downgrade(thd)));
}

/// The sessions' transactions, and those that were found at the start and belong to nobody, the newest first
fn all_trx() -> Vec<(Arc<trx_shared_t>, Option<Arc<ThdShared>>)> {
    let list = MYSQL_TRX_LIST.lock();
    let mut all: Vec<_> = list
        .iter()
        .filter_map(|(t, s)| Some((t.upgrade()?, s.upgrade())))
        .collect();
    drop(list);
    let known: Vec<_> = all.iter().map(|(t, _)| Arc::as_ptr(t)).collect();
    all.extend(
        trx_sys()
            .active()
            .into_iter()
            .filter(|t| !known.contains(&Arc::as_ptr(t)))
            .map(|t| (t, None)),
    );
    all.sort_by_key(|(t, _)| std::cmp::Reverse(t.id.load(Relaxed)));
    all
}

/// `trx_get_id_for_print`: a transaction that has changed nothing has a number that no other has.
pub(crate) fn trx_get_id_for_print(trx: &Arc<trx_shared_t>) -> trx_id_t {
    match trx.id.load(Relaxed) {
        0 => Arc::as_ptr(trx) as u64 | 1 << 48,
        id => id,
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `trx_print_low`, `innobase_mysql_print_thd`
fn trx_print(out: &mut String, trx: &Arc<trx_shared_t>, thd: Option<&ThdShared>) {
    let state = trx.state();
    let _ = write!(out, "---TRANSACTION {}, ", trx_get_id_for_print(trx));
    out.push_str(match state {
        TRX_STATE_NOT_STARTED => "not started",
        TRX_STATE_PREPARED => "ACTIVE (PREPARED)",
        TRX_STATE_COMMITTED_IN_MEMORY => "COMMITTED IN MEMORY",
        _ => "ACTIVE",
    });
    if matches!(state, TRX_STATE_ACTIVE | TRX_STATE_PREPARED) {
        let _ = write!(out, " {} sec", unix_time() - trx.start_time.load(Relaxed));
    }
    if thd.is_none() {
        out.push_str(" recovered trx");
    }
    out.push('\n');
    let locks = lock_trx_info(trx);
    let mut line = String::new();
    if locks.waiting.is_some() {
        line.push_str("LOCK WAIT ");
    }
    if locks.n_structs > 0 {
        // The size of the structures in memory is not MySQL's.
        let _ = write!(
            line,
            "{} lock struct(s), heap size {}, {} row lock(s)",
            locks.n_structs, locks.memory, locks.n_rows
        );
    }
    let undo_no = trx.undo_no.load(Relaxed);
    if undo_no != 0 {
        let _ = write!(line, ", undo log entries {undo_no}");
    }
    if !line.is_empty() {
        let _ = writeln!(out, "{line}");
    }
    if let Some(thd) = thd.filter(|_| state != TRX_STATE_NOT_STARTED) {
        let data = thd.data();
        let _ = writeln!(
            out,
            "MySQL thread id {}, OS thread handle 0, query id 0 {} {} {}",
            thd.thread_id,
            lossy(&data.host),
            lossy(&data.ip),
            lossy(&data.user)
        );
        if let Some(query) = &data.query {
            let _ = writeln!(out, "{}", lossy(&query[..query.len().min(3000)]));
        }
    }
    if let Some(what) = &locks.waiting {
        let secs = unix_time() - trx.wait_started.load(Relaxed);
        let _ = writeln!(
            out,
            "------- TRX HAS BEEN WAITING {secs} SEC FOR THIS LOCK TO BE GRANTED:\n{what}\n------------------"
        );
    }
}

/// `srv_printf_innodb_monitor`
pub(crate) fn srv_printf_innodb_monitor(timestamp: &str) -> String {
    let mut out = String::new();
    let line = "=".repeat(37);
    let _ = writeln!(out, "\n{line}\n{timestamp} INNODB MONITOR OUTPUT\n{line}");
    let heading = |out: &mut String, name: &str| {
        let line = "-".repeat(name.len());
        let _ = writeln!(out, "{line}\n{name}\n{line}");
    };
    heading(&mut out, "BACKGROUND THREAD");
    heading(&mut out, "SEMAPHORES");
    heading(&mut out, "TRANSACTIONS");
    let (sys, purge) = (trx_sys(), innodb::trx0purge::purge_sys());
    let _ = writeln!(out, "Trx id counter {}", sys.next_trx_id());
    let limit = purge.view.read().low_limit_no;
    let _ = writeln!(
        out,
        "Purge done for trx's n:o < {limit} undo n:o < 0 state: running but idle"
    );
    let _ = writeln!(out, "History list length {}", sys.rseg_history_len.load(Relaxed));
    out.push_str("LIST OF TRANSACTIONS FOR EACH SESSION:\n");
    let (idle, busy): (Vec<_>, Vec<_>) = all_trx()
        .into_iter()
        .partition(|(t, _)| t.state() == TRX_STATE_NOT_STARTED);
    for (trx, thd) in idle.iter().chain(&busy) {
        trx_print(&mut out, trx, thd.as_deref());
    }
    heading(&mut out, "FILE I/O");
    let stat = &buf_pool().stat;
    let (read, written) = (stat.n_pages_read.load(Relaxed), stat.n_pages_written.load(Relaxed));
    let _ = writeln!(out, "{read} OS file reads, {written} OS file writes");
    heading(&mut out, "INSERT BUFFER AND ADAPTIVE HASH INDEX");
    heading(&mut out, "LOG");
    let log = log_sys();
    let _ = writeln!(out, "Log sequence number          {}", log.get_lsn());
    let _ = writeln!(out, "Log flushed up to            {}", log.flushed_to_disk_lsn());
    heading(&mut out, "BUFFER POOL AND MEMORY");
    let _ = writeln!(out, "Buffer pool size   {}", buf_pool().curr_size());
    let created = stat.n_pages_created.load(Relaxed);
    let _ = writeln!(out, "Pages read {read}, created {created}, written {written}");
    heading(&mut out, "ROW OPERATIONS");
    heading(&mut out, "END OF INNODB MONITOR OUTPUT");
    // MySQL underlines its end in another way.
    let end = out.trim_end().rfind('\n').unwrap_or(out.len());
    out.truncate(end + 1);
    out.push_str(&"=".repeat(28));
    out.push('\n');
    out
}

/// `fill_trx_row`
pub(crate) fn innodb_trx_rows() -> Vec<Row> {
    let n = |v: u64| Value::Uint(v);
    let level = |l| match l {
        0 => "READ UNCOMMITTED",
        1 => "READ COMMITTED",
        2 => "REPEATABLE READ",
        _ => "SERIALIZABLE",
    };
    let row = |(trx, thd): (Arc<trx_shared_t>, Option<Arc<ThdShared>>)| {
        let trx_lock_info {
            n_structs,
            n_tables,
            n_rows,
            memory,
            waiting,
            lock_id,
        } = lock_trx_info(&trx);
        let undo_no = trx.undo_no.load(Relaxed);
        let query = thd.as_ref().and_then(|t| t.data().query.clone());
        let id = trx.id.load(Relaxed);
        let waits = waiting.is_some();
        vec![
            n(trx_get_id_for_print(&trx)),
            text(if waits { "LOCK WAIT" } else { "RUNNING" }),
            Value::Datetime(trx.start_time.load(Relaxed)),
            lock_id.map_or(Value::Null, |l| text(format!("{}:{l}", trx_get_id_for_print(&trx)))),
            if waits {
                Value::Datetime(trx.wait_started.load(Relaxed))
            } else {
                Value::Null
            },
            n(undo_no + n_structs),
            n(thd.as_ref().map_or(0, |t| t.thread_id.into())),
            query.map_or(Value::Null, |q| text(&q[..q.len().min(1024)])),
            Value::Null,
            n(0),
            n(n_tables),
            n(n_structs),
            n(memory),
            n(n_rows),
            n(undo_no),
            n(0),
            text(level(trx.isolation_level.load(Relaxed))),
            n(1),
            n(1),
            Value::Null,
            n(0),
            n(0),
            n(0),
            n((id == 0 && n_structs == 0) as u64),
            if waits { n(1) } else { Value::Null },
        ]
    };
    all_trx()
        .into_iter()
        .filter(|(t, _)| t.state() != TRX_STATE_NOT_STARTED)
        .map(row)
        .collect()
}
