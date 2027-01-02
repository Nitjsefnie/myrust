// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/streaming_command_delegate.cc, plugin/x/src/custom_command_delegates.cc.

//! The answer of a command, sent to the client while it comes.
//!
//! The delegate has the encoder as long as the command runs, and gives it back with [`StreamingDelegate::into_encoder`]. What the C++
//! does when the delegate is destroyed (the warnings, which a statement of their own has to fetch, and then the other notices) is
//! `Session::finish`.

use crate::command_delegate::{CommandDelegate, Info};
use crate::encoder::{ColumnInfo, ColumnNames, ColumnType, Encoder};
use crate::notices::NoticeType;
use errors::ER_IO_WRITE_ERROR;
use handler::{
    AUTO_INCREMENT_FLAG, ENUM_FLAG, FieldType, MULTIPLE_KEY_FLAG, NOT_NULL_FLAG, PRI_KEY_FLAG, SET_FLAG,
    UNIQUE_KEY_FLAG, UNSIGNED_FLAG, ZEROFILL_FLAG,
};
use mysys::{MyDecimal, MysqlTime, decimal::decimal2string};
use protocol::mysql_com::{CLIENT_DEPRECATE_EOF, CLIENT_FOUND_ROWS, CLIENT_MULTI_RESULTS, CLIENT_PS_MULTI_RESULTS};
use protocol::{CommandCallbacks, SendField};
use session::{
    Reported, SERVER_MORE_RESULTS_EXISTS, SERVER_PS_OUT_PARAMS, SERVER_STATUS_CURSOR_EXISTS,
    SERVER_STATUS_LAST_ROW_SENT, Thd,
};
use std::result::Result;
use strings::{CharsetInfo, copy_and_convert, my_charset_bin, my_charset_same};

// `MYSQLX_COLUMN_FLAGS_…`: the first bit means something else for each type.
const UINT_ZEROFILL: u32 = 1;
const UNSIGNED: u32 = 1;
const BYTES_RIGHTPAD: u32 = 1;
const DATETIME_TIMESTAMP: u32 = 1;
const COLUMN_FLAGS: [(u32, u32); 5] = [
    (NOT_NULL_FLAG, 0x10),
    (PRI_KEY_FLAG, 0x20),
    (UNIQUE_KEY_FLAG, 0x40),
    (MULTIPLE_KEY_FLAG, 0x80),
    (AUTO_INCREMENT_FLAG, 0x100),
];
// `ContentType_BYTES`, `ContentType_DATETIME`
const GEOMETRY: u32 = 1;
const JSON: u32 = 2;
const DATE: u32 = 1;
const DATETIME: u32 = 2;

/// Whose answer it is: the messages around the rows differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `Streaming_command_delegate` itself: no notices
    Plain,
    /// `Stmt_command_delegate`
    Stmt,
    /// `Crud_command_delegate`
    Crud,
    /// `Prepare_command_delegate` with its `Notice_level`
    Prepare {
        affected_rows: bool,
        insert_id: bool,
        document_ids: bool,
    },
    /// `Cursor_command_delegate`, which lives as long as its cursor
    Cursor,
}

pub struct StreamingDelegate {
    kind: Kind,
    encoder: Option<Box<Encoder>>,
    info: Info,
    types: Vec<(FieldType, u32)>,
    result_cs: Option<&'static CharsetInfo>,
    compact_metadata: bool,
    sent_result: bool,
    wait_for_fetch_done: bool,
    handle_ok_received: bool,
    /// `m_send_notice_deferred`: the warnings have to be fetched first.
    pub is_notice_deferred: bool,
    pub ignore_fetch_suspended: bool,
    convert: Vec<u8>,
}

/// `is_value_charset_valid`: the value goes out as it is.
fn is_value_charset_valid(result_cs: &CharsetInfo, value_cs: &CharsetInfo) -> bool {
    my_charset_same(result_cs, value_cs) || result_cs == my_charset_bin || value_cs == my_charset_bin
}

impl StreamingDelegate {
    pub fn new(kind: Kind, encoder: Box<Encoder>, compact_metadata: bool) -> StreamingDelegate {
        StreamingDelegate {
            kind,
            encoder: Some(encoder),
            info: Info::default(),
            types: Vec::new(),
            result_cs: None,
            compact_metadata,
            sent_result: false,
            wait_for_fetch_done: false,
            handle_ok_received: false,
            is_notice_deferred: false,
            ignore_fetch_suspended: false,
            convert: Vec::new(),
        }
    }

    pub fn into_encoder(mut self) -> Box<Encoder> {
        self.take_encoder()
    }

