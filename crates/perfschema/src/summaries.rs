// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_e{ees,sgs,sms,smh,ts,ws}_*.cc, pfs_visitor.cc.

//! The tables of sums: by account, host, thread, user and for the whole server, by digest and by program.
//!
//! What a thread did moves on when it ends: to its account, when that goes to its user and its host, then to the server. A table shows what
//! lies at its level with all that has not got there yet.

use crate::events::{counters, digest, in_utf8mb4, pico};
use crate::{Row, StateTable, Value, register, text};
use psi::*;
use session::{Reported, Thd};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

type Rows = Result<Vec<Row>, Reported>;

/// Of whom a table has the sums
#[derive(Clone, Copy, PartialEq)]
enum By {
    Account,
    Host,
    Thread,
    User,
    Global,
}

/// Which sums
#[derive(Clone, Copy, PartialEq)]
enum What {
    Waits,
    Stages,
    Statements,
    Transactions,
    Errors,
}

pub(crate) fn init() {
    macro_rules! tables {
        ($($what:ident: $($by:ident $name:literal),*;)*) => {
            $($(register($name, StateTable {
                rows: |_| Ok(rows(What::$what, By::$by)),
                truncate: Some(|_| {
                    truncate(What::$what, By::$by);
                    Ok(())
                }),
                change: None,
            });)*)*
        };
    }
    tables! {
        Waits: Account "events_waits_summary_by_account_by_event_name", Host "events_waits_summary_by_host_by_event_name",
            Thread "events_waits_summary_by_thread_by_event_name", User "events_waits_summary_by_user_by_event_name",
            Global "events_waits_summary_global_by_event_name";
        Stages: Account "events_stages_summary_by_account_by_event_name", Host "events_stages_summary_by_host_by_event_name",
            Thread "events_stages_summary_by_thread_by_event_name", User "events_stages_summary_by_user_by_event_name",
            Global "events_stages_summary_global_by_event_name";
        Statements: Account "events_statements_summary_by_account_by_event_name",
            Host "events_statements_summary_by_host_by_event_name", Thread "events_statements_summary_by_thread_by_event_name",
            User "events_statements_summary_by_user_by_event_name", Global "events_statements_summary_global_by_event_name";
        Transactions: Account "events_transactions_summary_by_account_by_event_name",
            Host "events_transactions_summary_by_host_by_event_name",
            Thread "events_transactions_summary_by_thread_by_event_name",
            User "events_transactions_summary_by_user_by_event_name", Global "events_transactions_summary_global_by_event_name";
        Errors: Account "events_errors_summary_by_account_by_error", Host "events_errors_summary_by_host_by_error",
            Thread "events_errors_summary_by_thread_by_error", User "events_errors_summary_by_user_by_error",
            Global "events_errors_summary_global_by_error";
    }
    register(
        "events_statements_summary_by_digest",
        StateTable {
            truncate: Some(|_| {
                reset_digests();
                Ok(())
            }),
            ..StateTable::readonly(by_digest)
        },
    );
    register(
        "events_statements_histogram_by_digest",
        StateTable {
            truncate: Some(|_| {
                reset_digest_histograms();
                Ok(())
            }),
            ..StateTable::readonly(histogram_by_digest)
        },
    );
    register(
        "events_statements_histogram_global",
        StateTable {
            truncate: Some(|_| {
                GLOBAL_HISTOGRAM.lock().reset();
                Ok(())
            }),
            ..StateTable::readonly(histogram_global)
        },
    );
    register(
        "events_statements_summary_by_program",
        StateTable {
            truncate: Some(|_| {
                programs()
                    .iter()
                    .for_each(|program| *program.stat.lock() = Default::default());
                Ok(())
            }),
            ..StateTable::readonly(by_program)
        },
    );
    register(
        "prepared_statements_instances",
        StateTable {
            truncate: Some(|_| {
                prepared_stmts()
                    .iter()
                    .for_each(|stmt| *stmt.stat.lock() = Default::default());
                Ok(())
            }),
            ..StateTable::readonly(prepared_statements)
        },
    );
    register(
        "accounts",
        StateTable {
            truncate: Some(|_| {
                purge_accounts();
                Ok(())
            }),
            ..StateTable::readonly(|_| Ok(counted(&ACCOUNTS, true, true)))
        },
    );
    register(
        "users",
        StateTable {
            truncate: Some(|_| {
                flush_accounts(std::mem::take);
                purge_users();
                Ok(())
            }),
            ..StateTable::readonly(|_| Ok(counted(&USERS, true, false)))
        },
    );
    register(
        "hosts",
        StateTable {
            truncate: Some(|_| {
                flush_accounts(std::mem::take);
                purge_hosts();
                Ok(())
            }),
            ..StateTable::readonly(|_| Ok(counted(&HOSTS, false, true)))
        },
    );
}

