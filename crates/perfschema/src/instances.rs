// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_{os_global_by_type,table_handles,tiws_by_table,tiws_by_index_usage,tlws_by_table}.cc,
// table_mems_*.cc, table_performance_timers.cc, table_socket_*.cc.

//! The tables of `performance_schema` about the tables and sockets that are in use, and about memory.

use crate::summaries::single;
use crate::{Row, StateTable, Value, register, text};
use psi::*;
use session::{Reported, Thd};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

type Rows = Result<Vec<Row>, Reported>;

pub(crate) fn init() {
    let forget_io: fn(&mut Thd) -> Result<(), Reported> = |_| {
        for_all_stats(|stat| {
            stat.no_index = TableIoStat::default();
            stat.indexes.clear();
        });
        Ok(())
    };
    let forget_locks: fn(&mut Thd) -> Result<(), Reported> = |_| {
        for_all_stats(|stat| stat.locks = Default::default());
        Ok(())
    };
    let forget_all: fn(&mut Thd) -> Result<(), Reported> = |_| {
        for_all_stats(|stat| *stat = TableStat::default());
        Ok(())
    };
    type Table = (
        &'static str,
        fn(&mut Thd) -> Rows,
        Option<fn(&mut Thd) -> Result<(), Reported>>,
    );
    let tables: [Table; 14] = [
        (
            "socket_instances",
            |_| Ok(sockets().iter().map(socket_row).collect()),
            None,
        ),
        (
            "socket_summary_by_instance",
            |_| Ok(sockets().iter().map(socket_summary).collect()),
            Some(|_| {
                reset_socket_instances();
                Ok(())
            }),
        ),
        (
            "socket_summary_by_event_name",
            |_| Ok(sockets_by_event_name()),
            Some(|_| {
                reset_socket_instances();
                reset_socket_classes();
                Ok(())
            }),
        ),
        ("objects_summary_global_by_type", objects, Some(forget_all)),
        ("table_io_waits_summary_by_table", io_by_table, Some(forget_io)),
        ("table_io_waits_summary_by_index_usage", io_by_index, Some(forget_io)),
        ("table_lock_waits_summary_by_table", locks_by_table, Some(forget_locks)),
        ("table_handles", handles, None),
        ("performance_timers", timers, None),
        (
            "memory_summary_global_by_event_name",
            |_| Ok(memory(vec![Vec::new()])),
            Some(|_| Ok(())),
        ),
        (
            "memory_summary_by_thread_by_event_name",
            |_| {
                Ok(memory(
                    threads()
                        .iter()
                        .map(|t| vec![Value::Uint(t.thread_internal_id)])
                        .collect(),
                ))
            },
            Some(|_| Ok(())),
        ),
        (
            "memory_summary_by_account_by_event_name",
            |_| Ok(memory(names(&ACCOUNTS, true, true))),
            Some(|_| Ok(())),
        ),
        (
            "memory_summary_by_user_by_event_name",
            |_| Ok(memory(names(&USERS, true, false))),
            Some(|_| Ok(())),
        ),
        (
            "memory_summary_by_host_by_event_name",
            |_| Ok(memory(names(&HOSTS, false, true))),
            Some(|_| Ok(())),
        ),
    ];
    for (name, rows, truncate) in tables {
        register(
            name,
            StateTable {
                truncate,
                ..StateTable::readonly(rows)
            },
        );
    }
}

fn socket_row(socket: &Arc<PfsSocket>) -> Row {
    let (ip, port) = socket
        .address
        .map_or((String::new(), 0), |a| (a.ip().to_string(), a.port()));
    let is_idle = socket.is_idle.load(Relaxed);
    vec![
        text(socket.class.name),
        Value::Uint(socket.instance),
        socket
            .owner()
            .map_or(Value::Null, |thread| Value::Uint(thread.thread_internal_id)),
        Value::Int(socket.fd.into()),
        text(ip),
        Value::Uint(port.into()),
        text(if is_idle { "IDLE" } else { "ACTIVE" }),
    ]
}

fn socket_summary(socket: &Arc<PfsSocket>) -> Row {
    let mut row = vec![text(socket.class.name), Value::Uint(socket.instance)];
    row.extend(socket_io(&socket.stat()));
    row
}

fn sockets_by_event_name() -> Vec<Row> {
    let row = |class: &InstrClass| {
        let mut row = vec![text(class.name)];
        row.extend(socket_io(&socket_class_stat(class)));
        row
    };
    let all = classes().of_type(ClassType::Socket).iter();
    all.filter(|class| class.is_registered()).map(row).collect()
}