    /// A cursor is without an encoder between its commands.
    pub fn take_encoder(&mut self) -> Box<Encoder> {
        self.encoder.take().expect("the encoder is here while a command runs")
    }

    pub fn put_encoder(&mut self, encoder: Box<Encoder>) {
        self.encoder = Some(encoder);
    }

    fn proto(&mut self) -> &mut Encoder {
        self.encoder.as_mut().expect("the encoder is here while a command runs")
    }

    fn column_type(&self) -> (FieldType, u32) {
        let number = self.encoder.as_ref().map_or(0, |e| e.num_fields());
        self.types.get(number).copied().unwrap_or((FieldType::Null, 0))
    }

    /// `get_valid_charset_collation`
    fn collation(&self, charset: &'static CharsetInfo) -> u64 {
        match self.result_cs {
            Some(result_cs) if !is_value_charset_valid(result_cs, charset) => result_cs.number.into(),
            _ => charset.number.into(),
        }
    }

    /// `Convert_if_necessary`; a text that cannot be converted goes out as it is.
    fn send_text(&mut self, value: &[u8], charset: &'static CharsetInfo, send: fn(&mut Encoder, &[u8])) {
        let mut converted = std::mem::take(&mut self.convert);
        converted.clear();
        let value = match self.result_cs {
            Some(result_cs) if !is_value_charset_valid(result_cs, charset) => {
                match copy_and_convert(&mut converted, result_cs, value, charset) {
                    0 => &converted[..],
                    _ => value,
                }
            }
            _ => value,
        };
        send(self.proto(), value);
        self.convert = converted;
    }

    /// `try_send_notices`. `false`: the warnings come first, and the end of the command is `finish`'s.
    fn try_send_notices(&mut self) -> bool {
        let warnings = self.info.num_warnings > 0 && self.kind != Kind::Plain;
        let session = self.proto().session.clone();
        if warnings && session.is_some_and(|s| s.notices.is_enabled(NoticeType::Warning)) {
            self.is_notice_deferred = true;
            return false;
        }
        self.send_notices();
        true
    }

    /// The notices after the warnings
    pub fn send_notices(&mut self) {
        let (rows, id) = (self.info.affected_rows, self.info.last_insert_id);
        let message = std::mem::take(&mut self.info.message);
        let kind = self.kind;
        let proto = self.proto();
        let send_message = |proto: &mut Encoder| {
            if !message.is_empty() {
                proto.send_notice_txt_message(&message);
            }
        };
        match kind {
            Kind::Stmt => {
                proto.send_notice_rows_affected(rows);
                if id > 0 {
                    proto.send_notice_last_insert_id(id);
                }
                send_message(proto);
            }
            Kind::Prepare {
                affected_rows,
                insert_id,
                document_ids,
            } => {
                send_message(proto);
                if affected_rows {
                    proto.send_notice_rows_affected(rows);
                }
                if insert_id && id > 0 {
                    proto.send_notice_last_insert_id(id);
                }
                if document_ids && let Some(session) = proto.session.clone() {
                    let ids = session.document_ids.lock().ids.clone();
                    proto.send_notice_generated_document_ids(&ids);
                }
            }
            Kind::Crud | Kind::Cursor => send_message(proto),
            Kind::Plain => {}
        }
        self.info.message = message;
    }

    /// `handle_fetch_done_more_results`
    fn handle_fetch_done_more_results(&mut self, server_status: u32) {
        if self.handle_ok_received && server_status & SERVER_PS_OUT_PARAMS == 0 {
            self.proto().send_result_fetch_done_more_results();
        }
    }

    /// `handle_out_param_in_handle_ok`
    fn handle_out_param_in_handle_ok(&mut self, server_status: u32) {
        self.handle_fetch_done_more_results(server_status);
        let out_params = server_status & SERVER_PS_OUT_PARAMS != 0;
        self.wait_for_fetch_done |= out_params;
        let more_results = server_status & SERVER_MORE_RESULTS_EXISTS != 0;
        self.handle_ok_received = self.sent_result && more_results && !out_params;
    }

    /// `Cursor_command_delegate::handle_ok`
    fn handle_cursor_ok(&mut self, status: u32) {
        let is_open = status & SERVER_STATUS_CURSOR_EXISTS != 0;
        self.info.got_eof = !is_open || status & SERVER_STATUS_LAST_ROW_SENT != 0;
        if is_open {
            if !std::mem::take(&mut self.ignore_fetch_suspended) {
                self.proto().send_result_fetch_suspended();
            }
            return;
        }
        self.handle_fetch_done_more_results(status);
        self.handle_ok_received = false;
        if self.sent_result {
            if status & SERVER_MORE_RESULTS_EXISTS == 0 {
                self.proto().send_result_fetch_done();
            } else if status & SERVER_PS_OUT_PARAMS == 0 {
                self.handle_ok_received = true;
            }
        }
    }