fn name(name: &Option<Box<[u8]>>) -> Value {
    name.as_ref().map_or(Value::Null, text)
}

fn counted(table: &Table, with_user: bool, with_host: bool) -> Vec<Row> {
    let row = |c: Arc<Counted>| {
        let mut row = Vec::new();
        row.extend(with_user.then(|| name(&c.user)));
        row.extend(with_host.then(|| name(&c.host)));
        row.extend([&c.current_connections, &c.total_connections].map(|n| Value::Uint(n.load(Relaxed))));
        row.extend([Value::Uint(0), Value::Uint(0)]);
        row
    };
    table.rows().into_iter().map(row).collect()
}

/// COUNT_STAR, SUM_TIMER_WAIT, MIN_…, AVG_…, MAX_…
pub(crate) fn single(stat: &SingleStat) -> [Value; 5] {
    let average = stat.sum.saturating_mul(1000).checked_div(stat.count).unwrap_or(0);
    let min = if stat.has_timed_stats() { stat.min } else { 0 };
    [
        Value::Uint(stat.count),
        pico(stat.sum),
        pico(min),
        Value::Uint(average),
        pico(stat.max),
    ]
}

/// SUM_LOCK_TIME to COUNT_SECONDARY
fn rest_of_statement(stat: &StatementStat) -> Row {
    let mut row = vec![
        pico(stat.counters.lock_time),
        Value::Uint(stat.error_count),
        Value::Uint(stat.warning_count),
        Value::Uint(stat.counters.rows_affected),
    ];
    row.extend(counters(&stat.counters));
    row.extend([
        pico(stat.cpu_time),
        Value::Uint(0),
        Value::Uint(0),
        Value::Uint(stat.count_secondary),
    ]);
    row
}

/// Takes the sums of one kind out.
fn take(what: What, stats: &mut Stats) -> Stats {
    let mut taken = Stats::default();
    match what {
        What::Waits => std::mem::swap(&mut stats.waits, &mut taken.waits),
        What::Stages => std::mem::swap(&mut stats.stages, &mut taken.stages),
        What::Statements => std::mem::swap(&mut stats.statements, &mut taken.statements),
        What::Transactions => std::mem::swap(&mut stats.transactions, &mut taken.transactions),
        What::Errors => std::mem::swap(&mut stats.errors, &mut taken.errors),
    }
    taken
}

/// TRUNCATE: the sums of a level move up, those of the levels below with them.
fn truncate(what: What, by: By) {
    let of = |stats: &mut Stats| take(what, stats);
    for thread in threads() {
        thread.flush_stats(of);
    }
    if by == By::Thread {
        return;
    }
    flush_accounts(of);
    match by {
        By::User => flush_users(of),
        By::Host => flush_hosts(of),
        By::Global => {
            flush_users(of);
            flush_hosts(of);
            take(what, &mut GLOBAL_STATS.lock());
            if what == What::Waits {
                reset_socket_instances();
                reset_socket_classes();
            }
        }
        By::Account | By::Thread => {}
    }
}

type Name = Option<Box<[u8]>>;

/// `visit_socket_instances`: the sockets that the thread serves
fn add_sockets(stats: &mut Stats, thread: &Arc<PfsThread>, sockets: &[Arc<PfsSocket>]) {
    let is_own = |socket: &&Arc<PfsSocket>| socket.owner().is_some_and(|owner| Arc::ptr_eq(&owner, thread));
    for socket in sockets.iter().filter(is_own) {
        stats.waits.of(socket.class.index).aggregate(&socket.stat().sum_waits());
    }
}

