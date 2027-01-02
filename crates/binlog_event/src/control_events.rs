// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/binlog/event/control_events.h, control_events.cpp, sql/log_event.cc (the write functions).

//! The events that say something of the log or of a transaction, not of data.

use crate::gtid::{GNO_END, Gtid, GtidSet, Tsid, UUID_BYTE_LENGTH, Uuid};
use crate::*;

pub const ST_SERVER_VER_LEN: usize = 50;
const FN_REFLEN: usize = 512;

/// `Format_description_event`: the first event of a log
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatDescriptionEvent {
    pub binlog_version: u16,
    pub server_version: String,
    /// When the server started, if the log is the first since then; else 0
    pub created: u32,
    pub common_header_len: u8,
    pub post_header_len: Vec<u8>,
    pub checksum_alg: ChecksumAlg,
}

/// `server_event_header_length`, by the type less one
#[rustfmt::skip]
const POST_HEADER_LEN: [u8; LOG_EVENT_TYPES] = [
    0, 13, 0, 8, 0, 0, 0, 0, 4, 0, 4, 0, 0, 0, 99, 0, 4, 26, 8, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 10, 10, 10, 42, 42, 0, 18, 52, 0, 10, 40, 0, 0,
];

impl FormatDescriptionEvent {
    pub fn new(server_version: &str, checksum_alg: ChecksumAlg, created: u32) -> Self {
        FormatDescriptionEvent {
            binlog_version: 4,
            server_version: server_version.chars().take(ST_SERVER_VER_LEN - 1).collect(),
            created,
            common_header_len: LOG_EVENT_HEADER_LEN as u8,
            post_header_len: POST_HEADER_LEN.to_vec(),
            checksum_alg,
        }
    }

    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend(self.binlog_version.to_le_bytes());
        let mut version = self.server_version.clone().into_bytes();
        version.resize(ST_SERVER_VER_LEN, 0);
        out.extend(version);
        out.extend(self.created.to_le_bytes());
        out.push(self.common_header_len);
        out.extend_from_slice(&self.post_header_len);
        out.push(self.checksum_alg as u8);
    }

    /// The event always has a place for a checksum, whether others have one or not.
    pub fn read(r: &mut Reader) -> EventResult<Self> {
        let binlog_version = r.u16()?;
        let version = r.bytes(ST_SERVER_VER_LEN)?;
        let version = version.split(|c| *c == 0).next().unwrap_or_default();
        let server_version = String::from_utf8_lossy(version).into_owned();
        let created = r.u32()?;
        let common_header_len = r.u8()?;
        if usize::from(common_header_len) < LOG_EVENT_HEADER_LEN {
            return Err(EventError("Invalid Format_description common header length"));
        }
        let mut post_header_len = r.rest().to_vec();
        let mut numbers = server_version
            .split(|c: char| !c.is_ascii_digit())
            .map(|n| n.parse().unwrap_or(0));
        let mut next = || numbers.next().unwrap_or(0);
        let product: [u32; 3] = [next(), next(), next()];
        let mut checksum_alg = ChecksumAlg::Undef;
        if product >= [5, 6, 1] {
            post_header_len.truncate(post_header_len.len().saturating_sub(BINLOG_CHECKSUM_LEN));
            checksum_alg = post_header_len.pop().map_or(ChecksumAlg::Undef, ChecksumAlg::from_byte);
        }
        Ok(FormatDescriptionEvent {
            binlog_version,
            server_version,
            created,
            common_header_len,
            post_header_len,
            checksum_alg,
        })
    }

    fn post_header(&self, type_code: LogEventType) -> usize {
        let len = self.post_header_len.get(type_code as usize - 1);
        len.copied().unwrap_or_default().into()
    }
}

/// `Rotate_event`: the log goes on in that file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotateEvent {
    pub pos: u64,
    pub new_log_ident: Vec<u8>,
}

impl RotateEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend(self.pos.to_le_bytes());
        out.extend_from_slice(&self.new_log_ident);
    }

    pub fn read(r: &mut Reader, fde: &FormatDescriptionEvent) -> EventResult<Self> {
        let pos = match fde.post_header(LogEventType::ROTATE_EVENT) {
            0 => 4,
            _ => r.u64()?,
        };
        let name = r.rest();
        if name.is_empty() {
            return Err(EventError("Event is smaller than expected"));
        }
        Ok(RotateEvent {
            pos,
            new_log_ident: name[..name.len().min(FN_REFLEN - 1)].to_vec(),
        })
    }
}

