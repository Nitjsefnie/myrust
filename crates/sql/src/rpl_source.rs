// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_source.cc, sql/binlog.cc (purge_source_logs_to_file, purge_source_logs_before_date).

//! The statements about the binary log: RESET BINARY LOGS AND GTIDS, SHOW BINARY LOG STATUS, SHOW BINARY LOGS, PURGE BINARY LOGS.

use crate::sql_parse::Command;
use crate::sql_show::empty_string;
use ::auth::{check_any_global, check_global_access};
use binlog::rpl_gtid_state::{clear, gtid_state, read_gtid_executed_from_table};
use error_log::Logged;
use errors::*;
use handler::FieldType;
use protocol::{SEND_EOF, SEND_NUM_ROWS, SendField};
use session::auth_acls::{REPL_CLIENT_ACL, SUPER_ACL};
use session::{GLOBAL, Reported, Thd};
use strings::{CharsetInfo, my_charset_bin};

/// `Item_return_int(name, 20, MYSQL_TYPE_LONGLONG)`
fn number(name: &[u8]) -> (SendField<'_>, &'static CharsetInfo) {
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
    read_gtid_executed_from_table().map_err(|_| Logged)
}

/// `reset_binary_logs_and_gtids`
pub fn reset_binary_logs_and_gtids(_: &mut Thd) -> Result<(), Reported> {
    clear();
    Ok(())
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
    thd.my_eof();
    Ok(())
}

/// `show_binlogs`
pub fn show_binlogs(command: Command) -> Result<(), Reported> {
    check_global_access(command.thd, SUPER_ACL | REPL_CLIENT_ACL)?;
    Err(command.thd.my_error(ER_NO_BINARY_LOGGING, &[]))
}

/// PURGE BINARY LOGS, without a log to purge
pub fn purge_source_logs(thd: &mut Thd) -> Result<(), Reported> {
    check_any_global(thd, SUPER_ACL, &["BINLOG_ADMIN"])?;
    thd.my_ok(0, 0, b"");
    Ok(())
}
