// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/binlog/event/binlog_event.h, binlog_event.cpp, binary_log_funcs.cpp, event_reader.cpp.

//! What all events have: a header, a body of their type, and a checksum.

pub mod control_events;
pub mod gtid;
pub mod gtid_strconv;
mod gtid_tagged;
pub mod log_event;
pub mod rows_event;
pub mod statement_events;

use mysys::my_checksum;
use std::fmt;

/// The first bytes of a log file
pub const BINLOG_MAGIC: &[u8; 4] = b"\xfebin";
pub const BIN_LOG_HEADER_SIZE: u64 = 4;
pub const LOG_EVENT_HEADER_LEN: usize = 19;
pub const BINLOG_CHECKSUM_LEN: usize = 4;
pub const EVENT_TYPE_OFFSET: usize = 4;
pub const SERVER_ID_OFFSET: usize = 5;
pub const EVENT_LEN_OFFSET: usize = 9;
pub const LOG_POS_OFFSET: usize = 13;
pub const FLAGS_OFFSET: usize = 17;

/// `LOG_EVENT_…_F`: the flags of the header
pub const LOG_EVENT_BINLOG_IN_USE_F: u16 = 0x1;
pub const LOG_EVENT_THREAD_SPECIFIC_F: u16 = 0x4;
pub const LOG_EVENT_SUPPRESS_USE_F: u16 = 0x8;
pub const LOG_EVENT_ARTIFICIAL_F: u16 = 0x20;
pub const LOG_EVENT_RELAY_LOG_F: u16 = 0x40;
pub const LOG_EVENT_IGNORABLE_F: u16 = 0x80;
pub const LOG_EVENT_NO_FILTER_F: u16 = 0x100;
pub const LOG_EVENT_MTS_ISOLATE_F: u16 = 0x200;

/// `enum_binlog_checksum_alg`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChecksumAlg {
    Off = 0,
    Crc32 = 1,
    /// The version that wrote it knew no checksums.
    Undef = 255,
}

impl ChecksumAlg {
    pub fn from_byte(byte: u8) -> ChecksumAlg {
        match byte {
            0 => ChecksumAlg::Off,
            1 => ChecksumAlg::Crc32,
            _ => ChecksumAlg::Undef,
        }
    }