/// `LOGICAL_TIMESTAMP_TYPECODE`
const LOGICAL_TIMESTAMP_TYPECODE: u8 = 2;
/// `FLAG_MAY_HAVE_SBR`
const FLAG_MAY_HAVE_SBR: u8 = 1;
pub const UNDEFINED_SERVER_VERSION: u32 = 999_999;
pub const UNDEFINED_COMMIT_TIMESTAMP: u64 = 1 << 55;

/// `Gtid_event`: before every transaction. Without a GTID it is an anonymous one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GtidEvent {
    pub gtid: Option<Gtid>,
    pub may_have_sbr_stmts: bool,
    pub last_committed: i64,
    pub sequence_number: i64,
    /// Microseconds since 1970
    pub original_commit_timestamp: u64,
    pub immediate_commit_timestamp: u64,
    /// With this event and the checksums of all
    pub transaction_length: u64,
    pub original_server_version: u32,
    pub immediate_server_version: u32,
    pub commit_group_ticket: Option<u64>,
}

impl GtidEvent {
    pub fn type_code(&self) -> LogEventType {
        match &self.gtid {
            None => LogEventType::ANONYMOUS_GTID_LOG_EVENT,
            Some(gtid) if gtid.tsid.is_tagged() => LogEventType::GTID_TAGGED_LOG_EVENT,
            Some(_) => LogEventType::GTID_LOG_EVENT,
        }
    }

    /// The bytes of the body but for the length of the transaction
    fn fixed_size(&self) -> usize {
        let original = self.original_commit_timestamp != self.immediate_commit_timestamp;
        let version = self.original_server_version != self.immediate_server_version;
        let ticket = self.commit_group_ticket.is_some();
        42 + 7 + if original { 7 } else { 0 } + 4 + if version { 4 } else { 0 } + if ticket { 8 } else { 0 }
    }

    /// `set_trx_length_by_cache_size`: the length of the transaction, whose number counts itself. `rest` is that of the other events with their checksums.
    pub fn set_transaction_length(&mut self, rest: u64, alg: ChecksumAlg) {
        if self.type_code() == LogEventType::GTID_TAGGED_LOG_EVENT {
            let base = rest + (LOG_EVENT_HEADER_LEN + alg.len()) as u64;
            self.transaction_length = base;
            loop {
                let mut body = Vec::new();
                crate::gtid_tagged::write_body(self, &mut body);
                let length = base + body.len() as u64;
                if length == self.transaction_length {
                    return;
                }
                self.transaction_length = length;
            }
        }
        let base = rest + (LOG_EVENT_HEADER_LEN + self.fixed_size() + alg.len()) as u64;
        // `net_length_size_including_self`
        let size = [1, 3, 4, 9].into_iter().find(|&n| packed_size(base + n as u64) <= n);
        self.transaction_length = base + size.expect("nine bytes hold any length") as u64;
    }

    pub fn write_body(&self, out: &mut Vec<u8>) {
        if self.type_code() == LogEventType::GTID_TAGGED_LOG_EVENT {
            return crate::gtid_tagged::write_body(self, out);
        }
        out.push(if self.may_have_sbr_stmts { FLAG_MAY_HAVE_SBR } else { 0 });
        let (uuid, gno) = self
            .gtid
            .as_ref()
            .map_or((Uuid::default(), 0), |g| (g.tsid.uuid, g.gno));
        out.extend(uuid.0);
        out.extend(gno.to_le_bytes());
        out.push(LOGICAL_TIMESTAMP_TYPECODE);
        out.extend(self.last_committed.to_le_bytes());
        out.extend(self.sequence_number.to_le_bytes());
        let (immediate, original) = (self.immediate_commit_timestamp, self.original_commit_timestamp);
        // The highest bit says that another time follows.
        let more = u64::from(immediate != original) << 55;
        out.extend(&(immediate | more).to_le_bytes()[..7]);
        if immediate != original {
            out.extend(&original.to_le_bytes()[..7]);
        }
        put_packed(out, self.transaction_length);
        let (immediate, original) = (self.immediate_server_version, self.original_server_version);
        let more = u32::from(immediate != original) << 31;
        out.extend((immediate | more).to_le_bytes());
        if immediate != original {
            out.extend(original.to_le_bytes());
        }
        if let Some(ticket) = self.commit_group_ticket {
            out.extend(ticket.to_le_bytes());
        }
    }