/// COUNT_STAR to MAX_TIMER_MISC
fn socket_io(stat: &IoStat) -> Row {
    let mut row = single(&stat.sum_waits()).to_vec();
    for (sum, has_bytes) in [(&stat.read, true), (&stat.write, true), (&stat.misc, false)] {
        row.extend(single(&sum.waits));
        row.extend(has_bytes.then_some(Value::Uint(sum.bytes)));
    }
    row
}

fn for_all_stats(change: fn(&mut TableStat)) {
    table_shares().iter().for_each(|share| change(&mut share.stat.lock()));
    table_handles()
        .iter()
        .for_each(|handle| change(&mut handle.stat.lock()));
}

fn names(table: &Table, with_user: bool, with_host: bool) -> Vec<Row> {
    let name = |name: &Option<Box<[u8]>>| name.as_ref().map_or(Value::Null, text);
    let row = |c: &Arc<Counted>| {
        let user = with_user.then(|| name(&c.user));
        user.into_iter().chain(with_host.then(|| name(&c.host))).collect()
    };
    table.rows().iter().map(row).collect()
}

/// shortcut: memory is not counted by what it is for: all counts are 0. To be done with an allocator that knows it.
fn memory(who: Vec<Row>) -> Vec<Row> {
    let mut rows = Vec::new();
    for who in who {
        for class in classes().of_type(ClassType::Memory) {
            let mut row = who.clone();
            row.push(text(class.name));
            row.extend([const { Value::Uint(0) }; 4]);
            row.extend([const { Value::Int(0) }; 6]);
            rows.push(row);
        }
    }
    rows
}

/// OBJECT_TYPE, OBJECT_SCHEMA, OBJECT_NAME
fn object(share: &TableShareStat) -> Row {
    vec![text(share.object_type()), text(&share.schema), text(&share.name)]
}

/// The tables that `setup_objects` has measured, with their sums
fn measured() -> Vec<(Row, Arc<TableShareStat>, TableStat)> {
    let handles = table_handles();
    let shares = table_shares()
        .into_iter()
        .filter(|share| !share.is_temporary && share.is_enabled());
    shares
        .map(|share| (object(&share), share.clone(), share.all(&handles)))
        .collect()
}

fn sum(stats: &[SingleStat]) -> SingleStat {
    let mut sum = SingleStat::default();
    stats.iter().for_each(|stat| sum.aggregate(stat));
    sum
}

/// COUNT_STAR to MAX_TIMER_DELETE
fn io_columns(io: &TableIoStat) -> Row {
    let write = sum(&[io.insert, io.update, io.delete]);
    let all = sum(&[io.fetch, write]);
    let stats = [all, io.fetch, write, io.fetch, io.insert, io.update, io.delete];
    stats.iter().flat_map(single).collect()
}

fn io_by_table(_: &mut Thd) -> Rows {
    Ok(measured()
        .into_iter()
        .map(|(name, _, stat)| [name, io_columns(&stat.io())].concat())
        .collect())
}

fn io_by_index(_: &mut Thd) -> Rows {
    let mut rows = Vec::new();
    for (name, share, stat) in measured() {
        let none = TableIoStat::default();
        for (i, index) in share.index_names.iter().enumerate() {
            let io = stat.indexes.get(i).unwrap_or(&none);
            rows.push([name.clone(), vec![text(index.as_bytes())], io_columns(io)].concat());
        }
        rows.push([name, vec![Value::Null], io_columns(&stat.no_index)].concat());
    }
    Ok(rows)
}

fn locks_by_table(_: &mut Thd) -> Rows {
    let row = |(name, _, stat): (Row, Arc<TableShareStat>, TableStat)| {
        let (read, write) = (sum(&stat.locks[..5]), sum(&stat.locks[5..]));
        let mut all = vec![sum(&[read, write]), read, write];
        all.extend(stat.locks);
        [name, all.iter().flat_map(single).collect()].concat()
    };
    Ok(measured().into_iter().map(row).collect())
}

fn objects(_: &mut Thd) -> Rows {
    let row = |(name, _, stat): (Row, Arc<TableShareStat>, TableStat)| {
        let io = stat.io();
        let all = [io.fetch, io.insert, io.update, io.delete, sum(&stat.locks)];
        [name, single(&sum(&all)).to_vec()].concat()
    };
    Ok(measured().into_iter().map(row).collect())
}

