// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (show_binlog_events), sql/log_event.cc (net_send, pack_info).

//! SHOW BINLOG EVENTS

use super::{append_identifier, empty_string};
use crate::rpl_source::{base_name, number};
use crate::sql_error::limits;
use crate::sql_parse::{Command, Params};
use ::auth::check_global_access;
use binlog::binlog::{END_POS, is_open, log_name_of, logs};
use binlog::binlog_reader::{BinlogFileReader, ReadError};
use binlog::payload::events_of;
use binlog_event::LOG_EVENT_SUPPRESS_USE_F;
use binlog_event::control_events::COMPRESSION_ZSTD;
use binlog_event::gtid::Gtid;
use binlog_event::log_event::{Body, LogEvent};
use binlog_event::rows_event::*;
use binlog_event::statement_events::{QueryEvent, UserVarEvent};
use binlog_event::{BIN_LOG_HEADER_SIZE, LogEventType};
use errors::ER_ERROR_WHEN_EXECUTING_COMMAND;
use handler::FieldType;
use mysys::dtoa::{GcvtArg, my_gcvt};
use parser::PtLimitClause;
use protocol::{SEND_EOF, SEND_NUM_ROWS, SendField};
use session::auth_acls::REPL_SLAVE_ACL;
use session::{GLOBAL, Reported, Thd};
use std::fmt::Write;
use strings::my_charset_bin;

/// The log whose events are shown: its files, the one that is written to and how far it may be read, and how a file is named
pub struct ShownLog<'a> {
    pub logs: Vec<String>,
    pub end: (String, u64),
    pub name_of: &'a dyn Fn(&str) -> String,
    pub statement: &'static str,
}

/// `mysql_show_binlog_events`
pub fn show_binlog_events(
    command: Command,
    name: Option<&[u8]>,
    pos: u64,
    limit: Option<Box<PtLimitClause>>,
) -> Result<(), Reported> {
    let log = is_open().then(|| ShownLog {
        logs: logs(),
        end: END_POS.get(),
        name_of: &log_name_of,
        statement: "SHOW BINLOG EVENTS",
    });
    show_events(command, log, name, pos, limit)
}