    pub fn read(r: &mut Reader, type_code: LogEventType) -> EventResult<Self> {
        if type_code == LogEventType::GTID_TAGGED_LOG_EVENT {
            return crate::gtid_tagged::read(r);
        }
        let flags = r.u8()?;
        let uuid = Uuid(r.bytes(UUID_BYTE_LENGTH)?.try_into().expect("so many were taken"));
        let gno = r.u64()? as i64;
        let has_gtid = type_code == LogEventType::GTID_LOG_EVENT;
        if has_gtid != (1..GNO_END).contains(&gno) {
            return Err(EventError("Invalid GNO"));
        }
        let tsid = Tsid {
            uuid,
            tag: String::new(),
        };
        let mut event = GtidEvent {
            gtid: has_gtid.then_some(Gtid { tsid, gno }),
            may_have_sbr_stmts: flags & FLAG_MAY_HAVE_SBR != 0,
            last_committed: 0,
            sequence_number: 0,
            original_commit_timestamp: 0,
            immediate_commit_timestamp: 0,
            transaction_length: 0,
            original_server_version: 0,
            immediate_server_version: 0,
            commit_group_ticket: None,
        };
        if r.is_empty() || r.u8()? != LOGICAL_TIMESTAMP_TYPECODE {
            return Ok(event);
        }
        event.last_committed = r.u64()? as i64;
        event.sequence_number = r.u64()? as i64;
        if r.0.len() < 7 {
            return Ok(event);
        }
        let time = r.uint(7)?;
        event.immediate_commit_timestamp = time & !(1 << 55);
        event.original_commit_timestamp = match time >> 55 {
            0 => time,
            _ => r.uint(7)?,
        };
        if !r.is_empty() {
            event.transaction_length = r.packed()?;
        }
        event.immediate_server_version = UNDEFINED_SERVER_VERSION;
        event.original_server_version = UNDEFINED_SERVER_VERSION;
        if r.0.len() >= 4 {
            let version = r.u32()?;
            event.immediate_server_version = version & !(1 << 31);
            event.original_server_version = match version >> 31 {
                0 => version,
                _ => r.u32()?,
            };
        }
        if r.0.len() >= 8 {
            event.commit_group_ticket = Some(r.u64()?);
        }
        Ok(event)
    }
}

/// `MYSQL_XID`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xid {
    pub format_id: i32,
    pub gtrid: Vec<u8>,
    pub bqual: Vec<u8>,
}

/// `XID::serialize`: `X'…',X'…',n`
impl std::fmt::Display for Xid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for part in [&self.gtrid, &self.bqual] {
            f.write_str("X'")?;
            part.iter().try_for_each(|b| write!(f, "{b:02x}"))?;
            f.write_str("',")?;
        }
        write!(f, "{}", self.format_id)
    }
}

/// `XA_prepare_event`, or with `one_phase` an XA COMMIT without it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XaPrepareEvent {
    pub one_phase: bool,
    pub xid: Xid,
}

impl XaPrepareEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.push(self.one_phase.into());
        out.extend(self.xid.format_id.to_le_bytes());
        out.extend((self.xid.gtrid.len() as u32).to_le_bytes());
        out.extend((self.xid.bqual.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.xid.gtrid);
        out.extend_from_slice(&self.xid.bqual);
    }

    pub fn read(r: &mut Reader) -> EventResult<Self> {
        let one_phase = r.u8()? != 0;
        let format_id = r.u32()? as i32;
        let (gtrid, bqual) = (r.u32()? as usize, r.u32()? as usize);
        if gtrid > 64 || bqual > 64 {
            return Err(EventError("Invalid XID information in XA Prepare"));
        }
        let xid = Xid {
            format_id,
            gtrid: r.bytes(gtrid)?.to_vec(),
            bqual: r.bytes(bqual)?.to_vec(),
        };
        Ok(XaPrepareEvent { one_phase, xid })
    }
}

/// `Incident_event`: something is missing in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncidentEvent {
    /// `INCIDENT_LOST_EVENTS` is 1
    pub incident: u16,
    pub message: Vec<u8>,
}

impl IncidentEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend(self.incident.to_le_bytes());
        let message = &self.message[..self.message.len().min(255)];
        out.push(message.len() as u8);
        out.extend_from_slice(message);
    }

    pub fn read(r: &mut Reader) -> EventResult<Self> {
        let incident = r.u16()?;
        if incident != 1 {
            return Err(EventError("Invalid incident number in INCIDENT"));
        }
        let len = r.u8()?;
        Ok(IncidentEvent {
            incident,
            message: r.bytes(len.into())?.to_vec(),
        })
    }

    /// `Incident_log_event::description`
    pub fn description(&self) -> &'static str {
        ["NOTHING", "LOST_EVENTS"][usize::from(self.incident.min(1))]
    }
}

