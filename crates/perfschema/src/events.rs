// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_events_{stages,statements,transactions,waits}.cc.

//! The tables of events: what the threads do now, and the last that they did.

use crate::{Row, StateTable, Value, register, text};
use parser::client_charset::client_charset;
use parser::sql_digest::SqlDigestStorage;
use psi::*;
use session::{Reported, Thd};
use sha2::Digest as _;
use std::sync::Arc;
use strings::{CharsetInfo, SqlString, find_by_id, my_charset_utf8mb4_0900_ai_ci};

type Rows = Result<Vec<Row>, Reported>;

pub(crate) fn init() {
    type Truncate = fn(&mut Thd) -> Result<(), Reported>;
    let table = |name, rows: fn(&mut Thd) -> Rows, truncate: Truncate| {
        let table = StateTable::readonly(rows);
        register(
            name,
            StateTable {
                truncate: Some(truncate),
                ..table
            },
        );
    };
    macro_rules! of_threads {
        ($name:literal, $row:ident, |$events:ident| $rows:expr, |$old:ident| $truncate:block) => {
            table(
                $name,
                |_| {
                    Ok(of_all_threads(|events| {
                        let $events = events;
                        $rows.map($row).collect()
                    }))
                },
                |_| {
                    for thread in threads() {
                        let $old = &mut *thread.events.lock();
                        $truncate
                    }
                    Ok(())
                },
            )
        };
    }
    macro_rules! long {
        ($name:literal, $row:ident, $all:expr) => {
            table(
                $name,
                |_| Ok($all.lock().iter().map($row).collect()),
                |_| {
                    $all.lock().clear();
                    Ok(())
                },
            )
        };
    }
    of_threads!("events_waits_current", wait, |e| e.current_waits(), |e| {
        e.forget_waits();
    });
    of_threads!("events_waits_history", wait, |e| e.waits_history.iter(), |e| {
        e.waits_history.clear();
    });
    long!("events_waits_history_long", wait, WAITS_LONG);
    of_threads!(
        "events_stages_current",
        stage,
        |e| e.current_stage().into_iter(),
        |_e| {}
    );
    of_threads!("events_stages_history", stage, |e| e.stages_history.iter(), |e| {
        e.stages_history.clear();
    });
    long!("events_stages_history_long", stage, STAGES_LONG);
    of_threads!(
        "events_statements_current",
        statement,
        |e| e.current_statements(),
        |e| {
            e.forget_statements();
        }
    );
    of_threads!(
        "events_statements_history",
        statement,
        |e| e.statements_history.iter(),
        |e| {
            e.statements_history.clear();
        }
    );
    long!("events_statements_history_long", statement, STATEMENTS_LONG);
    of_threads!(
        "events_transactions_current",
        transaction,
        |e| e.current_transaction().into_iter(),
        |e| {
            e.forget_transaction();
        }
    );
    of_threads!(
        "events_transactions_history",
        transaction,
        |e| e.transactions_history.iter(),
        |e| {
            e.transactions_history.clear();
        }
    );
    long!("events_transactions_history_long", transaction, TRANSACTIONS_LONG);
}

fn of_all_threads(rows: impl Fn(&ThreadEvents) -> Vec<Row>) -> Vec<Row> {
    threads()
        .iter()
        .flat_map(|thread| rows(&thread.events.lock()))
        .collect()
}

/// `normalizer->to_pico`
pub(crate) fn pico(nanoseconds: u64) -> Value {
    Value::Uint(nanoseconds.saturating_mul(1000))
}

fn or_null<T>(value: Option<T>, make: impl FnOnce(T) -> Value) -> Value {
    value.map_or(Value::Null, make)
}

/// A text in `utf8mb4`, the collation being known by its number
pub(crate) fn in_utf8mb4(bytes: &[u8], cs: u32) -> Vec<u8> {
    let cs: &'static CharsetInfo = find_by_id(cs).unwrap_or(my_charset_utf8mb4_0900_ai_ci);
    let mut out = SqlString::default();
    out.copy_converted(bytes, cs, my_charset_utf8mb4_0900_ai_ci);
    out.into_vec()
}