    pub fn len(self) -> usize {
        if self == ChecksumAlg::Crc32 {
            BINLOG_CHECKSUM_LEN
        } else {
            0
        }
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

macro_rules! event_types {
    ($($name:ident = $n:literal $text:literal,)*) => {
        /// `Log_event_type`
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        #[allow(non_camel_case_types)]
        pub enum LogEventType { $($name = $n,)* }
        impl LogEventType {
            pub fn from_byte(byte: u8) -> LogEventType {
                match byte { $($n => LogEventType::$name,)* _ => LogEventType::UNKNOWN_EVENT }
            }
            /// `get_event_type_as_string`
            pub fn name(self) -> &'static str {
                match self { $(LogEventType::$name => $text,)* }
            }
        }
    };
}

event_types! {
    UNKNOWN_EVENT = 0 "Unknown",
    QUERY_EVENT = 2 "Query",
    STOP_EVENT = 3 "Stop",
    ROTATE_EVENT = 4 "Rotate",
    INTVAR_EVENT = 5 "Intvar",
    APPEND_BLOCK_EVENT = 9 "Append_block",
    DELETE_FILE_EVENT = 11 "Delete_file",
    RAND_EVENT = 13 "RAND",
    USER_VAR_EVENT = 14 "User var",
    FORMAT_DESCRIPTION_EVENT = 15 "Format_desc",
    XID_EVENT = 16 "Xid",
    BEGIN_LOAD_QUERY_EVENT = 17 "Begin_load_query",
    EXECUTE_LOAD_QUERY_EVENT = 18 "Execute_load_query",
    TABLE_MAP_EVENT = 19 "Table_map",
    OBSOLETE_WRITE_ROWS_EVENT_V1 = 23 "Write_rows_v1",
    OBSOLETE_UPDATE_ROWS_EVENT_V1 = 24 "Update_rows_v1",
    OBSOLETE_DELETE_ROWS_EVENT_V1 = 25 "Delete_rows_v1",
    INCIDENT_EVENT = 26 "Incident",
    HEARTBEAT_LOG_EVENT = 27 "Heartbeat",
    IGNORABLE_LOG_EVENT = 28 "Ignorable",
    ROWS_QUERY_LOG_EVENT = 29 "Rows_query",
    WRITE_ROWS_EVENT = 30 "Write_rows",
    UPDATE_ROWS_EVENT = 31 "Update_rows",
    DELETE_ROWS_EVENT = 32 "Delete_rows",
    GTID_LOG_EVENT = 33 "Gtid",
    ANONYMOUS_GTID_LOG_EVENT = 34 "Anonymous_Gtid",
    PREVIOUS_GTIDS_LOG_EVENT = 35 "Previous_gtids",
    TRANSACTION_CONTEXT_EVENT = 36 "Transaction_context",
    VIEW_CHANGE_EVENT = 37 "View_change",
    XA_PREPARE_LOG_EVENT = 38 "XA_prepare",
    PARTIAL_UPDATE_ROWS_EVENT = 39 "Update_rows_partial",
    TRANSACTION_PAYLOAD_EVENT = 40 "Transaction_payload",
    HEARTBEAT_LOG_EVENT_V2 = 41 "Unknown",
    GTID_TAGGED_LOG_EVENT = 42 "Gtid_tagged_log_event",
}

/// `LOG_EVENT_TYPES`
pub const LOG_EVENT_TYPES: usize = 42;

/// The bytes are no event: what `mysqlbinlog` and the replica say of it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventError(pub &'static str);

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

pub type EventResult<T> = Result<T, EventError>;

/// `Event_reader`
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn bytes(&mut self, len: usize) -> EventResult<&'a [u8]> {
        let (taken, rest) = self
            .0
            .split_at_checked(len)
            .ok_or(EventError("Cannot read past the end of the event"))?;
        self.0 = rest;
        Ok(taken)
    }

    /// A number of `len` bytes, the lowest first
    pub fn uint(&mut self, len: usize) -> EventResult<u64> {
        let mut n = [0; 8];
        n[..len].copy_from_slice(self.bytes(len)?);
        Ok(u64::from_le_bytes(n))
    }

    pub fn u8(&mut self) -> EventResult<u8> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> EventResult<u16> {
        self.uint(2).map(|n| n as u16)
    }

    pub fn u32(&mut self) -> EventResult<u32> {
        self.uint(4).map(|n| n as u32)
    }

    pub fn u64(&mut self) -> EventResult<u64> {
        self.uint(8)
    }

    /// `net_field_length_ll`
    pub fn packed(&mut self) -> EventResult<u64> {
        match self.u8()? {
            n @ 0..=250 => Ok(n.into()),
            251 => Ok(u64::MAX),
            252 => self.uint(2),
            253 => self.uint(3),
            _ => self.uint(8),
        }
    }

    /// The text up to a zero, which is taken, too
    pub fn terminated(&mut self) -> EventResult<&'a [u8]> {
        let end = self
            .0
            .iter()
            .position(|c| *c == 0)
            .ok_or(EventError("No end of a name"))?;
        let text = self.bytes(end)?;
        self.bytes(1)?;
        Ok(text)
    }

    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// `net_store_length`
pub fn put_packed(out: &mut Vec<u8>, n: u64) {
    match n {
        0..=250 => out.push(n as u8),
        251..=0xFFFF => {
            out.push(252);
            out.extend(&n.to_le_bytes()[..2]);
        }
        0x1_0000..=0xFF_FFFF => {
            out.push(253);
            out.extend(&n.to_le_bytes()[..3]);
        }
        _ => {
            out.push(254);
            out.extend(n.to_le_bytes());
        }
    }
}

/// `net_length_size`
pub fn packed_size(n: u64) -> usize {
    match n {
        0..=250 => 1,
        251..=0xFFFF => 3,
        0x1_0000..=0xFF_FFFF => 4,
        _ => 9,
    }
}

/// `Log_event_header`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Seconds since 1970
    pub when: u32,
    pub type_code: LogEventType,
    pub server_id: u32,
    /// With the header and the checksum
    pub data_written: u32,
    /// Where the next event begins; 0 in an event that stands in no file.
    pub log_pos: u32,
    pub flags: u16,
}