/// `Heartbeat_event`, `Heartbeat_event_v2`: a source with nothing to send is there still.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeartbeatEvent {
    pub log_ident: Vec<u8>,
    /// The second version has it in the body, where it has eight bytes.
    pub log_pos: Option<u64>,
}

/// The fields of the codec: `OTW_HB_HEADER_END_MARK`, `OTW_HB_LOG_FILENAME_FIELD`, `OTW_HB_LOG_POSITION_FIELD`
const HB_FILENAME: u64 = 1;
const HB_POSITION: u64 = 2;

impl HeartbeatEvent {
    pub fn type_code(&self) -> LogEventType {
        match self.log_pos {
            None => LogEventType::HEARTBEAT_LOG_EVENT,
            Some(_) => LogEventType::HEARTBEAT_LOG_EVENT_V2,
        }
    }

    pub fn write_body(&self, out: &mut Vec<u8>) {
        let Some(log_pos) = self.log_pos else {
            return out.extend_from_slice(&self.log_ident);
        };
        put_packed(out, HB_FILENAME);
        put_packed(out, self.log_ident.len() as u64);
        out.extend_from_slice(&self.log_ident);
        put_packed(out, HB_POSITION);
        put_packed(out, packed_size(log_pos) as u64);
        put_packed(out, log_pos);
        out.push(0);
    }

    pub fn read(r: &mut Reader, type_code: LogEventType) -> EventResult<Self> {
        let mut event = HeartbeatEvent {
            log_ident: Vec::new(),
            log_pos: None,
        };
        if type_code == LogEventType::HEARTBEAT_LOG_EVENT {
            let name = r.rest();
            if name.is_empty() {
                return Err(EventError("Event is smaller than expected"));
            }
            event.log_ident = name[..name.len().min(FN_REFLEN - 1)].to_vec();
            return Ok(event);
        }
        event.log_pos = Some(0);
        while !r.is_empty() {
            let field = r.packed()?;
            if field == 0 {
                break;
            }
            let len = r.packed()? as usize;
            let mut value = Reader(r.bytes(len)?);
            match field {
                HB_FILENAME => event.log_ident = value.rest().to_vec(),
                HB_POSITION => event.log_pos = Some(value.packed()?),
                _ => {}
            }
        }
        Ok(event)
    }
}

/// `Transaction_payload_event`: a transaction's events, compressed
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionPayloadEvent {
    /// `ZSTD` is 0, `NONE` 255
    pub compression_type: u64,
    pub uncompressed_size: u64,
    pub payload: Vec<u8>,
}

pub const COMPRESSION_ZSTD: u64 = 0;
pub const COMPRESSION_NONE: u64 = 255;

impl TransactionPayloadEvent {
    // `OTW_PAYLOAD_SIZE_FIELD`, `OTW_PAYLOAD_COMPRESSION_TYPE_FIELD`, `OTW_PAYLOAD_UNCOMPRESSED_SIZE_FIELD`
    pub fn write_body(&self, out: &mut Vec<u8>) {
        let mut field = |n: u64, value: u64| {
            put_packed(out, n);
            put_packed(out, packed_size(value) as u64);
            put_packed(out, value);
        };
        field(2, self.compression_type);
        if self.compression_type != COMPRESSION_NONE {
            field(3, self.uncompressed_size);
        }
        field(1, self.payload.len() as u64);
        out.push(0);
        out.extend_from_slice(&self.payload);
    }

    pub fn read(r: &mut Reader) -> EventResult<Self> {
        let (mut compression_type, mut uncompressed_size, mut size) = (COMPRESSION_NONE, 0, 0);
        loop {
            let field = r.packed()?;
            if field == 0 {
                break;
            }
            let len = r.packed()? as usize;
            let value = Reader(r.bytes(len)?).packed()?;
            match field {
                1 => size = value,
                2 => compression_type = value,
                3 => uncompressed_size = value,
                _ => {}
            }
        }
        Ok(TransactionPayloadEvent {
            compression_type,
            uncompressed_size,
            payload: r.bytes(size as usize)?.to_vec(),
        })
    }
}

/// `Previous_gtids_event`
pub fn read_previous_gtids(r: &mut Reader) -> EventResult<GtidSet> {
    let mut bytes = r.rest();
    let set = GtidSet::decode(&mut bytes);
    let set = set.ok().filter(|_| bytes.is_empty());
    set.ok_or(EventError("Invalid Previous_gtids information"))
}
