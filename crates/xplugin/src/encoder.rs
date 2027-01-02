// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/protocol_encoder.cc, plugin/x/src/ngs/protocol_flusher.cc, plugin/x/src/protocol_monitor.cc,
// plugin/x/protocol/encoders/encoding_xmessages.h, plugin/x/protocol/encoders/encoding_xrow.h.

//! What goes to the client: the messages, written straight into one buffer, and when the buffer is sent. Whoever runs a command has the
//! encoder as long as it runs.

use crate::client::{ClientShared, SessionShared};
use crate::compression::{Compressor, Counts};
use crate::messages::*;
use crate::notices::{FrameScope, FrameType};
use crate::protobuf::*;
use crate::status_variables::{CommonStatusVariables, GLOBALS, Variable};
use crate::xpl_error::ErrorCode;
use mysys::MysqlTime;
use protocol::Vio;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

/// `k_number_of_pages_that_trigger_flush` pages of `Encoding_buffer::k_page_size`
const FULL_BUFFER: usize = 5 * 4096;
/// `ColumnMetaData.FieldType`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnType {
    Sint = 1,
    Uint = 2,
    Double = 5,
    Float = 6,
    Bytes = 7,
    Time = 10,
    Datetime = 12,
    Set = 15,
    Enum = 16,
    Bit = 17,
    Decimal = 18,
}

/// `Encode_column_info`
#[derive(Clone, Copy, Debug)]
pub struct ColumnInfo<'a> {
    pub column_type: ColumnType,
    pub collation: Option<u64>,
    pub decimals: Option<u32>,
    pub length: Option<u32>,
    pub flags: Option<u32>,
    pub content_type: Option<u32>,
    pub names: Option<ColumnNames<'a>>,
}

/// What compact metadata leave out
#[derive(Clone, Copy, Debug, Default)]
pub struct ColumnNames<'a> {
    pub name: &'a [u8],
    pub original_name: &'a [u8],
    pub table: &'a [u8],
    pub original_table: &'a [u8],
    pub schema: &'a [u8],
    pub catalog: &'a [u8],
}

// `SessionStateChanged.Parameter`
const ACCOUNT_EXPIRED: u64 = 2;
const GENERATED_INSERT_ID: u64 = 3;
const ROWS_AFFECTED: u64 = 4;
const PRODUCED_MESSAGE: u64 = 10;
const CLIENT_ID_ASSIGNED: u64 = 11;
const GENERATED_DOCUMENT_IDS: u32 = 12;

pub struct Encoder {
    pub vio: Box<dyn Vio>,
    pub client: Arc<ClientShared>,
    /// The session that is measured
    pub session: Option<Arc<SessionShared>>,
    buffer: Vec<u8>,
    /// Column descriptions that wait for the end of them all, and where each ends
    columns: Vec<u8>,
    column_ends: Vec<usize>,
    messages_sent: i64,
    must_flush: bool,
    compressor: Option<Compressor>,
    has_io_error: bool,
    /// Of the row that is being made
    row_start: usize,
    num_fields: usize,
}

/// `Varint_length<N>::encode`: a length whose place was left free takes all of it.
fn fill_length(place: &mut [u8], mut length: usize) {
    if let Some((last, others)) = place.split_last_mut() {
        for byte in others {
            *byte = length as u8 | 0x80;
            length >>= 7;
        }
        *last = length as u8 & 0x7F;
    }
}

impl Encoder {
    pub fn new(vio: Box<dyn Vio>, client: Arc<ClientShared>) -> Encoder {
        Encoder {
            vio,
            client,
            session: None,
            buffer: Vec::with_capacity(4096),
            columns: Vec::new(),
            column_ends: Vec::new(),
            messages_sent: 0,
            must_flush: false,
            compressor: None,
            has_io_error: false,
            row_start: 0,
            num_fields: 0,
        }
    }

    // `Protocol_monitor`

    /// Counts for the session and for the server.
    pub fn count(&self, variable: fn(&CommonStatusVariables) -> &Variable, n: i64) {
        if let Some(session) = &self.session {
            variable(&session.status).add(n);
        }
        variable(&GLOBALS.common).add(n);
    }

    // Frames

    /// `set_compression_options`
    pub fn set_compressor(&mut self, compressor: Option<Compressor>) {
        self.compressor = compressor;
    }

