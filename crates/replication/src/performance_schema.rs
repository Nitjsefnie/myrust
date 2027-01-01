// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_replication_*.cc.

//! The tables of `performance_schema` about channels.

use crate::rpl_filter::RplFilter;
use crate::rpl_msr::{self, Channel, GLOBAL_FILTER, LastError, Runner, Running};
use crate::rpl_rli::{AssignGtids, PkCheck};
use perfschema::computed::{Row, StateTable, Value, register, text};
use session::stages::stage_sql_thd_waiting_until_delay;
use session::{Reported, Thd, my_micro_time};
use std::sync::Arc;

/// Once, at the start
pub fn init() {
    for (name, rows) in [
        (
            "replication_connection_configuration",
            connection_configuration as fn(&mut Thd) -> Result<Vec<Row>, Reported>,
        ),
        ("replication_connection_status", connection_status),
        ("replication_applier_configuration", applier_configuration),
        ("replication_applier_status", applier_status),
        ("replication_applier_status_by_coordinator", by_coordinator),
        ("replication_applier_status_by_worker", by_worker),
        ("replication_applier_filters", filters),
        ("replication_applier_global_filters", global_filters),
    ] {
        register(name, StateTable::readonly(rows));
    }
}

fn channels() -> impl Iterator<Item = Arc<Channel>> {
    rpl_msr::all().into_iter().filter(|c| c.is_configured())
}

fn yes(b: bool) -> Value {
    text(if b { "YES" } else { "NO" })
}

fn one(b: bool) -> Value {
    text(if b { "1" } else { "0" })
}

const NEVER: Value = Value::Micros(0);

/// Number, message and time of an error
fn error(e: &LastError) -> [Value; 3] {
    [Value::Int(e.number.into()), text(&e.message), Value::Micros(e.time)]
}

/// `THREAD_ID` of a thread that runs
fn thread_id(runner: &Runner) -> Value {
    let run = runner.lock();
    let id = run.thd.as_ref().and_then(|thd| psi::find_thread(thd.thread_id.into()));
    id.map_or(Value::Null, |thread| Value::Uint(thread.internal_id()))
}

fn connection_configuration(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let row = |channel: Arc<Channel>| {
        let mi = channel.mi.lock();
        vec![
            text(&channel.name),
            text(&mi.host),
            Value::Int(mi.port.into()),
            text(mi.get_user()),
            text(&mi.bind_addr),
            one(mi.auto_position),
            yes(mi.ssl),
            text(&mi.ssl_ca),
            text(&mi.ssl_capath),
            text(&mi.ssl_cert),
            text(&mi.ssl_cipher),
            text(&mi.ssl_key),
            yes(mi.ssl_verify_server_cert),
            text(&mi.ssl_crl),
            text(&mi.ssl_crlpath),
            Value::Int(mi.connect_retry.into()),
            Value::Uint(mi.retry_count),
            Value::Double(mi.heartbeat_period.into()),
            text(&mi.tls_version),
            text(&mi.public_key_path),
            yes(mi.get_public_key),
            text(&mi.network_namespace),
            text(&mi.compression_algorithm),
            Value::Int(mi.zstd_compression_level.into()),
            mi.tls_ciphersuites.as_ref().map_or(Value::Null, text),
            one(mi.source_connection_auto_failover),
            one(mi.gtid_only),
        ]
    };
    Ok(channels().map(row).collect())
}

fn connection_status(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let row = |channel: Arc<Channel>| {
        let mi = channel.mi.lock().clone();
        let state = match channel.io.running() {
            Running::Yes => "ON",
            Running::Connecting => "CONNECTING",
            Running::No => "OFF",
        };
        let mut row = vec![
            text(&channel.name),
            text(""),
            text(&mi.master_uuid),
            thread_id(&channel.io),
            text(state),
            Value::Uint(mi.received_heartbeats),
            Value::Micros(mi.last_heartbeat),
            text(channel.rli.lock().retrieved.to_string()),
        ];
        row.extend(error(&channel.io.error.lock()));
        let received = channel.received.lock();
        for (transaction, ended) in [(&received.last_queued, true), (&received.queueing, false)] {
            let (gtid, times) = transaction.as_ref().map_or((String::new(), [0; 4]), |t| (t.gtid.clone(), t.times()));
            row.push(text(gtid));
            row.extend(times[..if ended { 4 } else { 3 }].iter().map(|t| Value::Micros(*t)));
        }
        row
    };
    Ok(channels().map(row).collect())
}