/// `format_sqltext`: a text that was cut ends with points.
pub(crate) fn sql_text(bytes: &[u8], is_cut: bool, cs: u32) -> Vec<u8> {
    let whole: &'static CharsetInfo = find_by_id(cs).unwrap_or(my_charset_utf8mb4_0900_ai_ci);
    let mut text = in_utf8mb4(&bytes[..whole.well_formed_len(bytes, usize::MAX).0], cs);
    let utf8 = my_charset_utf8mb4_0900_ai_ci;
    let chars = utf8.numchars(&text);
    if is_cut && chars > 3 {
        text.truncate(utf8.charpos(&text, chars - 3));
        text.extend(b"...");
    }
    text
}

/// DIGEST and DIGEST_TEXT
pub(crate) fn digest(digest: Option<&Arc<Digest>>) -> [Value; 2] {
    let Some(digest) = digest else {
        return [Value::Null, Value::Null];
    };
    let hash: String = sha2::Sha256::digest(&digest.tokens)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let cs: &'static CharsetInfo = find_by_id(digest.cs).unwrap_or(my_charset_utf8mb4_0900_ai_ci);
    let storage = SqlDigestStorage::from_bytes(digest.tokens.clone());
    [text(hash), text(storage.compute_digest_text(client_charset(cs)))]
}

fn event_type(event_type: EventType) -> &'static str {
    match event_type {
        EventType::Transaction => "TRANSACTION",
        EventType::Statement => "STATEMENT",
        EventType::Stage => "STAGE",
        EventType::Wait => "WAIT",
    }
}

/// THREAD_ID, EVENT_ID, END_EVENT_ID, EVENT_NAME
fn head(event: &Event) -> Row {
    vec![
        Value::Uint(event.thread_internal_id),
        Value::Uint(event.event_id),
        or_null(event.end_event_id, Value::Uint),
        text(event.class.name),
    ]
}

/// SOURCE, TIMER_START, TIMER_END, TIMER_WAIT: what runs still has taken the time until now.
fn times(event: &Event) -> [Value; 4] {
    let source = event.source;
    // Modules have the names of MySQL's files, but for this one.
    let file = source.file().rsplit('/').next().unwrap_or_default();
    let file = match file.trim_end_matches(".rs") {
        "table_psi" | "ha_table" => "handler",
        name => name,
    };
    let end = event.timer_end.or_else(|| event.end_event_id.is_none().then(timer));
    let end = end.filter(|_| event.timer_start.is_some());
    let wait = event.timer_start.zip(end).map(|(start, end)| end.saturating_sub(start));
    [
        text(format!("{file}.cc:{}", source.line())),
        or_null(event.timer_start, pico),
        or_null(end, pico),
        or_null(wait, pico),
    ]
}

/// NESTING_EVENT_ID, NESTING_EVENT_TYPE
fn nesting(event: &Event) -> [Value; 2] {
    [
        or_null(event.nesting, |n| Value::Uint(n.event_id)),
        or_null(event.nesting, |n| text(event_type(n.event_type))),
    ]
}

fn wait(wait: &WaitEvent) -> Row {
    let mut row = head(&wait.event);
    row.extend(times(&wait.event));
    let object = &wait.object;
    row.push(Value::Null);
    row.push(or_null(object.schema.as_ref(), text));
    row.push(or_null(object.name.as_ref(), text));
    row.push(or_null(object.index_name.as_ref(), |name| text(name.as_bytes())));
    row.push(or_null(object.object_type, text));
    row.push(Value::Uint(object.instance));
    row.extend(nesting(&wait.event));
    row.push(text(wait.operation));
    row.extend([or_null(wait.number_of_bytes, Value::Uint), Value::Null]);
    row
}

