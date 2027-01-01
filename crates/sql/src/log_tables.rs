// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/log.cc (Log_to_csv_event_handler), sql/sql_base.cc (open_log_table, close_log_table).

//! `mysql.general_log` and `mysql.slow_log`: a row for what the session does, beside the tables that its statement has open.

use crate::auth::{put_field, put_number};
use crate::locked_tables::{LockedTables, close_locked_tables, open_and_lock_log_table};
use crate::mdl::MdlContext;
use crate::query_logger::SlowEntry;
use crate::sql_base::LogTable;
use crate::table::TableName;
use error_log::{ERROR_LEVEL, log_err};
use errors::*;
use handler::{HaExtra, Table};
use mysys::my_temporal::TimeVal;
use mysys::my_time::MyTimeval;
use session::query_options::OPTION_BIN_LOG;
use session::{GLOBAL, InternalErrorHandler, KilledState, SqlCondition, Thd};
use std::cell::RefCell;
use std::rc::Rc;

/// The columns that each has to have, in this order; more may follow.
const GENERAL_LOG: [(&str, &str); 6] = [
    ("event_time", "timestamp(6)"),
    ("user_host", "mediumtext"),
    ("thread_id", "bigint unsigned"),
    ("server_id", "int unsigned"),
    ("command_type", "varchar(64)"),
    ("argument", "mediumblob"),
];
const SLOW_LOG: [(&str, &str); 12] = [
    ("start_time", "timestamp(6)"),
    ("user_host", "mediumtext"),
    ("query_time", "time(6)"),
    ("lock_time", "time(6)"),
    ("rows_sent", "int"),
    ("rows_examined", "int"),
    ("db", "varchar(512)"),
    ("last_insert_id", "int"),
    ("insert_id", "int"),
    ("server_id", "int unsigned"),
    ("sql_text", "mediumblob"),
    ("thread_id", "bigint unsigned"),
];
/// `TIME_MAX_VALUE_SECONDS`
const MAX_TIME: u64 = 838 * 3600 + 59 * 60 + 59;

/// `Silence_log_table_errors`: the session hears of nothing, the error log of the last message.
struct SilenceLogTableErrors(Rc<RefCell<String>>);