/// `show_binlog_events`
pub fn show_events(
    command: Command,
    log: Option<ShownLog>,
    name: Option<&[u8]>,
    pos: u64,
    limit: Option<Box<PtLimitClause>>,
) -> Result<(), Reported> {
    let Command {
        thd,
        protocol,
        param_list: list,
        params: values,
        ..
    } = command;
    check_global_access(thd, REPL_SLAVE_ACL)?;
    let (offset, end) = limits(thd, limit, Params { list, values })?;
    let (server_id, _) = number(b"Server_id");
    let columns = [
        empty_string(b"Log_name", 20),
        (
            SendField {
                length: 11,
                ..number(b"Pos").0
            },
            my_charset_bin,
        ),
        empty_string(b"Event_type", 20),
        (
            SendField {
                length: 10,
                field_type: FieldType::Long,
                ..server_id
            },
            my_charset_bin,
        ),
        (
            SendField {
                length: 11,
                ..number(b"End_log_pos").0
            },
            my_charset_bin,
        ),
        empty_string(b"Info", 20),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    let Some(log) = log else {
        thd.my_eof();
        return Ok(());
    };
    let failed =
        |thd: &mut Thd, why: &str| thd.my_error(ER_ERROR_WHEN_EXECUTING_COMMAND, &[log.statement.into(), why.into()]);
    let all = log.logs;
    let wanted = name.map(|n| (log.name_of)(&String::from_utf8_lossy(n)));
    let Some(name) = wanted.or_else(|| all.first().cloned()).filter(|n| all.contains(n)) else {
        return Err(failed(thd, "Could not find target log"));
    };
    let pos = pos.max(BIN_LOG_HEADER_SIZE);
    let (active, active_end) = log.end;
    let most = if active == name { active_end } else { u64::MAX };
    let open = || {
        let mut reader = BinlogFileReader::open(&name, GLOBAL.source_verify_checksum.get())?;
        if pos > BIN_LOG_HEADER_SIZE {
            // What the format is stands at the start. A place within an event is as good as the one behind it.
            while pos > reader.pos && reader.next_bytes()?.is_some() {}
        }
        Ok::<_, ReadError>(reader)
    };
    let mut reader = open().map_err(|e| failed(thd, &e.text()))?;
    let mut count = 0;
    while count < end && reader.pos < most {
        let (pos, event) = match reader.next_event() {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(e) => return Err(failed(thd, &e.text())),
        };
        // The events of a compressed transaction come behind it, at the same place.
        let inner = match &event.body {
            Body::TransactionPayload(payload) => {
                events_of(payload, event.header.log_pos).map_err(|e| failed(thd, &ReadError::InvalidEvent(e).text()))?
            }
            _ => Vec::new(),
        };
        for event in std::iter::once(event).chain(inner) {
            if count == end {
                break;
            }
            count += 1;
            if count <= offset {
                continue;
            }
            protocol.start_row();
            protocol.store_string(base_name(&name).as_bytes(), my_charset_bin);
            protocol.store_longlong(pos as i64, true, 0);
            let type_name = match event.header.type_code {
                LogEventType::GTID_TAGGED_LOG_EVENT => "Gtid",
                LogEventType::UNKNOWN_EVENT => "Unknown",
                type_code => type_code.name(),
            };
            protocol.store_string(type_name.as_bytes(), my_charset_bin);
            protocol.store_longlong(event.header.server_id.into(), true, 0);
            protocol.store_longlong(event.header.log_pos.into(), true, 0);
            let info = pack_info(thd, &event);
            protocol.store_string(&info, my_charset_bin);
            protocol.end_row(thd)?;
        }
    }
    thd.my_eof();
    Ok(())
}

fn gtid_text(gtid: Option<&Gtid>) -> String {
    match gtid {
        Some(gtid) => format!("SET @@SESSION.GTID_NEXT= '{gtid}'"),
        None => "SET @@SESSION.GTID_NEXT= 'ANONYMOUS'".into(),
    }
}

fn query_info(thd: &Thd, e: &QueryEvent, flags: u16) -> Vec<u8> {
    let mut out = Vec::new();
    if flags & LOG_EVENT_SUPPRESS_USE_F == 0 && !e.db.is_empty() {
        out.extend(b"use ");
        append_identifier(thd, &mut out, &e.db);
        out.extend(b"; ");
    }
    out.extend_from_slice(&e.query);
    if let Some(load) = &e.load {
        out.extend(format!(" ;file_id={}", load.file_id).as_bytes());
    } else if let Some(xid) = e.status.ddl_xid {
        out.extend(format!(" /* xid={xid} */").as_bytes());
    }
    out
}

/// `User_var_log_event::pack_info`
fn user_var_info(thd: &Thd, e: &UserVarEvent) -> Vec<u8> {
    let mut out = b"@".to_vec();
    append_identifier(thd, &mut out, &e.name);
    out.push(b'=');
    let Some(value) = &e.value else {
        out.extend(b"NULL");
        return out;
    };
    let eight = || value.val.first_chunk().copied().unwrap_or_default();
    match value.type_ {
        // REAL_RESULT, INT_RESULT, DECIMAL_RESULT
        1 => {
            let mut text = [0; 64];
            let (len, _) = my_gcvt(f64::from_le_bytes(eight()), GcvtArg::Double, 25, &mut text);
            out.extend(&text[..len]);
        }
        2 if value.unsigned => out.extend(u64::from_le_bytes(eight()).to_string().bytes()),
        2 => out.extend(i64::from_le_bytes(eight()).to_string().bytes()),
        4 => {
            if let [precision, scale, bin @ ..] = &value.val[..] {
                let mut decimal = mysys::my_decimal::MyDecimal::default();
                mysys::decimal::bin2decimal(bin, &mut decimal, (*precision).into(), (*scale).into(), false);
                out.extend(decimal.to_string().bytes());
            }
        }
        _ => match session::charset::CollationId(value.charset_number as u16).get() {
            None => out.extend(b"???"),
            Some(cs) => {
                out.extend(format!("_{} 0x", cs.csname).bytes());
                value.val.iter().for_each(|b| out.extend(format!("{b:02X}").bytes()));
                out.extend(format!(" COLLATE {}", cs.m_coll_name).bytes());
            }
        },
    }
    out
}

/// `pack_info` of each type
pub fn pack_info(thd: &Thd, event: &LogEvent) -> Vec<u8> {
    match &event.body {
        Body::Query(e) => query_info(thd, e, event.header.flags),
        Body::FormatDescription(e) => {
            format!("Server ver: {}, Binlog ver: {}", e.server_version, e.binlog_version).into_bytes()
        }
        Body::Rotate(e) => [&e.new_log_ident[..], format!(";pos={}", e.pos).as_bytes()].concat(),
        Body::Intvar(e) => format!("{}={}", e.var_type_name(), e.val as i64).into_bytes(),
        Body::Rand([a, b]) => format!("rand_seed1={a},rand_seed2={b}").into_bytes(),
        Body::Xid(xid) => format!("COMMIT /* xid={xid} */").into_bytes(),
        Body::XaPrepare(e) if e.one_phase => format!("XA COMMIT {} ONE PHASE", e.xid).into_bytes(),
        Body::XaPrepare(e) => format!("XA PREPARE {}", e.xid).into_bytes(),
        Body::UserVar(e) => user_var_info(thd, e),
        Body::BeginLoadQuery(e) | Body::AppendBlock(e) => {
            format!(";file_id={};block_len={}", e.file_id, e.block.len()).into_bytes()
        }
        Body::DeleteFile(id) => format!(";file_id={id}").into_bytes(),
        Body::Rows(e) => {
            let mut text = format!("table_id: {}", e.table_id);
            for (flag, name) in [
                (STMT_END_F, "STMT_END_F"),
                (NO_FOREIGN_KEY_CHECKS_F, "NO_FOREIGN_KEY_CHECKS_F"),
                (RELAXED_UNIQUE_CHECKS_F, "RELAXED_UNIQUE_CHECKS_F"),
                (USE_SQL_FOREIGN_KEY_F, "USE_SQL_FOREIGN_KEY_F"),
                (COMPLETE_ROWS_F, "COMPLETE_ROWS_F"),
            ] {
                if e.flags & flag != 0 {
                    let first = !text.contains("flags");
                    let _ = write!(text, "{}{name}", if first { " flags: " } else { " " });
                }
            }
            text.into_bytes()
        }
        Body::TableMap(e) => {
            let (db, table) = (String::from_utf8_lossy(&e.db), String::from_utf8_lossy(&e.table));
            format!("table_id: {} ({db}.{table})", e.table_id).into_bytes()
        }
        Body::Incident(e) if !e.message.is_empty() => format!("#{} ({})", e.incident, e.description()).into_bytes(),
        Body::Incident(e) => format!("#{} ({}): ", e.incident, e.description()).into_bytes(),
        Body::RowsQuery(text) => [b"# ", &text[..]].concat(),
        Body::Gtid(e) => gtid_text(e.gtid.as_ref()).into_bytes(),
        Body::PreviousGtids(set) => set.to_string().into_bytes(),
        Body::TransactionPayload(e) => {
            let name = if e.compression_type == COMPRESSION_ZSTD {
                "ZSTD"
            } else {
                "NONE"
            };
            format!("compression='{name}', decompressed_size={} bytes", e.uncompressed_size).into_bytes()
        }
        Body::Stop | Body::Heartbeat(_) => Vec::new(),
        Body::Other => b"# Unrecognized ignorable event".to_vec(),
    }
}
