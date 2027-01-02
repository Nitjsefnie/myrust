// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_replica.cc (show_slave_status_metadata).

//! The columns of SHOW REPLICA STATUS.

use super::empty_string;
use handler::FieldType;
use protocol::SendField;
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

/// `show_slave_status_metadata`. `gtids`: how long the sets of GTIDs are, the retrieved ones and the executed ones.
pub fn show_slave_status_metadata(
    gtids: [u32; 2],
) -> impl ExactSizeIterator<Item = (SendField<'static>, &'static CharsetInfo)> {
    SLAVE_STATUS.iter().map(move |(name, length, kind)| {
        let length = match *name {
            "Retrieved_Gtid_Set" => gtids[0],
            "Executed_Gtid_Set" => gtids[1],
            _ => *length,
        };
        column(name, length, kind)
    })
}