impl InternalErrorHandler for SilenceLogTableErrors {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        *self.0.borrow_mut() = String::from_utf8_lossy(&condition.message_text).into_owned();
        true
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

impl LogTable {
    fn table_name(self) -> TableName {
        TableName {
            db: "mysql".into(),
            table_name: match self {
                LogTable::General => "general_log".into(),
                LogTable::Slow => "slow_log".into(),
            },
        }
    }
}

/// `log_table_intact.check`
fn is_intact(table: &Table, expected: &[(&str, &str)]) -> bool {
    let (share, count) = (&table.share, table.share.fields.len());
    if count < expected.len() {
        let code = ER_SERVER_COL_COUNT_DOESNT_MATCH_CORRUPTED_V2;
        log_err!(
            ERROR_LEVEL,
            code,
            &share.db[..],
            &share.table_name[..],
            expected.len() as u32,
            count as u32
        );
        return false;
    }
    let type_of = |field: &handler::Field| {
        let mut text = strings::SqlString::default();
        field.sql_type(&mut text);
        String::from_utf8_lossy(text.as_bytes()).into_owned()
    };
    let differs = |(field, (name, type_)): (&handler::Field, &(&str, &str))| {
        field.field_name != *name || !type_of(field).starts_with(type_)
    };
    let Some(place) = share.fields.iter().zip(expected).position(differs) else {
        return true;
    };
    let (field, (name, type_)) = (&share.fields[place], expected[place]);
    let text = format!(
        "Incorrect definition of table {}.{}: expected column '{name}' at position {place} to have type {type_}, found type {}.",
        share.db,
        share.table_name,
        type_of(field)
    );
    let text = match field.field_name == name {
        true => text,
        false => format!(
            "Incorrect definition of table {}.{}: expected column '{name}' at position {place}, found '{}'.",
            share.db, share.table_name, field.field_name
        ),
    };
    error_log::log_text(ERROR_LEVEL, ER_SERVER_TABLE_CHECK_FAILED, "Server", text.into_bytes());
    false
}

/// `open_log_table` to `close_log_table`. What the session's statement and transaction keep is as before.
fn with_log_table(thd: &mut Thd, log: LogTable, work: impl FnOnce(&mut Thd, &mut LockedTables) -> bool) -> bool {
    let savepoint = MdlContext::mdl_savepoint(thd);
    let cannot_rollback = thd.cannot_safely_rollback_stmt;
    let option_bits = thd.variables.option_bits;
    thd.variables.option_bits &= !OPTION_BIN_LOG;
    let done = match open_and_lock_log_table(thd, &log.table_name()) {
        Ok(mut table) => {
            let done = work(thd, &mut table);
            close_locked_tables(thd, table);
            done
        }
        Err(_) => false,
    };
    MdlContext::rollback_to_savepoint(thd, savepoint);
    thd.variables.option_bits = option_bits;
    thd.cannot_safely_rollback_stmt = cannot_rollback;
    done
}

/// Writes one row; `Err` is what the error log is told.
fn write_row(
    thd: &mut Thd,
    log: LogTable,
    expected: &[(&str, &str)],
    fill: impl FnOnce(&mut Thd, &mut Table),
) -> Result<(), String> {
    let message = Rc::new(RefCell::new(String::new()));
    thd.push_internal_handler(Box::new(SilenceLogTableErrors(message.clone())));
    let done = with_log_table(thd, log, |thd, tables| {
        let table = &mut tables[0];
        if !is_intact(table, expected) {
            return false;
        }
        let _ = table.file.extra(HaExtra::MarkAsLogTable);
        table.restore_default_values();
        fill(thd, table);
        let done = match table.ha_write_row(thd) {
            Ok(()) => true,
            Err(e) => {
                let _ = table.print_error(thd, e);
                false
            }
        };
        table.ha_release_auto_increment();
        done
    });
    thd.pop_internal_handler();
    if done || thd.shared.killed() != KilledState::NotKilled {
        return Ok(());
    }
    Err(message.take())
}

fn put_time(thd: &mut Thd, table: &mut Table, field: usize, micros: u64) {
    let tm = MyTimeval {
        tv_sec: (micros / 1_000_000) as i64,
        tv_usec: (micros % 1_000_000) as i64,
    };
    table.share.fields[field].store_timestamp(thd, &mut table.record[0], &tm);
}

/// A text of the client
fn put_text(thd: &mut Thd, table: &mut Table, field: usize, text: &[u8]) {
    let client = thd
        .variables
        .character_set_client
        .get()
        .unwrap_or(strings::my_charset_bin);
    let _ = table.share.fields[field].store_str(thd, &mut table.record[0], text, client);
}

/// `log_general`
pub fn log_general(thd: &mut Thd, now: u64, user_host: &[u8], command: &str, text: &[u8]) {
    let id = thd.shared.thread_id;
    let done = write_row(thd, LogTable::General, &GENERAL_LOG, |thd, table| {
        put_time(thd, table, 0, now);
        put_text(thd, table, 1, user_host);
        put_number(thd, table, 2, Some(id.into()));
        put_number(thd, table, 3, Some(GLOBAL.server_id.get()));
        put_field(thd, table, 4, command.as_bytes());
        put_text(thd, table, 5, text);
    });
    if let Err(message) = done {
        log_err!(ERROR_LEVEL, ER_LOG_CANNOT_WRITE, "mysql.general_log", &message);
    }
}

/// `log_slow`
pub fn log_slow(thd: &mut Thd, entry: &SlowEntry) {
    let id = thd.shared.thread_id;
    let done = write_row(thd, LogTable::Slow, &SLOW_LOG, |thd, table| {
        put_time(thd, table, 0, entry.now);
        put_text(thd, table, 1, entry.user_host);
        for (field, micros) in [(2, entry.query_time), (3, entry.lock_time)] {
            let micros = micros.min(MAX_TIME * 1_000_000);
            let (seconds, rest) = ((micros / 1_000_000) as u32, (micros % 1_000_000) as u32);
            let time = TimeVal::new(false, seconds / 3600, seconds / 60 % 60, seconds % 60, rest);
            let _ = table.share.fields[field].store_time(thd, &mut table.record[0], time, 0);
        }
        put_number(thd, table, 4, Some(entry.rows_sent));
        put_number(thd, table, 5, Some(entry.rows_examined));
        if let Some(db) = thd.db().cloned() {
            put_text(thd, table, 6, &db);
        }
        put_number(thd, table, 9, Some(GLOBAL.server_id.get()));
        put_text(thd, table, 10, entry.text);
        put_number(thd, table, 11, Some(id.into()));
    });
    if let Err(message) = done {
        // MySQL says which step failed, too; the message tells.
        log_err!(
            ERROR_LEVEL,
            ER_LOG_CANNOT_WRITE_EXTENDED,
            "mysql.slow_log",
            &message,
            "write slow table failed"
        );
    }
}

/// `activate_log`: whether the table can be opened. Its error is the statement's.
pub fn activate(thd: &mut Thd, log: LogTable) -> bool {
    with_log_table(thd, log, |_, _| true)
}