    /// Before each message. Only what belongs to a result goes into a compressed frame.
    fn handle_compression(&mut self, id: u8, can_be_compressed: bool) {
        if let Some(compressor) = &mut self.compressor {
            let counts = compressor.before_message(&mut self.buffer, id, can_be_compressed);
            self.count_compressed(counts);
        }
    }

    fn count_compressed(&self, (plain, packed): Counts) {
        if plain > 0 {
            self.count(|s| &s.bytes_sent_uncompressed_frame, plain);
            self.count(|s| &s.bytes_sent_compressed_payload, packed);
        }
    }

    fn begin(&mut self, id: u8, can_be_compressed: bool) -> usize {
        self.handle_compression(id, can_be_compressed);
        let start = self.buffer.len();
        self.buffer.extend_from_slice(&[0, 0, 0, 0, id]);
        start
    }

    fn end(&mut self, start: usize) {
        let length = (self.buffer.len() - start - 4) as u32;
        self.buffer[start..start + 4].copy_from_slice(&length.to_le_bytes());
    }

    fn begin_delimited<const N: usize>(&mut self, number: u32) -> usize {
        put_varint(&mut self.buffer, (number << 3 | 2).into());
        self.buffer.extend_from_slice(&[0; N]);
        self.buffer.len()
    }

    fn end_delimited<const N: usize>(&mut self, start: usize) {
        let length = self.buffer.len() - start;
        fill_length(&mut self.buffer[start - N..start], length);
    }

    fn send_empty(&mut self, id: u8) -> bool {
        let start = self.begin(id, id != ServerMessages::SQL_STMT_EXECUTE_OK);
        self.end(start);
        self.on_message(id)
    }

    /// `send_protobuf_message`
    pub fn send_message(&mut self, id: u8, message: &impl Message) -> bool {
        let start = self.begin(id, false);
        message.write_fields(&mut self.buffer);
        self.end(start);
        self.on_message(id)
    }

    /// Returns `false` when the client does not get messages any more.
    fn on_message(&mut self, id: u8) -> bool {
        self.messages_sent += 1;
        self.trigger_on_message(id);
        self.try_flush()
    }

    // `Protocol_flusher`

    fn trigger_on_message(&mut self, id: u8) {
        use ServerMessages::*;
        let can_buffer = matches!(
            id,
            RESULTSET_COLUMN_META_DATA
                | RESULTSET_ROW
                | NOTICE
                | RESULTSET_FETCH_DONE
                | RESULTSET_FETCH_DONE_MORE_OUT_PARAMS
                | RESULTSET_FETCH_DONE_MORE_RESULTSETS
                | RESULTSET_FETCH_SUSPENDED
        );
        self.must_flush |= !can_buffer || self.buffer.len() > FULL_BUFFER;
    }

    pub fn try_flush(&mut self) -> bool {
        if self.has_io_error {
            return false;
        }
        if self.must_flush {
            self.must_flush = false;
            if let Some(compressor) = &mut self.compressor {
                let counts = compressor.end(&mut self.buffer);
                self.count_compressed(counts);
            }
            if !self.flush() {
                return false;
            }
            let sent = std::mem::take(&mut self.messages_sent);
            self.count(|s| &s.messages_sent, sent);
        }
        true
    }

