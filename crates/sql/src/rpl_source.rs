// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_source.cc, sql/binlog.cc (purge_source_logs_to_file, purge_source_logs_before_date).

//! The statements about the binary log: RESET BINARY LOGS AND GTIDS, SHOW BINARY LOG STATUS, SHOW BINARY LOGS, PURGE BINARY LOGS.

use crate::sql_parse::Command;
use crate::sql_show::empty_string;
use ::auth::{check_any_global, check_global_access};
use binlog::binlog::*;
use binlog::rpl_filter::filters;
use binlog::rpl_gtid_state::{clear, gtid_state, read_gtid_executed_from_table};
use error_log::Logged;
use errors::*;
use handler::FieldType;
use protocol::{SEND_EOF, SEND_NUM_ROWS, SendField};
use session::auth_acls::{REPL_CLIENT_ACL, SUPER_ACL};
use session::mysqld_options::OPT;
use session::{GLOBAL, Reported, Severity, Thd};
use strings::{CharsetInfo, my_charset_bin};

/// `Item_return_int(name, 20, MYSQL_TYPE_LONGLONG)`
pub(crate) fn number(name: &[u8]) -> (SendField<'_>, &'static CharsetInfo) {
    let (field, _) = empty_string(name, 0);
    let field = SendField {
        length: 21,
        // NOT_NULL_FLAG, UNSIGNED_FLAG, BINARY_FLAG
        flags: 1 | 32 | 128,
        decimals: 0,
        field_type: FieldType::Longlong,
        ..field
    };
    (field, my_charset_bin)
}

/// What `mysqld_main` does for the GTIDs: `gtid_state->init`, `read_gtid_executed_from_table`.
pub fn init_gtid_state(initialize: bool) -> Result<(), Logged> {
    let uuid = GLOBAL.server_uuid.get();
    gtid_state()
        .init(uuid.as_deref().unwrap_or_default())
        .map_err(|_| Logged)?;
    if initialize {
        return Ok(());
    }
    read_gtid_executed_from_table().map_err(|_| Logged)?;
    if !GLOBAL.log_bin.get() {
        return Ok(());
    }
    open_at_start(log_names())
}

/// What the log knows of the transactions that a crash has interrupted, for
/// `InnobaseHton::dict_recover`
pub fn recover_log() {
    if GLOBAL.log_bin.get() {
        let _ = handler::COMMITTED_XIDS.set(recover(&log_names()));
    }
}

/// `ha_flush_logs`
pub fn ha_flush_logs(binlog_group_flush: bool) {
    for engine in handler::installed_engines() {
        let _ = engine.flush_logs(binlog_group_flush);
    }
}

/// What `init_server_components` makes of `--log-bin` and `--log-bin-index`, for the files and for the variables
fn log_names() -> Names {
    let text = |t: Option<session::Str>| t.map(|t| String::from_utf8_lossy(&t).into_owned());
    let given = match text(OPT.log_bin.get()) {
        None => "binlog".into(),
        Some(name) if name.is_empty() => text(GLOBAL.hostname.get()).unwrap_or_default() + "-bin",
        Some(name) => name,
    };
    // An extension is not part of the name.
    let dir_len = given.rfind('/').map_or(0, |i| i + 1);
    let base = match given[dir_len..].find('.') {
        Some(dot) => given[..dir_len + dot].to_owned(),
        None => given,
    };
    let relative = |name: &str| {
        if name.contains('/') {
            name.to_owned()
        } else {
            format!("./{name}")
        }
    };
    let index = text(OPT.log_bin_index.get()).filter(|n| !n.is_empty());
    let index = index.map_or(format!("{base}.index"), |n| match n.ends_with(".index") {
        true => n,
        false => format!("{n}.index"),
    });
    let data = text(GLOBAL.datadir.get()).unwrap_or_default();
    let absolute = |name: &str| match name.starts_with('/') {
        true => name.to_owned(),
        false => format!("{data}{}", name.trim_start_matches("./")),
    };
    GLOBAL
        .log_bin_basename
        .set(Some(absolute(&base).into_bytes().as_slice().into()));
    GLOBAL
        .log_bin_index
        .set(Some(absolute(&index).into_bytes().as_slice().into()));
    Names {
        base: relative(&base),
        index: relative(&index),
    }
}

