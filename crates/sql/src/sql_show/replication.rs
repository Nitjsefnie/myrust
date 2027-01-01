// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_replica.cc (show_slave_status, show_slave_status_metadata, start_slave_cmd, stop_slave_cmd),
// sql/rpl_source.cc (show_replicas).

//! SHOW REPLICA STATUS, SHOW REPLICAS, START REPLICA and STOP REPLICA: there is no replication yet, so no channel has a source and no
//! replica is registered.

use super::empty_string;
use crate::global_read_lock::is_acquired;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sql_parse::Command;
use ::auth::{check_any_global, check_global_access};
use errors::*;
use handler::FieldType;
use parser::{REPLICA_SQL, StartReplica};
use protocol::SendField;
use session::auth_acls::{REPL_CLIENT_ACL, SUPER_ACL};
use session::mysqld_options::OPT;
use session::{Reported, Severity, Thd};
use strings::{CharsetInfo, my_charset_bin};

enum Kind {
    Text,
    Long,
    Longlong,
}
use Kind::*;

#[rustfmt::skip]
const SLAVE_STATUS: [(&str, u32, Kind); 60] = [
    ("Replica_IO_State", 14, Text),
    ("Source_Host", 256, Text),
    ("Source_User", 97, Text),
    ("Source_Port", 7, Long),
    ("Connect_Retry", 10, Long),
    ("Source_Log_File", 512, Text),
    ("Read_Source_Log_Pos", 10, Longlong),
    ("Relay_Log_File", 512, Text),
    ("Relay_Log_Pos", 10, Longlong),
    ("Relay_Source_Log_File", 512, Text),
    ("Replica_IO_Running", 3, Text),
    ("Replica_SQL_Running", 3, Text),
    ("Replicate_Do_DB", 20, Text),
    ("Replicate_Ignore_DB", 20, Text),
    ("Replicate_Do_Table", 20, Text),
    ("Replicate_Ignore_Table", 23, Text),
    ("Replicate_Wild_Do_Table", 24, Text),
    ("Replicate_Wild_Ignore_Table", 28, Text),
    ("Last_Errno", 4, Long),
    ("Last_Error", 20, Text),
    ("Skip_Counter", 10, Long),
    ("Exec_Source_Log_Pos", 10, Longlong),
    ("Relay_Log_Space", 10, Longlong),
    ("Until_Condition", 6, Text),
    ("Until_Log_File", 512, Text),
    ("Until_Log_Pos", 10, Longlong),
    ("Source_SSL_Allowed", 7, Text),
    ("Source_SSL_CA_File", 512, Text),
    ("Source_SSL_CA_Path", 512, Text),
    ("Source_SSL_Cert", 512, Text),
    ("Source_SSL_Cipher", 512, Text),
    ("Source_SSL_Key", 512, Text),
    ("Seconds_Behind_Source", 10, Longlong),
    ("Source_SSL_Verify_Server_Cert", 3, Text),
    ("Last_IO_Errno", 4, Long),
    ("Last_IO_Error", 20, Text),
    ("Last_SQL_Errno", 4, Long),
    ("Last_SQL_Error", 20, Text),
    ("Replicate_Ignore_Server_Ids", 512, Text),
    ("Source_Server_Id", 8, Long),
    ("Source_UUID", 36, Text),
    ("Source_Info_File", 1024, Text),
    ("SQL_Delay", 10, Long),
    ("SQL_Remaining_Delay", 8, Long),
    ("Replica_SQL_Running_State", 20, Text),
    ("Source_Retry_Count", 10, Longlong),
    ("Source_Bind", 256, Text),
    ("Last_IO_Error_Timestamp", 20, Text),
    ("Last_SQL_Error_Timestamp", 20, Text),
    ("Source_SSL_Crl", 512, Text),
    ("Source_SSL_Crlpath", 512, Text),
    ("Retrieved_Gtid_Set", 0, Text),
    ("Executed_Gtid_Set", 0, Text),
    ("Auto_Position", 8, Long),
    ("Replicate_Rewrite_DB", 24, Text),
    ("Channel_Name", 64, Text),
    ("Source_TLS_Version", 512, Text),
    ("Source_public_key_path", 512, Text),
    ("Get_Source_public_key", 8, Long),
    ("Network_Namespace", 193, Text),
];