    fn describe(&self, field: &SendField<'_>, charset: &'static CharsetInfo) -> ColumnInfo<'static> {
        use FieldType::*;
        let has = |flag: u32| field.flags & flag != 0;
        let field_type = match field.field_type {
            String if has(SET_FLAG) => Set,
            String if has(ENUM_FLAG) => Enum,
            other => other,
        };
        let mut flags = COLUMN_FLAGS
            .iter()
            .filter(|(flag, _)| has(*flag))
            .fold(0, |flags, (_, own)| flags | own);
        let mut column = ColumnInfo {
            column_type: ColumnType::Bytes,
            collation: None,
            decimals: None,
            length: Some(field.length),
            flags: None,
            content_type: None,
            names: None,
        };
        let collation = Some(self.collation(charset));
        match field_type {
            Tiny | Short | Int24 | Long | Longlong => {
                column.column_type = match has(UNSIGNED_FLAG) {
                    true => ColumnType::Uint,
                    false => ColumnType::Sint,
                };
                if has(ZEROFILL_FLAG) {
                    flags |= UINT_ZEROFILL;
                }
            }
            Float | Double | Decimal | Newdecimal => {
                if has(UNSIGNED_FLAG) {
                    flags |= UNSIGNED;
                }
                column.decimals = Some(field.decimals);
                column.column_type = match field_type {
                    Float => ColumnType::Float,
                    Double => ColumnType::Double,
                    _ => ColumnType::Decimal,
                };
            }
            String => {
                flags |= BYTES_RIGHTPAD;
                column.collation = collation;
            }
            Set | Enum => {
                column.column_type = match field_type {
                    Set => ColumnType::Set,
                    _ => ColumnType::Enum,
                };
                column.length = None;
                column.collation = collation;
            }
            Json => {
                column.content_type = Some(JSON);
                column.collation = collation;
            }
            Geometry => {
                column.content_type = Some(GEOMETRY);
                column.length = None;
            }
            Time | Time2 => column.column_type = ColumnType::Time,
            Newdate | Date => {
                column.column_type = ColumnType::Datetime;
                column.content_type = Some(DATE);
            }
            Datetime | Datetime2 | Timestamp | Timestamp2 => {
                if matches!(field_type, Timestamp | Timestamp2) {
                    flags |= DATETIME_TIMESTAMP;
                }
                column.column_type = ColumnType::Datetime;
                column.content_type = Some(DATETIME);
            }
            Year => column.column_type = ColumnType::Uint,
            Null => column.length = None,
            Bit => column.column_type = ColumnType::Bit,
            // Blobs, VARCHAR, VECTOR
            _ => column.collation = collation,
        }
        column.flags = (flags != 0).then_some(flags);
        column
    }
}

impl CommandDelegate for StreamingDelegate {
    fn info(&self) -> &Info {
        &self.info
    }

    fn reset(&mut self) {
        if self.kind == Kind::Cursor {
            return;
        }
        self.info = Info::default();
        self.types.clear();
        self.result_cs = None;
        self.sent_result = false;
        self.handle_ok_received = false;
    }
}

fn write_failed(thd: &mut Thd) -> Reported {
    thd.my_message(ER_IO_WRITE_ERROR, b"Connection reset by peer".to_vec())
}

impl CommandCallbacks for StreamingDelegate {
    fn connection_alive(&self) -> bool {
        self.encoder.as_ref().is_some_and(|encoder| {
            let is_killed = encoder.session.as_ref().is_some_and(|session| session.is_killed());
            !is_killed && (encoder.client.is_connected)()
        })
    }

    fn is_text(&self) -> bool {
        false
    }

    fn get_client_capabilities(&self) -> u32 {
        CLIENT_FOUND_ROWS | CLIENT_MULTI_RESULTS | CLIENT_DEPRECATE_EOF | CLIENT_PS_MULTI_RESULTS
    }

    fn start_result_metadata(
        &mut self,
        _: &mut Thd,
        _: usize,
        _: u32,
        result_cs: Option<&'static CharsetInfo>,
    ) -> Result<(), Reported> {
        self.types.clear();
        self.sent_result = true;
        self.result_cs = result_cs;
        self.proto().begin_metadata();
        Ok(())
    }