fn stage(stage: &StageEvent) -> Row {
    let mut row = head(&stage.event);
    row.extend(times(&stage.event));
    row.extend([
        or_null(stage.progress, |p| Value::Uint(p.0)),
        or_null(stage.progress, |p| Value::Uint(p.1)),
    ]);
    row.extend(nesting(&stage.event));
    row
}

/// ROWS_SENT to NO_GOOD_INDEX_USED
pub(crate) fn counters(c: &StatementCounters) -> [Value; 15] {
    [
        c.rows_sent,
        c.rows_examined,
        c.created_tmp_disk_tables,
        c.created_tmp_tables,
        c.select_full_join,
        c.select_full_range_join,
        c.select_range,
        c.select_range_check,
        c.select_scan,
        c.sort_merge_passes,
        c.sort_range,
        c.sort_rows,
        c.sort_scan,
        c.no_index_used,
        c.no_good_index_used,
    ]
    .map(Value::Uint)
}

fn statement(statement: &StatementEvent) -> Row {
    let mut row = head(&statement.event);
    row.extend(times(&statement.event));
    let outcome = &statement.outcome;
    row.push(pico(statement.counters.lock_time));
    let shown = statement.sql_text.as_deref().filter(|text| !text.is_empty());
    row.push(or_null(shown, |sql| {
        text(sql_text(sql, statement.is_text_cut, statement.sql_text_cs))
    }));
    row.extend(digest(statement.digest.as_ref()));
    row.push(or_null(statement.current_schema.as_ref(), text));
    let object = statement.object.as_ref();
    row.push(or_null(object, |o| text(o.object_type)));
    row.push(or_null(object, |o| text(&o.schema)));
    row.push(or_null(object, |o| text(&o.name)));
    row.push(Value::Null);
    row.push(Value::Uint(outcome.sql_errno.into()));
    row.push(or_null(outcome.sqlstate, text));
    row.push(or_null(outcome.message_text.as_ref(), text));
    row.extend([
        Value::Uint(outcome.errors),
        Value::Uint(outcome.warnings),
        Value::Uint(statement.counters.rows_affected),
    ]);
    row.extend(counters(&statement.counters));
    row.extend(nesting(&statement.event));
    row.push(Value::Uint(statement.nesting_level.into()));
    row.push(or_null(Some(statement.statement_id).filter(|&id| id != 0), Value::Uint));
    row.extend([
        pico(statement.cpu_time),
        Value::Uint(0),
        Value::Uint(0),
        text("PRIMARY"),
    ]);
    row
}

fn transaction(transaction: &TransactionEvent) -> Row {
    let mut row = head(&transaction.event);
    row.push(text(match transaction.state {
        TransactionState::Active => "ACTIVE",
        TransactionState::Committed => "COMMITTED",
        TransactionState::RolledBack => "ROLLED BACK",
    }));
    row.push(or_null(transaction.trx_id, Value::Uint));
    row.push(text(&transaction.gtid));
    let xid = transaction.xid.as_ref();
    // `xid_store`: what cannot be printed stands in hexadecimal digits.
    let part = |bytes: &[u8]| match bytes.iter().all(|b| (0x20..0x7F).contains(b)) {
        true => text(bytes),
        false => text(bytes.iter().fold(String::from("0x"), |s, b| s + &format!("{b:02X}"))),
    };
    row.push(or_null(xid, |xid| Value::Int(xid.0)));
    row.push(or_null(xid, |xid| part(&xid.1)));
    row.push(or_null(xid, |xid| part(&xid.2)));
    row.push(or_null(transaction.xa_state, text));
    row.extend(times(&transaction.event));
    row.push(text(if transaction.is_read_only {
        "READ ONLY"
    } else {
        "READ WRITE"
    }));
    row.push(text(transaction.isolation_level));
    row.push(text(if transaction.autocommit { "YES" } else { "NO" }));
    row.extend([
        Value::Uint(transaction.savepoint_count),
        Value::Uint(transaction.rollback_to_savepoint_count),
        Value::Uint(transaction.release_savepoint_count),
        Value::Null,
    ]);
    row.extend(nesting(&transaction.event));
    row
}
