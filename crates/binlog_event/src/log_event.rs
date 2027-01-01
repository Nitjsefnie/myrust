// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/log_event.cc (the constructors), sql/binlog_reader.cc (binlog_event_deserialize).

//! An event of any type, as it is read from a log.

use crate::binlog_event::*;
use crate::control_events::*;
use crate::gtid::GtidSet;
use crate::rows_event::*;
use crate::statement_events::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Query(QueryEvent),
    Stop,
    Rotate(RotateEvent),
    Intvar(IntvarEvent),
    Rand([u64; 2]),
    UserVar(UserVarEvent),
    FormatDescription(FormatDescriptionEvent),
    Xid(u64),
    BeginLoadQuery(AppendBlockEvent),
    AppendBlock(AppendBlockEvent),
    DeleteFile(u32),
    TableMap(TableMapEvent),
    Rows(RowsEvent),
    Incident(IncidentEvent),
    Heartbeat(HeartbeatEvent),
    RowsQuery(Vec<u8>),
    Gtid(GtidEvent),
    PreviousGtids(GtidSet),
    XaPrepare(XaPrepareEvent),
    TransactionPayload(TransactionPayloadEvent),
    /// One that this version does not know and may pass over, or one of group replication
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEvent {
    pub header: Header,
    pub body: Body,
}

impl LogEvent {
    /// `binlog_event_deserialize`: the bytes of a whole event. Its checksum, if the log has them, is not looked at.
    pub fn read(event: &[u8], fde: &FormatDescriptionEvent) -> EventResult<LogEvent> {
        use LogEventType::*;
        let mut r = Reader(event);
        let header = Header::read(&mut r)?;
        if header.data_written as usize != event.len() {
            return Err(EventError("Event length is not that of its header"));
        }
        let type_code = header.type_code;
        if type_code != FORMAT_DESCRIPTION_EVENT {
            let len = r.0.len().checked_sub(fde.checksum_alg.len());
            r.0 = &r.0[..len.ok_or(EventError("Event too small"))?];
        }
        r.bytes(usize::from(fde.common_header_len).saturating_sub(LOG_EVENT_HEADER_LEN))?;
        let r = &mut r;
        let body = match type_code {
            QUERY_EVENT | EXECUTE_LOAD_QUERY_EVENT => Body::Query(QueryEvent::read(r, type_code)?),
            STOP_EVENT => Body::Stop,
            ROTATE_EVENT => Body::Rotate(RotateEvent::read(r, fde)?),
            INTVAR_EVENT => Body::Intvar(IntvarEvent {
                type_: r.u8()?,
                val: r.u64()?,
            }),
            RAND_EVENT => Body::Rand([r.u64()?, r.u64()?]),
            USER_VAR_EVENT => Body::UserVar(UserVarEvent::read(r)?),
            FORMAT_DESCRIPTION_EVENT => Body::FormatDescription(FormatDescriptionEvent::read(r)?),
            XID_EVENT => Body::Xid(r.u64()?),
            BEGIN_LOAD_QUERY_EVENT | APPEND_BLOCK_EVENT => {
                let block = AppendBlockEvent {
                    file_id: r.u32()?,
                    block: r.rest().to_vec(),
                };
                match type_code {
                    APPEND_BLOCK_EVENT => Body::AppendBlock(block),
                    _ => Body::BeginLoadQuery(block),
                }
            }
            DELETE_FILE_EVENT => Body::DeleteFile(r.u32()?),
            TABLE_MAP_EVENT => Body::TableMap(TableMapEvent::read(r)?),
            WRITE_ROWS_EVENT | UPDATE_ROWS_EVENT | DELETE_ROWS_EVENT | PARTIAL_UPDATE_ROWS_EVENT => {
                Body::Rows(RowsEvent::read(r, type_code)?)
            }
            INCIDENT_EVENT => Body::Incident(IncidentEvent::read(r)?),
            HEARTBEAT_LOG_EVENT | HEARTBEAT_LOG_EVENT_V2 => Body::Heartbeat(HeartbeatEvent::read(r, type_code)?),
            ROWS_QUERY_LOG_EVENT => {
                r.bytes(1)?;
                Body::RowsQuery(r.rest().to_vec())
            }
            GTID_LOG_EVENT | ANONYMOUS_GTID_LOG_EVENT | GTID_TAGGED_LOG_EVENT => {
                Body::Gtid(GtidEvent::read(r, type_code)?)
            }
            PREVIOUS_GTIDS_LOG_EVENT => Body::PreviousGtids(read_previous_gtids(r)?),
            XA_PREPARE_LOG_EVENT => Body::XaPrepare(XaPrepareEvent::read(r)?),
            TRANSACTION_PAYLOAD_EVENT => Body::TransactionPayload(TransactionPayloadEvent::read(r)?),
            IGNORABLE_LOG_EVENT | TRANSACTION_CONTEXT_EVENT | VIEW_CHANGE_EVENT => Body::Other,
            OBSOLETE_WRITE_ROWS_EVENT_V1 | OBSOLETE_UPDATE_ROWS_EVENT_V1 | OBSOLETE_DELETE_ROWS_EVENT_V1 => {
                return Err(EventError("Rows event of an old version"));
            }
            UNKNOWN_EVENT if header.flags & LOG_EVENT_IGNORABLE_F != 0 => Body::Other,
            UNKNOWN_EVENT => return Err(EventError("Found invalid event in binary log")),
        };
        Ok(LogEvent { header, body })
    }
}

impl Body {
    /// Appends the body; [`write_event`] brings the header.
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Body::Query(e) => e.write_body(out),
            Body::Stop | Body::Other => {}
            Body::Rotate(e) => e.write_body(out),
            Body::Intvar(e) => e.write_body(out),
            Body::Rand(seeds) => seeds.iter().for_each(|n| out.extend(n.to_le_bytes())),
            Body::UserVar(e) => e.write_body(out),
            Body::FormatDescription(e) => e.write_body(out),
            Body::Xid(xid) => out.extend(xid.to_le_bytes()),
            Body::BeginLoadQuery(e) | Body::AppendBlock(e) => e.write_body(out),
            Body::DeleteFile(id) => out.extend(id.to_le_bytes()),
            Body::TableMap(e) => e.write_body(out),
            Body::Rows(e) => e.write_body(out),
            Body::Incident(e) => e.write_body(out),
            Body::Heartbeat(e) => e.write_body(out),
            Body::RowsQuery(text) => {
                // MySQL leaves the length at 0.
                out.push(0);
                out.extend_from_slice(text);
            }
            Body::Gtid(e) => e.write_body(out),
            Body::PreviousGtids(set) => set.encode(out, false),
            Body::XaPrepare(e) => e.write_body(out),
            Body::TransactionPayload(e) => e.write_body(out),
        }
    }
}