    fn field_metadata(&mut self, field: &SendField<'_>, charset: &'static CharsetInfo) {
        self.types.push((field.field_type, field.flags));
        let column = self.describe(field, charset);
        let names = (!self.compact_metadata).then_some(ColumnNames {
            name: field.col_name,
            original_name: field.org_col_name,
            table: field.table_name,
            original_table: field.org_table_name,
            schema: field.db_name,
            catalog: b"def",
        });
        self.proto().add_column(&ColumnInfo { names, ..column });
    }

    fn end_result_metadata(&mut self, thd: &mut Thd, server_status: u32, _: u32) -> Result<(), Reported> {
        if self.kind != Kind::Stmt && server_status & SERVER_PS_OUT_PARAMS != 0 {
            self.proto().send_result_fetch_done_more_out_params();
        }
        self.handle_fetch_done_more_results(server_status);
        self.handle_ok_received = false;
        let proto = self.proto();
        proto.send_columns();
        match proto.try_flush() {
            true => Ok(()),
            false => Err(write_failed(thd)),
        }
    }

    fn start_row(&mut self) {
        self.proto().start_row();
    }

    fn end_row(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let proto = self.proto();
        if !proto.send_row() {
            return Err(write_failed(thd));
        }
        proto.send_queued_notices(true);
        Ok(())
    }

    fn abort_row(&mut self) {
        self.proto().abort_row();
    }

    fn get_null(&mut self) {
        self.proto().field_null();
    }

    fn get_integer(&mut self, value: i64) {
        self.get_longlong(value, true);
    }

    /// The description of the column decides whether the number has a sign.
    fn get_longlong(&mut self, value: i64, is_unsigned: bool) {
        let (field_type, flags) = self.column_type();
        if !is_unsigned || flags & UNSIGNED_FLAG == 0 {
            return self.proto().field_signed_longlong(value);
        }
        let value = value as u64;
        let value = if field_type == FieldType::Tiny {
            value & 0xFF
        } else {
            value
        };
        self.proto().field_unsigned_longlong(value);
    }

    fn get_decimal(&mut self, value: &MyDecimal) {
        let mut text = [0; 200];
        let (_, length) = decimal2string(value, &mut text, 0, 0);
        self.proto().field_decimal(&text[..length]);
    }

    fn get_double(&mut self, value: f64, _: u32) {
        match self.column_type().0 {
            FieldType::Float => self.proto().field_float(value as f32),
            _ => self.proto().field_double(value),
        }
    }

    fn get_date(&mut self, value: &MysqlTime) {
        self.proto().field_date(value);
    }

    fn get_time(&mut self, value: &MysqlTime, _: u32) {
        self.proto().field_time(value);
    }

    fn get_datetime(&mut self, value: &MysqlTime, _: u32) {
        self.proto().field_datetime(value);
    }

    fn get_string(&mut self, value: &[u8], charset: &'static CharsetInfo) {
        let (field_type, flags) = self.column_type();
        match field_type {
            FieldType::Newdecimal => self.proto().field_decimal(value),
            FieldType::Bit => self.proto().field_bit(value),
            FieldType::Set => self.send_text(value, charset, Encoder::field_set),
            FieldType::String if flags & SET_FLAG != 0 => self.send_text(value, charset, Encoder::field_set),
            _ => self.send_text(value, charset, Encoder::field_string),
        }
    }

    fn handle_ok(&mut self, status: u32, warnings: u32, rows: u64, id: u64, message: &[u8]) {
        self.info.set_eof(status);
        match self.kind {
            Kind::Cursor => {
                self.handle_cursor_ok(status);
                let got_eof = self.info.got_eof;
                self.info.set_ok(status, warnings, rows, id, message);
                self.info.got_eof = got_eof;
                return;
            }
            Kind::Stmt | Kind::Prepare { .. } => self.handle_out_param_in_handle_ok(status),
            Kind::Crud | Kind::Plain => {}
        }
        if self.sent_result && status & SERVER_MORE_RESULTS_EXISTS == 0 {
            self.wait_for_fetch_done = false;
            self.proto().send_result_fetch_done();
        }
        if !self.handle_ok_received && !self.wait_for_fetch_done {
            self.info.set_ok(status, warnings, rows, id, message);
            if self.try_send_notices() {
                self.proto().send_exec_ok();
            }
        }
    }

    fn handle_error(&mut self, error: u32, message: &[u8], sqlstate: &[u8; 5]) {
        if std::mem::take(&mut self.handle_ok_received) {
            self.proto().send_result_fetch_done_more_results();
        }
        self.info.set_error(error, message, sqlstate);
    }
}