/// The sums of a table: who they are of, as the first columns
fn levels(by: By) -> Vec<(Row, Stats)> {
    let (threads, sockets) = (threads(), sockets());
    if by == By::Thread {
        let of = |thread: &Arc<PfsThread>| {
            let mut stats = thread.events.lock().stats.clone();
            add_sockets(&mut stats, thread, &sockets);
            (vec![Value::Uint(thread.thread_internal_id)], stats)
        };
        return threads.iter().map(of).collect();
    }
    if by == By::Global {
        let mut all = GLOBAL_STATS.lock().clone();
        HOSTS.rows().iter().for_each(|host| all.aggregate(&host.stats.lock()));
        ACCOUNTS
            .rows()
            .iter()
            .for_each(|account| all.aggregate(&account.stats.lock()));
        threads
            .iter()
            .for_each(|thread| all.aggregate(&thread.events.lock().stats));
        return vec![(Vec::new(), all)];
    }
    let key = |user: &Name, host: &Name| match by {
        By::Account => (user.clone(), host.clone()),
        By::User => (user.clone(), None),
        _ => (None, host.clone()),
    };
    let mut all: BTreeMap<(Name, Name), Stats> = BTreeMap::new();
    let table = match by {
        By::Account => &ACCOUNTS,
        By::User => &USERS,
        _ => &HOSTS,
    };
    for row in table.rows() {
        all.insert(key(&row.user, &row.host), row.stats.lock().clone());
    }
    if by != By::Account {
        for account in ACCOUNTS.rows() {
            if let Some(stats) = all.get_mut(&key(&account.user, &account.host)) {
                stats.aggregate(&account.stats.lock());
            }
        }
    }
    for thread in &threads {
        let key = thread.with_account(|a| a.map(|a| key(&a.user_name, &a.host_name)));
        if let Some(stats) = key.and_then(|key| all.get_mut(&key)) {
            stats.aggregate(&thread.events.lock().stats);
            add_sockets(stats, thread, &sockets);
        }
    }
    let row = |((user, host), stats): ((Name, Name), Stats)| {
        let columns = match by {
            By::Account => vec![name(&user), name(&host)],
            By::User => vec![name(&user)],
            _ => vec![name(&host)],
        };
        (columns, stats)
    };
    all.into_iter().map(row).collect()
}

fn rows(what: What, by: By) -> Vec<Row> {
    let mut rows = Vec::new();
    let classes = classes();
    for (who, stats) in levels(by) {
        let mut add = |rest: Row| rows.push([who.clone(), rest].concat());
        let of_class = |class: &InstrClass| match what {
            What::Waits => class.class_type.is_wait(),
            What::Stages => class.class_type == ClassType::Stage,
            What::Statements => class.class_type == ClassType::Statement,
            What::Transactions => class.class_type == ClassType::Transaction,
            What::Errors => false,
        };
        for class in classes.registered().filter(|class| of_class(class)) {
            let mut row = vec![text(class.name)];
            match what {
                // What the sockets know themselves is all there is.
                What::Waits if by == By::Global && class.class_type == ClassType::Socket => {
                    row.extend(single(&socket_class_stat(class).sum_waits()));
                }
                What::Waits => row.extend(single(stats.waits.get(class.index).unwrap_or(&SingleStat::default()))),
                What::Stages => row.extend(single(stats.stages.get(class.index).unwrap_or(&SingleStat::default()))),
                What::Statements => {
                    let none = StatementStat::default();
                    let stat = stats.statements.get(class.index).unwrap_or(&none);
                    row.extend(single(&stat.timer));
                    row.extend(rest_of_statement(stat));
                }
                _ => {
                    let stat = &stats.transactions;
                    let mut both = stat.read_write;
                    both.aggregate(&stat.read_only);
                    [&both, &stat.read_write, &stat.read_only]
                        .iter()
                        .for_each(|s| row.extend(single(s)));
                }
            }
            add(row);
        }
        if what == What::Errors && !classes.of_type(ClassType::Error).is_empty() {
            errors(&stats).into_iter().for_each(&mut add);
        }
    }
    rows
}

/// Every error that the server can send, and a row for all others
fn errors(stats: &Stats) -> Vec<Row> {
    let row = |code: Option<u32>, name: Value, state: Value, stat: &ErrorStat| {
        let time = |micros: u64| match micros {
            0 => Value::Null,
            micros => Value::Micros(micros / 1_000_000 * 1_000_000),
        };
        vec![
            code.map_or(Value::Null, |code| Value::Uint(code.into())),
            name,
            state,
            Value::Uint(stat.raised),
            Value::Uint(stat.handled),
            time(stat.first_seen),
            time(stat.last_seen),
        ]
    };
    let mut others = ErrorStat::default();
    for (code, stat) in &stats.errors {
        if errors::symbol(*code).is_none() {
            others.aggregate(stat);
        }
    }
    let mut rows = vec![row(None, Value::Null, Value::Null, &others)];
    for message in errors::MESSAGES {
        let stat = stats.errors.get(&message.code).copied().unwrap_or_default();
        rows.push(row(
            Some(message.code),
            text(message.name),
            text(errors::sqlstate(message.code)),
            &stat,
        ));
    }
    rows
}