/// `reset_binary_logs_and_gtids`
pub fn reset_binary_logs_and_gtids(thd: &mut Thd, number: Option<u64>) -> Result<(), Reported> {
    if !is_open() {
        return clear().map_err(|raised| thd.raise_all(raised));
    }
    let mut notes = Vec::new();
    let done = reset_logs(number, &mut notes);
    tell_notes(thd, notes);
    done.map_err(|raised| thd.raise_all(raised))
}

fn tell_notes(thd: &mut Thd, notes: Vec<PurgeNote>) {
    for note in notes {
        let level = Severity::Warning;
        match note {
            PurgeNote::Gone(name) => thd.push_warning(level, ER_LOG_PURGE_NO_FILE, &[(&name).into()]),
            PurgeNote::Active(name) => thd.push_warning(level, ER_WARN_PURGE_LOG_IS_ACTIVE, &[(&name).into()]),
            PurgeNote::InUse(name, readers, gone, wanted) => {
                let args = [(&name).into(), readers.into(), gone.into(), wanted.into()];
                thd.push_warning(level, ER_WARN_PURGE_LOG_IN_USE, &args);
            }
            PurgeNote::Failed(what, name) => {
                let text = format!(
                    "a problem with {what} {name}; consider examining correspondence of your binlog index file to the actual binlog files"
                );
                thd.push_warning_text(level, ER_BINLOG_PURGE_FATAL_ERR, text.into_bytes());
            }
        }
    }
}

/// `show_binary_log_status`
pub fn show_binary_log_status(command: Command) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    check_global_access(thd, SUPER_ACL | REPL_CLIENT_ACL)?;
    let gtid_set = gtid_state().executed_gtids.to_string();
    let columns = [
        empty_string(b"File", 512),
        number(b"Position"),
        empty_string(b"Binlog_Do_DB", 255),
        empty_string(b"Binlog_Ignore_DB", 255),
        empty_string(b"Executed_Gtid_Set", gtid_set.len() as u32),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    if let Some((name, pos)) = get_current_log() {
        let [wanted, ignored] = filters();
        protocol.start_row();
        protocol.store_string(base_name(&name).as_bytes(), my_charset_bin);
        protocol.store_longlong(pos as i64, true, 0);
        for text in [&wanted, &ignored, &gtid_set.into_bytes()] {
            protocol.store_string(text, my_charset_bin);
        }
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}

/// `show_binlogs`
pub fn show_binlogs(command: Command) -> Result<(), Reported> {
    check_global_access(command.thd, SUPER_ACL | REPL_CLIENT_ACL)?;
    let Command { thd, protocol, .. } = command;
    let Some((current, pos)) = get_current_log() else {
        return Err(thd.my_error(ER_NO_BINARY_LOGGING, &[]));
    };
    let columns = [
        empty_string(b"Log_name", 255),
        number(b"File_size"),
        empty_string(b"Encrypted", 3),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for name in logs() {
        let size = match name == current {
            true => pos,
            false => std::fs::metadata(&name).map_or(0, |m| m.len()),
        };
        protocol.start_row();
        protocol.store_string(base_name(&name).as_bytes(), my_charset_bin);
        protocol.store_longlong(size as i64, true, 0);
        protocol.store_string(b"No", my_charset_bin);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}

pub(crate) fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// What PURGE BINARY LOGS is given
pub enum Purge<'a> {
    To(&'a [u8]),
    /// Seconds since 1970
    Before(u64),
}

/// `purge_source_logs_to_file`, `purge_source_logs_before_date`, `purge_error_message`
pub fn purge_source_logs(thd: &mut Thd, purge: Purge) -> Result<(), Reported> {
    check_any_global(thd, SUPER_ACL, &["BINLOG_ADMIN"])?;
    if is_open() {
        let mut notes = Vec::new();
        let done = match purge {
            Purge::To(name) => purge_logs_to(&String::from_utf8_lossy(name), Some(&mut notes)),
            Purge::Before(time) => purge_logs_before_date(time, Some(&mut notes)).map(|()| true),
        };
        tell_notes(thd, notes);
        match done {
            Ok(true) => {}
            Ok(false) => return Err(thd.my_error(ER_UNKNOWN_TARGET_BINLOG, &[])),
            Err(_) => return Err(thd.my_error(ER_BINLOG_PURGE_FATAL_ERR, &[])),
        }
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}