fn handles(_: &mut Thd) -> Rows {
    let lock = |lock: u32| match TABLE_LOCKS.get(lock as usize) {
        Some(name) if !name.is_empty() => text(name.to_ascii_uppercase()),
        _ => Value::Null,
    };
    let row = |handle: &Arc<TableHandle>| {
        let owner = handle.owner.lock().unwrap_or((0, 0));
        let mut row = object(&handle.share);
        row.extend([Value::Uint(handle.instance), Value::Uint(owner.0), Value::Uint(owner.1)]);
        row.push(lock(handle.internal_lock.load(Relaxed)));
        row.push(lock(handle.external_lock.load(Relaxed)));
        row
    };
    Ok(table_handles()
        .iter()
        .filter(|h| h.share.is_enabled())
        .map(row)
        .collect())
}

/// Everything is timed by the clock of nanoseconds; the others are there for who computes with them.
fn timers(_: &mut Thd) -> Rows {
    let row = |name: &str, frequency: Option<u64>| {
        let number = |n: Option<u64>| n.map_or(Value::Null, Value::Uint);
        vec![
            text(name),
            number(frequency),
            number(frequency.map(|_| 1)),
            number(frequency.map(|_| 0)),
        ]
    };
    Ok(vec![
        row("CYCLE", None),
        row("NANOSECOND", Some(1_000_000_000)),
        row("MICROSECOND", Some(1_000_000)),
        row("MILLISECOND", Some(1_000)),
        row("THREAD_CPU", None),
    ])
}

/// SHOW ENGINE PERFORMANCE_SCHEMA STATUS: how large a row of each buffer is, how many there are, and what they take.
pub fn show_status() -> Vec<(String, u64)> {
    let c = classes();
    let threads = threads();
    let count = |rows: fn(&ThreadEvents) -> usize| threads.iter().map(|t| rows(&t.events.lock())).sum::<usize>();
    let buffers = [
        (
            "events_waits_history",
            size_of::<WaitEvent>(),
            count(|e| e.waits_history.len()),
        ),
        (
            "events_waits_history_long",
            size_of::<WaitEvent>(),
            WAITS_LONG.lock().len(),
        ),
        ("(pfs_instr_class)", size_of::<InstrClass>(), c.instruments.len()),
        ("(pfs_thread_class)", size_of::<ThreadClass>(), c.threads.len()),
        ("threads", size_of::<PfsThread>(), threads.len()),
        ("(pfs_table_share)", size_of::<TableShareStat>(), table_shares().len()),
        ("(pfs_table)", size_of::<TableHandle>(), table_handles().len()),
        ("setup_actors", size_of::<SetupActor>(), ACTORS.rows().len()),
        ("setup_objects", size_of::<SetupObject>(), OBJECTS.rows().len()),
        ("accounts", size_of::<Counted>(), ACCOUNTS.rows().len()),
        ("users", size_of::<Counted>(), USERS.rows().len()),
        ("hosts", size_of::<Counted>(), HOSTS.rows().len()),
        (
            "events_stages_history",
            size_of::<StageEvent>(),
            count(|e| e.stages_history.len()),
        ),
        (
            "events_stages_history_long",
            size_of::<StageEvent>(),
            STAGES_LONG.lock().len(),
        ),
        (
            "events_statements_history",
            size_of::<StatementEvent>(),
            count(|e| e.statements_history.len()),
        ),
        (
            "events_statements_history_long",
            size_of::<StatementEvent>(),
            STATEMENTS_LONG.lock().len(),
        ),
        (
            "events_statements_summary_by_digest",
            size_of::<DigestStat>(),
            digests().len(),
        ),
        (
            "events_statements_summary_by_program",
            size_of::<Program>(),
            programs().len(),
        ),
        (
            "prepared_statements_instances",
            size_of::<PreparedStmt>(),
            prepared_stmts().len(),
        ),
        (
            "events_transactions_history",
            size_of::<TransactionEvent>(),
            count(|e| e.transactions_history.len()),
        ),
        (
            "events_transactions_history_long",
            size_of::<TransactionEvent>(),
            TRANSACTIONS_LONG.lock().len(),
        ),
    ];
    let mut rows = Vec::new();
    let mut total = 0;
    for (name, size, count) in buffers {
        let memory = (size * count) as u64;
        total += memory;
        let of = [("size", size as u64), ("count", count as u64), ("memory", memory)];
        rows.extend(of.map(|(what, value)| (format!("{name}.{what}"), value)));
    }
    rows.push(("performance_schema.memory".into(), total));
    rows
}