fn column(name: &'static str, length: u32, kind: &Kind) -> (SendField<'static>, &'static CharsetInfo) {
    let (field, cs) = empty_string(name.as_bytes(), length);
    let field_type = match kind {
        Text => return (field, cs),
        Long => FieldType::Long,
        Longlong => FieldType::Longlong,
    };
    // NOT_NULL_FLAG, UNSIGNED_FLAG, BINARY_FLAG
    let number = SendField {
        length: length + 1,
        flags: 1 | 32 | 128,
        decimals: 0,
        field_type,
        ..field
    };
    (number, my_charset_bin)
}

/// `show_slave_status_cmd`
pub fn show_replica_status(command: Command, channel: Option<&[u8]>) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    check_global_access(thd, SUPER_ACL | REPL_CLIENT_ACL)?;
    check_channel(thd, channel)?;
    let columns = SLAVE_STATUS
        .iter()
        .map(|(name, length, kind)| column(name, *length, kind));
    protocol.send_result_metadata(thd, columns, protocol::SEND_NUM_ROWS | protocol::SEND_EOF)?;
    thd.my_eof();
    Ok(())
}

/// The channel without a name is always there, and no other one.
fn check_channel(thd: &mut Thd, channel: Option<&[u8]>) -> Result<(), Reported> {
    match channel.filter(|name| !name.is_empty()) {
        Some(name) => Err(thd.my_error(ER_REPLICA_CHANNEL_DOES_NOT_EXIST, &[name.into()])),
        None => Ok(()),
    }
}

/// `show_replicas`
pub fn show_replicas(command: Command) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let mut columns = vec![column("Server_Id", 10, &Long), column("Host", 255, &Text)];
    if OPT.show_replica_auth_info.get() {
        columns.extend([column("User", 32, &Text), column("Password", 20, &Text)]);
    }
    let rest = [("Port", 7, Long), ("Source_Id", 10, Long), ("Replica_UUID", 36, Text)];
    columns.extend(rest.iter().map(|(name, length, kind)| column(name, *length, kind)));
    protocol.send_result_metadata(thd, columns.into_iter(), protocol::SEND_NUM_ROWS | protocol::SEND_EOF)?;
    thd.my_eof();
    Ok(())
}

fn check_replica_admin(thd: &mut Thd) -> Result<(), Reported> {
    check_any_global(thd, SUPER_ACL, &["REPLICATION_SLAVE_ADMIN"])
}

/// `start_slave_cmd`: the thread that reads from a source has none.
pub fn start_replica(thd: &mut Thd, start: &StartReplica) -> Result<(), Reported> {
    check_channel(thd, start.opt_channel_name.as_ref().map(|name| &name[..]))?;
    check_replica_admin(thd)?;
    if start.thread_options == REPLICA_SQL {
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["START REPLICA SQL_THREAD".into()]));
    }
    Err(thd.my_error(ER_BAD_REPLICA, &[]))
}

/// `stop_slave_cmd`: no thread runs.
pub fn stop_replica(thd: &mut Thd, thread_options: u32, channel: Option<&[u8]>) -> Result<(), Reported> {
    if thd.under_lock_tables || is_acquired(thd) {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
    }
    if thread_options == 0 || thread_options & REPLICA_SQL != 0 {
        let (ix, statement) = (MdlType::IntentionExclusive, MdlDuration::Statement);
        let request = MdlRequest::new(Namespace::BackupLock, "", "", ix, statement);
        MdlContext::acquire_lock(thd, &request)
            .map_err(|_| thd.my_error(ER_RPL_CANT_STOP_REPLICA_WHILE_LOCKED_BACKUP, &[]))?;
    }
    check_channel(thd, channel)?;
    check_replica_admin(thd)?;
    let name = channel.unwrap_or_default();
    thd.push_warning(Severity::Note, ER_REPLICA_CHANNEL_WAS_NOT_RUNNING, &[name.into()]);
    thd.my_ok(0, 0, b"");
    Ok(())
}