    fn flush(&mut self) -> bool {
        // Nobody listens to a connection that this side has closed.
        if self.client.is_vio_closed() || self.buffer.is_empty() {
            return true;
        }
        let timeout = self.client.write_timeout.load(Relaxed);
        self.vio.set_write_timeout(Some(Duration::from_secs(timeout.into())));
        let mut left = &self.buffer[..];
        let mut error = None;
        while !left.is_empty() {
            match self.vio.write(left) {
                Ok(0) => {
                    error = Some(io::Error::from(io::ErrorKind::WriteZero));
                    break;
                }
                Ok(n) => left = &left[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
        let length = self.buffer.len() as i64;
        self.buffer.clear();
        match error {
            Some(error) => {
                self.has_io_error = true;
                self.client.on_network_error(Some(&error));
                false
            }
            None => {
                self.count(|s| &s.bytes_sent, length);
                true
            }
        }
    }

    // Messages

    /// `send_result`
    pub fn send_result(&mut self, error: &ErrorCode) -> bool {
        if error.is_fatal {
            if let Some(session) = &self.session {
                session.fatal_errors_sent.add(1);
            }
            GLOBALS.sessions_fatal_errors_count.add(1);
        } else {
            self.count(|s| &s.errors_sent, 1);
        }
        self.send_error(error, false)
    }

    pub fn send_error(&mut self, error: &ErrorCode, is_init_error: bool) -> bool {
        if is_init_error && error.is_fatal {
            GLOBALS.init_errors_count.add(1);
        }
        let start = self.begin(ServerMessages::ERROR, false);
        put_field_varint(&mut self.buffer, 1, error.is_fatal.into());
        put_field_varint(&mut self.buffer, 2, error.error.into());
        put_field_bytes(&mut self.buffer, 3, &error.message);
        put_field_bytes(&mut self.buffer, 4, &error.sql_state);
        self.end(start);
        self.on_message(ServerMessages::ERROR)
    }

    pub fn send_ok(&mut self, message: &str) -> bool {
        let start = self.begin(ServerMessages::OK, false);
        if !message.is_empty() {
            put_field_bytes(&mut self.buffer, 1, message.as_bytes());
        }
        self.end(start);
        self.on_message(ServerMessages::OK)
    }

    pub fn send_auth_ok(&mut self, data: &[u8]) {
        let message = AuthenticateOk {
            auth_data: Some(data.to_vec()),
            ..Default::default()
        };
        self.send_message(ServerMessages::SESS_AUTHENTICATE_OK, &message);
    }

    pub fn send_auth_continue(&mut self, data: &[u8]) {
        let message = AuthenticateContinue {
            auth_data: data.to_vec(),
            ..Default::default()
        };
        self.send_message(ServerMessages::SESS_AUTHENTICATE_CONTINUE, &message);
    }

    pub fn send_exec_ok(&mut self) -> bool {
        self.send_empty(ServerMessages::SQL_STMT_EXECUTE_OK)
    }

    pub fn send_result_fetch_done(&mut self) -> bool {
        self.send_empty(ServerMessages::RESULTSET_FETCH_DONE)
    }

    pub fn send_result_fetch_suspended(&mut self) -> bool {
        self.send_empty(ServerMessages::RESULTSET_FETCH_SUSPENDED)
    }

    pub fn send_result_fetch_done_more_results(&mut self) -> bool {
        self.send_empty(ServerMessages::RESULTSET_FETCH_DONE_MORE_RESULTSETS)
    }

    pub fn send_result_fetch_done_more_out_params(&mut self) -> bool {
        self.send_empty(ServerMessages::RESULTSET_FETCH_DONE_MORE_OUT_PARAMS)
    }

    // Notices

    pub fn send_notice(&mut self, frame: FrameType, scope: FrameScope, data: &[u8], force_flush: bool) -> bool {
        match (frame, scope) {
            (FrameType::Warning, _) => self.count(|s| &s.notice_warning_sent, 1),
            (_, FrameScope::Global) => self.count(|s| &s.notice_global_sent, 1),
            _ => self.count(|s| &s.notice_other_sent, 1),
        }
        let start = self.begin(ServerMessages::NOTICE, scope == FrameScope::Local);
        put_field_varint(&mut self.buffer, 1, frame as u64);
        if scope == FrameScope::Local {
            put_field_varint(&mut self.buffer, 2, scope as u64);
        }
        put_field_bytes(&mut self.buffer, 3, data);
        self.end(start);
        self.must_flush |= force_flush;
        self.on_message(ServerMessages::NOTICE)
    }

    /// A `SessionStateChanged` of the message that runs, with a number
    fn send_state(&mut self, param: u64, value: Option<u64>) {
        self.count(|s| &s.notice_other_sent, 1);
        let can_be_compressed = matches!(param, ROWS_AFFECTED | GENERATED_INSERT_ID);
        let start = self.begin(ServerMessages::NOTICE, can_be_compressed);
        put_field_varint(&mut self.buffer, 1, FrameType::SessionStateChanged as u64);
        put_field_varint(&mut self.buffer, 2, FrameScope::Local as u64);
        let payload = self.begin_delimited::<1>(3);
        put_field_varint(&mut self.buffer, 1, param);
        if let Some(value) = value {
            let scalar = self.begin_delimited::<1>(2);
            put_field_varint(&mut self.buffer, 1, ScalarType::VUint as u64);
            put_field_varint(&mut self.buffer, 3, value);
            self.end_delimited::<1>(scalar);
        }
        self.end_delimited::<1>(payload);
        self.end(start);
        self.on_message(ServerMessages::NOTICE);
    }

    pub fn send_notice_rows_affected(&mut self, rows: u64) {
        self.send_state(ROWS_AFFECTED, Some(rows));
    }

    pub fn send_notice_last_insert_id(&mut self, id: u64) {
        self.send_state(GENERATED_INSERT_ID, Some(id));
    }

    pub fn send_notice_client_id(&mut self, id: u64) {
        self.send_state(CLIENT_ID_ASSIGNED, Some(id));
    }

    pub fn send_notice_account_expired(&mut self) {
        self.send_state(ACCOUNT_EXPIRED, None);
    }

    pub fn send_notice_txt_message(&mut self, message: &[u8]) {
        self.count(|s| &s.notice_other_sent, 1);
        let start = self.begin(ServerMessages::NOTICE, true);
        put_field_varint(&mut self.buffer, 1, FrameType::SessionStateChanged as u64);
        put_field_varint(&mut self.buffer, 2, FrameScope::Local as u64);
        let payload = self.begin_delimited::<4>(3);
        put_field_varint(&mut self.buffer, 1, PRODUCED_MESSAGE);
        let scalar = self.begin_delimited::<4>(2);
        put_field_varint(&mut self.buffer, 1, ScalarType::VString as u64);
        let string = self.begin_delimited::<4>(9);
        put_field_bytes(&mut self.buffer, 1, message);
        self.end_delimited::<4>(string);
        self.end_delimited::<4>(scalar);
        self.end_delimited::<4>(payload);
        self.end(start);
        self.on_message(ServerMessages::NOTICE);
    }

    pub fn send_notice_generated_document_ids(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let value = |id: &String| Scalar {
            type_: ScalarType::VOctets,
            v_octets: Some(ScalarOctets {
                value: id.clone().into_bytes(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let change = SessionStateChanged {
            param: GENERATED_DOCUMENT_IDS,
            value: ids.iter().map(value).collect(),
            ..Default::default()
        };
        let (frame, scope) = (FrameType::SessionStateChanged, FrameScope::Local);
        self.send_notice(frame, scope, &change.to_bytes(), false);
    }

    // Columns

    pub fn begin_metadata(&mut self) {
        self.columns.clear();
        self.column_ends.clear();
    }

    /// Describes a column; `send_columns` sends them all.
    pub fn add_column(&mut self, column: &ColumnInfo<'_>) {
        let out = &mut self.columns;
        let start = out.len();
        out.extend_from_slice(&[0, 0, 0, 0, ServerMessages::RESULTSET_COLUMN_META_DATA]);
        put_field_varint(out, 1, column.column_type as u64);
        let numbers = [
            (8, column.collation),
            (9, column.decimals.map(u64::from)),
            (10, column.length.map(u64::from)),
            (11, column.flags.map(u64::from)),
            (12, column.content_type.map(u64::from)),
        ];
        for (number, value) in numbers {
            if let Some(value) = value {
                put_field_varint(out, number, value);
            }
        }
        if let Some(names) = &column.names {
            put_field_bytes(out, 2, names.name);
            put_field_bytes(out, 3, names.original_name);
            put_field_bytes(out, 4, names.table);
            put_field_bytes(out, 5, names.original_table);
            put_field_bytes(out, 6, names.schema);
            put_field_bytes(out, 7, names.catalog);
        }
        let length = (out.len() - start - 4) as u32;
        out[start..start + 4].copy_from_slice(&length.to_le_bytes());
        self.column_ends.push(out.len());
    }

    pub fn send_columns(&mut self) {
        let (columns, ends) = (std::mem::take(&mut self.columns), std::mem::take(&mut self.column_ends));
        let mut start = 0;
        for &end in &ends {
            self.handle_compression(ServerMessages::RESULTSET_COLUMN_META_DATA, true);
            self.buffer.extend_from_slice(&columns[start..end]);
            start = end;
            self.on_message(ServerMessages::RESULTSET_COLUMN_META_DATA);
        }
        (self.columns, self.column_ends) = (columns, ends);
    }

    // Rows

    pub fn start_row(&mut self) {
        self.row_start = self.begin(ServerMessages::RESULTSET_ROW, true);
        self.num_fields = 0;
    }

    pub fn abort_row(&mut self) {
        self.buffer.truncate(self.row_start);
        if let Some(compressor) = &mut self.compressor {
            compressor.abort_message();
        }
    }

    pub fn send_row(&mut self) -> bool {
        self.end(self.row_start);
        self.count(|s| &s.rows_sent, 1);
        self.on_message(ServerMessages::RESULTSET_ROW)
    }

    /// How many values the row has
    pub fn num_fields(&self) -> usize {
        self.num_fields
    }

    fn begin_field(&mut self) -> usize {
        self.num_fields += 1;
        self.begin_delimited::<1>(1)
    }

    fn end_field(&mut self, start: usize) {
        self.end_delimited::<1>(start);
    }

    pub fn field_null(&mut self) {
        self.begin_field();
    }

    pub fn field_signed_longlong(&mut self, value: i64) {
        let start = self.begin_field();
        put_zigzag(&mut self.buffer, value);
        self.end_field(start);
    }

    pub fn field_unsigned_longlong(&mut self, value: u64) {
        let start = self.begin_field();
        put_varint(&mut self.buffer, value);
        self.end_field(start);
    }

    pub fn field_bit(&mut self, value: &[u8]) {
        self.field_unsigned_longlong(value.iter().fold(0, |number, byte| number << 8 | u64::from(*byte)));
    }

    /// A set without members is a 1, so that it is not NULL.
    pub fn field_set(&mut self, value: &[u8]) {
        if value.is_empty() {
            return self.field_unsigned_longlong(1);
        }
        self.num_fields += 1;
        let start = self.begin_delimited::<3>(1);
        let members = value.strip_suffix(b",").unwrap_or(value);
        for member in members.split(|c| *c == b',') {
            put_varint(&mut self.buffer, member.len() as u64);
            self.buffer.extend_from_slice(member);
        }
        self.end_delimited::<3>(start);
    }

    pub fn field_string(&mut self, value: &[u8]) {
        self.num_fields += 1;
        put_varint(&mut self.buffer, 1 << 3 | 2);
        put_varint(&mut self.buffer, value.len() as u64 + 1);
        self.buffer.extend_from_slice(value);
        self.buffer.push(0);
    }

    /// The year has two bytes, whatever it is.
    pub fn field_datetime(&mut self, t: &MysqlTime) {
        let start = self.begin_field();
        let (month, day) = (t.month as u8, t.day as u8);
        self.buffer
            .extend_from_slice(&[t.year as u8 | 0x80, (t.year >> 7) as u8, month, day]);
        if t.hour != 0 {
            self.buffer.push(t.hour as u8);
        } else if (t.minute, t.second, t.second_part) != (0, 0, 0) {
            self.buffer.push(0);
        }
        self.put_minutes(t);
        self.end_field(start);
    }

    pub fn field_date(&mut self, t: &MysqlTime) {
        let start = self.begin_field();
        put_varint(&mut self.buffer, t.year.into());
        self.buffer.extend_from_slice(&[t.month as u8, t.day as u8]);
        self.end_field(start);
    }

    pub fn field_time(&mut self, t: &MysqlTime) {
        let start = self.begin_field();
        self.buffer.push(t.neg.into());
        if (t.hour, t.minute, t.second, t.second_part) != (0, 0, 0, 0) {
            put_varint(&mut self.buffer, t.hour.into());
            self.put_minutes(t);
        }
        self.end_field(start);
    }

    /// What is 0 at the end is left out.
    fn put_minutes(&mut self, t: &MysqlTime) {
        if (t.minute, t.second, t.second_part) == (0, 0, 0) {
            return;
        }
        self.buffer.push(t.minute as u8);
        if (t.second, t.second_part) == (0, 0) {
            return;
        }
        self.buffer.push(t.second as u8);
        if t.second_part != 0 {
            put_varint(&mut self.buffer, t.second_part.into());
        }
    }

    pub fn field_float(&mut self, value: f32) {
        let start = self.begin_field();
        self.buffer.extend_from_slice(&value.to_le_bytes());
        self.end_field(start);
    }

    pub fn field_double(&mut self, value: f64) {
        let start = self.begin_field();
        self.buffer.extend_from_slice(&value.to_le_bytes());
        self.end_field(start);
    }

    /// `xcl::Decimal`: the scale, then two digits a byte, and the sign after the last one.
    pub fn field_decimal(&mut self, text: &[u8]) {
        let start = self.begin_field();
        let (sign, digits) = match text {
            [b'-', digits @ ..] => (0xD, digits),
            [b'+', digits @ ..] => (0xC, digits),
            digits => (0xC, digits),
        };
        let scale = digits.iter().rev().position(|c| *c == b'.').unwrap_or(0);
        self.buffer.push(scale as u8);
        let mut half = None;
        for digit in digits.iter().filter(|c| **c != b'.').map(|c| c - b'0') {
            match half.take() {
                None => half = Some(digit << 4),
                Some(high) => self.buffer.push(high | digit),
            }
        }
        self.buffer.push(half.map_or(sign << 4, |high| high | sign));
        self.end_field(start);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A client that only listens.
    #[derive(Clone, Default)]
    pub struct Listener(pub Arc<Mutex<Vec<u8>>>);

    impl Vio for Listener {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn set_read_timeout(&mut self, _: Option<Duration>) {}
        fn set_write_timeout(&mut self, _: Option<Duration>) {}
        fn vio_type(&self) -> protocol::VioType {
            protocol::VioType::Socket
        }
        fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
            Arc::new(|| {})
        }
    }

    fn encoder() -> Encoder {
        let vio = Listener::default();
        let client = Arc::new(ClientShared::new(1, &vio));
        Encoder::new(Box::new(vio), client)
    }

    fn hex(encoder: &mut Encoder) -> String {
        let bytes = std::mem::take(&mut encoder.buffer);
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The values of a row, as `mysqlxtest --bindump` shows those of MySQL.
    #[test]
    fn values_of_a_row() {
        let e = &mut encoder();
        let time = |neg, year, hour, minute, second, second_part| MysqlTime {
            neg,
            year,
            month: 2,
            day: 3,
            hour,
            minute,
            second,
            second_part,
            ..Default::default()
        };
        let cases: [(&str, &dyn Fn(&mut Encoder), &str); 18] = [
            ("NULL", &|e| e.field_null(), "0a00"),
            ("-1", &|e| e.field_signed_longlong(-1), "0a0101"),
            ("300", &|e| e.field_unsigned_longlong(300), "0a02ac02"),
            ("b'1…0'", &|e| e.field_bit(&[1, 2]), "0a028202"),
            ("''", &|e| e.field_set(b""), "0a0101"),
            ("'a,bc'", &|e| e.field_set(b"a,bc"), "0a8580000161026263"),
            ("'ab'", &|e| e.field_string(b"ab"), "0a03616200"),
            ("0.5", &|e| e.field_double(0.5), "0a08000000000000e03f"),
            ("0.5e0", &|e| e.field_float(0.5), "0a040000003f"),
            ("-12.345", &|e| e.field_decimal(b"-12.345"), "0a040312345d"),
            ("1234", &|e| e.field_decimal(b"1234"), "0a04001234c0"),
            (
                "a date",
                &|e| e.field_date(&time(false, 2000, 0, 0, 0, 0)),
                "0a04d00f0203",
            ),
            (
                "midnight",
                &|e| e.field_datetime(&time(false, 2000, 0, 0, 0, 0)),
                "0a04d00f0203",
            ),
            (
                "the year 1",
                &|e| e.field_datetime(&time(false, 1, 0, 0, 0, 0)),
                "0a0481000203",
            ),
            (
                "with a second",
                &|e| e.field_datetime(&time(false, 2000, 0, 0, 5, 0)),
                "0a07d00f0203000005",
            ),
            (
                "with a fraction",
                &|e| e.field_datetime(&time(false, 2000, 1, 2, 3, 200)),
                "0a09d00f0203010203c801",
            ),
            ("no time", &|e| e.field_time(&time(false, 0, 0, 0, 0, 0)), "0a0100"),
            ("-800:00", &|e| e.field_time(&time(true, 0, 800, 0, 0, 0)), "0a0301a006"),
        ];
        for (name, write, expected) in cases {
            write(e);
            assert_eq!(hex(e), expected, "{name}");
        }
    }

    #[test]
    fn lengths_are_those_of_mysql() {
        let e = &mut encoder();
        e.send_notice_txt_message(b"hi");
        // Each length has four bytes, whatever it is.
        assert_eq!(
            hex(e),
            "1c0000000b080310021a92808000080a128b80800008084a848080000a026869"
        );
        e.send_notice_rows_affected(300);
        assert_eq!(hex(e), "100000000b080310021a0908041205080218ac02");
        let mut place = [0; 5];
        fill_length(&mut place, 300);
        assert_eq!(place, [0xAC, 0x82, 0x80, 0x80, 0]);
    }
}