impl Header {
    /// Of an event to write; the length and the position come when it is written.
    pub fn new(type_code: LogEventType, when: u32, server_id: u32, flags: u16) -> Header {
        Header {
            when,
            type_code,
            server_id,
            data_written: 0,
            log_pos: 0,
            flags,
        }
    }

    pub fn read(r: &mut Reader) -> EventResult<Header> {
        Ok(Header {
            when: r.u32()?,
            type_code: LogEventType::from_byte(r.u8()?),
            server_id: r.u32()?,
            data_written: r.u32()?,
            log_pos: r.u32()?,
            flags: r.u16()?,
        })
    }
}

/// `Log_event::write`: appends an event whose body `body` writes, without a position and a checksum. Gives its length.
pub fn write_event(out: &mut Vec<u8>, header: &Header, body: impl FnOnce(&mut Vec<u8>)) -> usize {
    let start = out.len();
    let mut bytes = [0; LOG_EVENT_HEADER_LEN];
    bytes[..4].copy_from_slice(&header.when.to_le_bytes());
    bytes[EVENT_TYPE_OFFSET] = header.type_code as u8;
    bytes[SERVER_ID_OFFSET..SERVER_ID_OFFSET + 4].copy_from_slice(&header.server_id.to_le_bytes());
    bytes[LOG_POS_OFFSET..LOG_POS_OFFSET + 4].copy_from_slice(&header.log_pos.to_le_bytes());
    bytes[FLAGS_OFFSET..].copy_from_slice(&header.flags.to_le_bytes());
    out.extend_from_slice(&bytes);
    body(out);
    let len = out.len() - start;
    put_u32(out, start + EVENT_LEN_OFFSET, len as u32);
    len
}

pub fn put_u32(out: &mut [u8], at: usize, n: u32) {
    out[at..at + 4].copy_from_slice(&n.to_le_bytes());
}

/// The length in the header of an event that begins there
pub fn event_len(event: &[u8]) -> usize {
    let len = event[EVENT_LEN_OFFSET..EVENT_LEN_OFFSET + 4].try_into();
    u32::from_le_bytes(len.expect("four bytes")) as usize
}

/// `Binlog_event_writer`: copies an event to a log in which it ends at `log_pos`, its checksum included.
pub fn append_to_log(out: &mut Vec<u8>, event: &[u8], log_pos: u64, alg: ChecksumAlg) {
    let start = out.len();
    out.extend_from_slice(event);
    let end = log_pos + (event.len() + alg.len()) as u64;
    put_u32(out, start + EVENT_LEN_OFFSET, (event.len() + alg.len()) as u32);
    put_u32(out, start + LOG_POS_OFFSET, end as u32);
    if alg == ChecksumAlg::Crc32 {
        let crc = my_checksum(0, &out[start..]);
        out.extend_from_slice(&crc.to_le_bytes());
    }
}

/// `calc_event_checksum`: the checksum at the end of an event that was changed
pub fn set_checksum(event: &mut [u8]) {
    let at = event.len() - BINLOG_CHECKSUM_LEN;
    let crc = my_checksum(0, &event[..at]);
    event[at..].copy_from_slice(&crc.to_le_bytes());
}

/// `event_checksum_test`: whether the checksum at the end of the event is right.
pub fn event_checksum_test(event: &[u8], alg: ChecksumAlg) -> bool {
    if alg != ChecksumAlg::Crc32 {
        return true;
    }
    let Some((data, crc)) = event.split_last_chunk::<BINLOG_CHECKSUM_LEN>() else {
        return false;
    };
    let mut computed = my_checksum(0, &data[..data.len().min(FLAGS_OFFSET)]);
    if data.len() > FLAGS_OFFSET {
        // A file in use has a flag that came after the checksum.
        let mut flag = data[FLAGS_OFFSET];
        if data[EVENT_TYPE_OFFSET] == LogEventType::FORMAT_DESCRIPTION_EVENT as u8 {
            flag &= !(LOG_EVENT_BINLOG_IN_USE_F as u8);
        }
        computed = my_checksum(computed, &[flag]);
        computed = my_checksum(computed, &data[FLAGS_OFFSET + 1..]);
    }
    computed == u32::from_le_bytes(*crc)
}