fn applier_configuration(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let row = |channel: Arc<Channel>| {
        let rli = channel.rli.lock();
        let user = rli.privilege_checks_user.as_ref();
        let (kind, value) = match &rli.assign_gtids {
            AssignGtids::Off => ("OFF", Value::Null),
            AssignGtids::Local(uuid) => ("LOCAL", text(uuid)),
            AssignGtids::Uuid(uuid) => ("UUID", text(uuid)),
        };
        vec![
            text(&channel.name),
            Value::Int(rli.sql_delay.into()),
            user.map_or(Value::Null, |(user, host)| text(format!("'{user}'@'{host}'"))),
            yes(rli.require_row_format),
            text(match rli.require_table_primary_key_check {
                PkCheck::Stream => "STREAM",
                PkCheck::On => "ON",
                PkCheck::Off => "OFF",
                PkCheck::Generate => "GENERATE",
            }),
            text(kind),
            value,
        ]
    };
    Ok(channels().map(row).collect())
}

fn on(runner: &Runner) -> Value {
    text(if runner.running() == Running::No { "OFF" } else { "ON" })
}

fn applier_status(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let row = |channel: Arc<Channel>| {
        let waits = {
            let run = channel.sql.lock();
            run.thd
                .as_ref()
                .is_some_and(|thd| thd.stage() == stage_sql_thd_waiting_until_delay)
        };
        let rli = channel.rli.lock();
        let left = rli.sql_delay_end.saturating_sub(my_micro_time() / 1_000_000);
        vec![
            text(&channel.name),
            on(&channel.sql),
            if waits { Value::Uint(left) } else { Value::Null },
            Value::Uint(rli.retried_trans),
        ]
    };
    Ok(channels().map(row).collect())
}

fn by_coordinator(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let row = |channel: Arc<Channel>| {
        let mut row = vec![text(&channel.name), thread_id(&channel.sql), on(&channel.sql)];
        row.extend(error(&channel.sql.error.lock()));
        let worker = channel.worker.lock();
        for (transaction, ended) in [(&worker.last, true), (&worker.current, false)] {
            let (gtid, times) = transaction.as_ref().map_or((String::new(), [0; 4]), |t| (t.gtid.clone(), t.times()));
            row.push(text(gtid));
            row.extend(times[..if ended { 4 } else { 3 }].iter().map(|t| Value::Micros(*t)));
        }
        row
    };
    Ok(channels().map(row).collect())
}

/// One row for each of `replica_parallel_workers`: the first tells of the thread that applies, and the others have nothing to do.
fn by_worker(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let mut rows = Vec::new();
    for channel in channels() {
        let workers = channel.rli.lock().number_of_workers.max(1);
        for id in 1..=workers {
            let worker = if id == 1 { channel.worker.lock().clone() } else { Default::default() };
            let mut row = vec![
                text(&channel.name),
                Value::Uint(id.into()),
                thread_id(&channel.sql),
                on(&channel.sql),
            ];
            row.extend(error(&worker.error));
            for (transaction, ended) in [(&worker.last, true), (&worker.current, false)] {
                let (gtid, times) =
                    transaction.as_ref().map_or((String::new(), [0; 4]), |t| (t.gtid.clone(), t.times()));
                row.push(text(gtid));
                row.extend(times[..if ended { 4 } else { 3 }].iter().map(|t| Value::Micros(*t)));
            }
            for retries in [worker.last.as_ref(), worker.current.as_ref()] {
                let retries = retries.map_or(0, |t| t.retries);
                row.extend([Value::Uint(retries), Value::Int(0), text(""), NEVER]);
            }
            rows.push(row);
        }
    }
    Ok(rows)
}

/// The rules of a filter by the names that SHOW REPLICA STATUS has for them
fn rules(f: &RplFilter) -> Vec<(&'static str, Vec<u8>)> {
    let lists = [
        ("REPLICATE_DO_DB", &f.do_db),
        ("REPLICATE_IGNORE_DB", &f.ignore_db),
        ("REPLICATE_DO_TABLE", &f.do_table),
        ("REPLICATE_IGNORE_TABLE", &f.ignore_table),
        ("REPLICATE_WILD_DO_TABLE", &f.wild_do_table),
        ("REPLICATE_WILD_IGNORE_TABLE", &f.wild_ignore_table),
    ];
    let lists = lists.into_iter().map(|(name, list)| (name, list.join(&b',')));
    lists
        .chain([("REPLICATE_REWRITE_DB", f.rewrite_text())])
        .filter(|(_, rule)| !rule.is_empty())
        .collect()
}

fn filters(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let mut rows = Vec::new();
    for channel in channels() {
        let rli = channel.rli.lock();
        for (name, rule) in rules(&rli.filter) {
            rows.push(vec![
                text(&channel.name),
                text(name),
                text(rule),
                text(rli.filter.configured_by.name()),
                Value::Micros(rli.filter.active_since),
                Value::Uint(rli.filter.counter),
            ]);
        }
    }
    Ok(rows)
}

fn global_filters(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    let filter = GLOBAL_FILTER.lock();
    let row = |(name, rule)| {
        vec![
            text(name),
            text(rule),
            text(filter.configured_by.name()),
            Value::Micros(filter.active_since),
        ]
    };
    Ok(rules(&filter).into_iter().map(row).collect())
}