fn schema(schema: &Option<Vec<u8>>) -> Value {
    schema.as_ref().map_or(Value::Null, text)
}

/// `QUANTILE_95` and its like: the upper end of the bucket with which this part of the statements is reached
fn quantile(buckets: &[u64], part: f64) -> Value {
    let all: u64 = buckets.iter().sum();
    let wanted = all as f64 * part;
    let mut sum = 0;
    let bucket = buckets.iter().position(|count| {
        sum += count;
        sum as f64 >= wanted
    });
    match bucket {
        Some(bucket) if all > 0 => Value::Uint(BUCKET_TIMERS[bucket + 1]),
        _ => Value::Uint(0),
    }
}

fn by_digest(_: &mut Thd) -> Rows {
    let row = |d: DigestStat| {
        let mut row = vec![schema(&d.schema)];
        row.extend(digest(d.digest.as_ref()));
        row.extend(single(&d.stat.timer));
        row.extend(rest_of_statement(&d.stat));
        row.extend([Value::Micros(d.first_seen), Value::Micros(d.last_seen)]);
        row.extend([0.95, 0.99, 0.999].map(|part| quantile(d.histogram.buckets(), part)));
        match &d.sample {
            None => row.extend([Value::Null, Value::Micros(0), Value::Uint(0)]),
            Some(sample) => row.extend([
                text(in_utf8mb4(&sample.text, sample.cs)),
                Value::Micros(sample.seen),
                pico(sample.time),
            ]),
        }
        row
    };
    Ok(digests().into_iter().map(row).collect())
}

/// BUCKET_NUMBER to BUCKET_QUANTILE
fn histogram(who: &[Value], histogram: &Histogram) -> Vec<Row> {
    let all: u64 = histogram.buckets().iter().sum();
    let mut lower = 0;
    let row = |i: usize| {
        let count = histogram.buckets().get(i).copied().unwrap_or(0);
        lower += count;
        let mut row = who.to_vec();
        row.extend([i as u64, BUCKET_TIMERS[i], BUCKET_TIMERS[i + 1], count, lower].map(Value::Uint));
        row.push(Value::Double(if all == 0 { 0.0 } else { lower as f64 / all as f64 }));
        row
    };
    (0..NUMBER_OF_BUCKETS).map(row).collect()
}

fn histogram_by_digest(_: &mut Thd) -> Rows {
    let of = |d: DigestStat| {
        let [hash, _] = digest(d.digest.as_ref());
        histogram(&[schema(&d.schema), hash], &d.histogram)
    };
    Ok(digests().into_iter().flat_map(of).collect())
}

fn histogram_global(_: &mut Thd) -> Rows {
    Ok(histogram(&[], &GLOBAL_HISTOGRAM.lock()))
}

fn by_program(_: &mut Thd) -> Rows {
    let row = |program: Arc<Program>| {
        let (own, statements) = *program.stat.lock();
        let name = &program.name;
        let mut row = vec![text(name.object_type), text(&name.schema), text(&name.name)];
        row.extend(single(&own));
        row.extend(single(&statements.timer));
        row.extend(rest_of_statement(&statements));
        row
    };
    Ok(programs().into_iter().map(row).collect())
}

fn prepared_statements(_: &mut Thd) -> Rows {
    let row = |stmt: Arc<PreparedStmt>| {
        let stat = *stmt.stat.lock();
        let owner = |part: fn(&ObjectName) -> Value| stmt.owner.as_ref().map_or(Value::Null, part);
        let mut row = vec![
            Value::Uint(stmt.instance),
            Value::Uint(stmt.statement_id),
            stmt.statement_name.as_ref().map_or(Value::Null, text),
            text(&stmt.sql_text),
            Value::Uint(stmt.owner_thread_id),
            Value::Uint(stmt.owner_event_id),
            owner(|o| text(o.object_type)),
            owner(|o| text(&o.schema)),
            owner(|o| text(&o.name)),
            text("PRIMARY"),
            pico(stat.prepare.sum),
            Value::Uint(stat.reprepare.count),
        ];
        row.extend(single(&stat.execute.timer));
        row.extend(rest_of_statement(&stat.execute));
        row
    };
    Ok(prepared_stmts().into_iter().map(row).collect())
}
