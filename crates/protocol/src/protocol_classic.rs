// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/protocol_classic.cc, sql/protocol_classic.h, sql/sql_class.cc (THD::send_…).

//! `Protocol`: result sets and the packets that end a command. `Protocol_text` and `Protocol_binary` are one type here
//! that knows which it is.

use crate::mysql_com::*;
use crate::net_serv::{Net, NetErrorState};
use crate::protocol_callback::CommandCallbacks;
use error_log::{ERROR_LEVEL, log_err};
use errors::EE_NET_SEND_ERROR_IN_BOOTSTRAP;
use handler::FieldType;
use mysys::decimal::decimal2string;
use mysys::dtoa::{DECIMAL_NOT_SPECIFIED, FLOATING_POINT_BUFFER, GcvtArg, my_fcvt, my_gcvt};
use mysys::int2str::longlong10_to_str;
use mysys::my_decimal::DECIMAL_MAX_STR_LENGTH;
use mysys::my_time::{MAX_DATE_STRING_REP_LENGTH, my_date_to_str, my_datetime_to_str, my_time_to_str};
use mysys::{MyDecimal, MysqlTime};
use session::{DiagnosticsStatus, EnumServerCommand, MYSQL_ERRMSG_SIZE, Reported, Thd};
use session::{SERVER_MORE_RESULTS_EXISTS, SERVER_PS_OUT_PARAMS};
use strings::{
    CharsetInfo, MY_CS_ILSEQ, MY_CS_ILUNI, SqlString, copy_and_convert, my_charset_bin, my_charset_same,
    my_charset_utf8mb3_general_ci,
};

/// `enum_protocol_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolType {
    /// Every value is text: COM_QUERY.
    Text,
    /// Numbers and times have a form of their own: COM_STMT_EXECUTE.
    Binary,
    /// No packets: a [`CommandCallbacks`] gets each value. `Protocol::with_callbacks` makes it.
    Callback,
}

// Flags of `start_result_metadata`.
/// The number of the columns comes first.
pub const SEND_NUM_ROWS: u32 = 1;
/// Each column has its default behind it: COM_FIELD_LIST.
pub const SEND_DEFAULTS: u32 = 2;
/// An EOF packet follows the columns, for a client that still wants one.
pub const SEND_EOF: u32 = 4;

const RESULTSET_METADATA_FULL: u64 = 1;

/// `Send_field`: the description of a column. Names are in `system_charset_info`.
#[derive(Clone, Copy, Debug)]
pub struct SendField<'a> {
    pub db_name: &'a [u8],
    pub table_name: &'a [u8],
    pub org_table_name: &'a [u8],
    pub col_name: &'a [u8],
    pub org_col_name: &'a [u8],
    /// In bytes of the column's own character set.
    pub length: u32,
    /// `NOT_NULL_FLAG` and so on; the client sees the low 16 bits.
    pub flags: u32,
    pub decimals: u32,
    pub field_type: FieldType,
}

pub struct Protocol {
    pub net: Net,
    client_capabilities: u32,
    protocol_type: ProtocolType,
    /// The row or column being made.
    packet: Vec<u8>,
    /// `field_pos`, `field_count`: which value of the row is next.
    field_pos: usize,
    field_count: usize,
    /// The bytes of the null bits of a binary row.
    bit_fields: usize,
    send_metadata: bool,
    sending_flags: u32,
    /// What text is converted to; `None` sends it as it is.
    result_cs: Option<&'static CharsetInfo>,
    /// `convert`, and the text of a SET or BIT: their memory is used again for the next row.
    convert: Vec<u8>,
    pub(crate) field_text: SqlString,
    /// With `ProtocolType::Callback` only
    pub(crate) callbacks: Option<Box<dyn CommandCallbacks>>,
}

/// `convert_error_message`: what the client's character set does not have is written as `\0159`.
fn convert_error_message(out: &mut Vec<u8>, mut from: &[u8], from_cs: &CharsetInfo, to_cs: &CharsetInfo) {
    let end = out.len() + MYSQL_ERRMSG_SIZE - 1;
    while !from.is_empty() {
        let (read, mut wc) = from_cs.mb_wc(from);
        match read {
            1.. if wc == 0 => break,
            1.. => from = &from[read as usize..],
            MY_CS_ILSEQ => {
                wc = from[0] as u32;
                from = &from[1..];
            }
            _ => break,
        }
        let mut character = [0; 8];
        match to_cs.wc_mb(wc, &mut character) {
            n @ 1.. if out.len() + n as usize <= end => out.extend_from_slice(&character[..n as usize]),
            MY_CS_ILUNI => {
                let length = if wc <= 0xFFFF { 6 } else { 9 };
                if out.len() + length >= end {
                    break;
                }
                let text = if wc <= 0xFFFF {
                    format!("\\{wc:04X}")
                } else {
                    format!("\\+{wc:06X}")
                };
                out.extend_from_slice(text.as_bytes());
            }
            _ => break,
        }
    }
}

impl Protocol {
    /// Without a connection in `net`, everything sent is dropped: for statements that the server runs itself.
    pub fn new(net: Net) -> Protocol {
        Protocol {
            net,
            client_capabilities: 0,
            protocol_type: ProtocolType::Text,
            packet: Vec::new(),
            field_pos: 0,
            field_count: 0,
            bit_fields: 0,
            send_metadata: false,
            sending_flags: 0,
            result_cs: None,
            convert: Vec::new(),
            field_text: SqlString::default(),
            callbacks: None,
        }
    }

    pub fn protocol_type(&self) -> ProtocolType {
        self.protocol_type
    }

    /// Callbacks get the values of both kinds of commands.
    pub fn set_protocol_type(&mut self, protocol_type: ProtocolType) {
        if self.callbacks.is_none() {
            self.protocol_type = protocol_type;
        }
    }

    pub fn get_client_capabilities(&self) -> u32 {
        self.client_capabilities
    }

    pub fn set_client_capabilities(&mut self, capabilities: u32) {
        self.client_capabilities = capabilities;
    }

    pub fn add_client_capability(&mut self, capability: u32) {
        self.client_capabilities |= capability;
    }

    pub fn remove_client_capability(&mut self, capability: u32) {
        self.client_capabilities &= !capability;
    }

    pub fn has_client_capability(&self, capability: u32) -> bool {
        self.client_capabilities & capability != 0
    }

    pub fn connection_alive(&self) -> bool {
        if let Some(callbacks) = &self.callbacks {
            return callbacks.connection_alive();
        }
        self.net.vio().is_some() && self.net.error != NetErrorState::Unusable
    }

    fn write_packet(&mut self, thd: &mut Thd, packet: &[u8]) -> Result<(), Reported> {
        self.net.write(packet).map_err(|e| e.report(thd))
    }

    pub fn flush(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        self.net.flush().map_err(|e| e.report(thd))
    }

    // Metadata.

    /// `THD::send_result_metadata`: the columns of a result set. `columns` gives each with the collation of its values.
    pub fn send_result_metadata<'a>(
        &mut self,
        thd: &mut Thd,
        columns: impl ExactSizeIterator<Item = (SendField<'a>, &'static CharsetInfo)>,
        flags: u32,
    ) -> Result<(), Reported> {
        let result_cs = thd.variables.character_set_results.get();
        self.start_result_metadata(thd, columns.len(), flags, result_cs)?;
        if thd.variables.resultset_metadata == RESULTSET_METADATA_FULL {
            for (field, charset) in columns {
                self.start_row();
                self.send_field_metadata(thd, &field, charset);
                self.end_row(thd)?;
            }
        }
        self.end_result_metadata(thd)
    }

    /// After it, for each column: `start_row`, `send_field_metadata`, `end_row`; then `end_result_metadata`.
    pub fn start_result_metadata(
        &mut self,
        thd: &mut Thd,
        num_cols: usize,
        flags: u32,
        result_cs: Option<&'static CharsetInfo>,
    ) -> Result<(), Reported> {
        self.bit_fields = (num_cols + 9) / 8;
        self.result_cs = result_cs;
        self.send_metadata = true;
        self.field_count = num_cols;
        self.sending_flags = flags;
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.start_result_metadata(thd, num_cols, flags, result_cs);
        }
        if flags & SEND_NUM_ROWS != 0 {
            let mut packet = Vec::with_capacity(10);
            // A client that can do without metadata is told first whether they come.
            net_store_length(&mut packet, num_cols as u64);
            if self.has_client_capability(CLIENT_OPTIONAL_RESULTSET_METADATA) {
                packet.push(thd.variables.resultset_metadata as u8);
            }
            self.write_packet(thd, &packet)?;
        }
        Ok(())
    }

    /// Describes one column. `item_charset` is the collation of its values: the length is told in bytes of the
    /// character set that they are converted to.
    pub fn send_field_metadata(&mut self, thd: &Thd, field: &SendField<'_>, item_charset: &'static CharsetInfo) {
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.field_metadata(field, item_charset);
        }
        let cs = my_charset_utf8mb3_general_ci;
        let field_type = match field.field_type {
            FieldType::Varchar => FieldType::VarString,
            t => t,
        };
        self.send_metadata = true;
        if self.has_client_capability(CLIENT_PROTOCOL_41) {
            let names = [
                b"def",
                field.db_name,
                field.table_name,
                field.org_table_name,
                field.col_name,
                field.org_col_name,
            ];
            for name in names {
                self.store_string(name, cs);
            }
            let (number, length) = match thd.variables.character_set_results.get() {
                Some(results) if item_charset != my_charset_bin => {
                    let blob = (FieldType::TinyBlob as u8..=FieldType::Blob as u8).contains(&(field_type as u8));
                    let per_char = if blob {
                        item_charset.mbminlen
                    } else {
                        item_charset.mbmaxlen
                    };
                    let chars = u64::from(field.length / per_char);
                    let bytes = chars * u64::from(results.mbmaxlen);
                    (results.number, u32::try_from(bytes).unwrap_or(u32::MAX))
                }
                _ => (item_charset.number, field.length),
            };
            self.packet.push(12);
            self.packet.extend_from_slice(&(number as u16).to_le_bytes());
            self.packet.extend_from_slice(&length.to_le_bytes());
            self.packet.push(field_type as u8);
            self.packet.extend_from_slice(&(field.flags as u16).to_le_bytes());
            self.packet.extend_from_slice(&[field.decimals as u8, 0, 0]);
        } else {
            self.store_string(field.table_name, cs);
            self.store_string(field.col_name, cs);
            self.packet.push(3);
            self.packet.extend_from_slice(&field.length.to_le_bytes()[..3]);
            self.packet.extend_from_slice(&[1, field_type as u8, 3]);
            self.packet.extend_from_slice(&(field.flags as u16).to_le_bytes());
            self.packet.push(field.decimals as u8);
        }
    }

    pub fn end_result_metadata(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        self.send_metadata = false;
        if let Some(callbacks) = &mut self.callbacks {
            let (status, warnings) = (thd.server_status, thd.da().current_statement_cond_count);
            return callbacks.end_result_metadata(thd, status, warnings);
        }
        if self.sending_flags & SEND_EOF != 0 && !self.has_client_capability(CLIENT_DEPRECATE_EOF) {
            let warnings = thd.da().current_statement_cond_count;
            return self.write_eof_packet(thd, warnings);
        }
        Ok(())
    }

    // Rows.

    /// The metadata of a binary result set are text all the same.
    fn is_text(&self) -> bool {
        self.send_metadata || self.protocol_type == ProtocolType::Text
    }

    pub fn start_row(&mut self) {
        self.packet.clear();
        self.field_pos = 0;
        if !self.is_text() {
            if let Some(callbacks) = &mut self.callbacks {
                return callbacks.start_row();
            }
            self.packet.resize(self.bit_fields + 1, 0);
        }
    }

    /// The row is not sent: evaluating it failed.
    pub fn abort_row(&mut self) {
        if let Some(callbacks) = &mut self.callbacks {
            callbacks.abort_row();
        }
    }

    pub fn end_row(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.protocol_type == ProtocolType::Callback {
            return match &mut self.callbacks {
                Some(callbacks) if !self.send_metadata => callbacks.end_row(thd),
                _ => Ok(()),
            };
        }
        self.net.write(&self.packet).map_err(|e| e.report(thd))
    }

    pub fn store_null(&mut self) {
        if self.is_text() {
            self.packet.push(251);
        } else if let Some(callbacks) = &mut self.callbacks {
            callbacks.get_null();
        } else {
            let bit = self.field_pos + 2;
            self.packet[bit / 8 + 1] |= 1 << (bit & 7);
        }
        self.field_pos += 1;
    }

    fn store_integer(&mut self, value: i64, unsigned: bool, zerofill: u32) {
        self.field_pos += 1;
        let mut text = [0; 21];
        let n = longlong10_to_str(value, &mut text, unsigned);
        self.store_zero_padded(&text[..n], zerofill);
    }

    /// `net_store_zero_padded_data`; 0 pads nothing.
    fn store_zero_padded(&mut self, text: &[u8], length: u32) {
        let zeros = (length as usize).saturating_sub(text.len());
        net_store_length(&mut self.packet, (zeros + text.len()) as u64);
        self.packet.resize(self.packet.len() + zeros, b'0');
        self.packet.extend_from_slice(text);
    }

    /// TINYINT. `zerofill` is the width of a ZEROFILL column in this and the next functions, 0 for others.
    pub fn store_tiny(&mut self, from: i64, zerofill: u32) {
        if self.is_text() {
            return self.store_integer(from, false, zerofill);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_integer(from);
        }
        self.store_bytes(&[from as u8]);
    }

    /// SMALLINT, YEAR
    pub fn store_short(&mut self, from: i64, zerofill: u32) {
        if self.is_text() {
            return self.store_integer(from, false, zerofill);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_integer(from);
        }
        self.store_bytes(&(from as u16).to_le_bytes());
    }

    /// MEDIUMINT, INT
    pub fn store_long(&mut self, from: i64, zerofill: u32) {
        if self.is_text() {
            return self.store_integer(from, false, zerofill);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_integer(from);
        }
        self.store_bytes(&(from as u32).to_le_bytes());
    }

    /// BIGINT
    pub fn store_longlong(&mut self, from: i64, unsigned_flag: bool, zerofill: u32) {
        if self.is_text() {
            return self.store_integer(from, unsigned_flag, zerofill);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_longlong(from, unsigned_flag);
        }
        self.store_bytes(&from.to_le_bytes());
    }

    #[inline]
    fn store_bytes(&mut self, bytes: &[u8]) {
        self.field_pos += 1;
        self.packet.extend_from_slice(bytes);
    }

    /// DECIMAL, as text in both protocols. `prec` and `dec` are 0 but for ZEROFILL.
    pub fn store_decimal(&mut self, d: &MyDecimal, prec: u32, dec: u32) {
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_decimal(d);
        }
        self.field_pos += 1;
        let mut text = [0; DECIMAL_MAX_STR_LENGTH + 1];
        let (_, n) = decimal2string(d, &mut text, prec as i32, dec as i32);
        net_store_data(&mut self.packet, &text[..n]);
    }

    /// Text or bytes; it is converted to the character set of the results, unless one of the two is `binary`.
    pub fn store_string(&mut self, from: &[u8], from_cs: &'static CharsetInfo) {
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_string(from, from_cs);
        }
        self.field_pos += 1;
        match self.result_cs {
            Some(cs) if !my_charset_same(from_cs, cs) && from_cs != my_charset_bin && cs != my_charset_bin => {
                self.convert.clear();
                copy_and_convert(&mut self.convert, cs, from, from_cs);
                net_store_data(&mut self.packet, &self.convert);
            }
            _ => net_store_data(&mut self.packet, from),
        }
    }

    /// `decimals` is `DECIMAL_NOT_SPECIFIED` for a column without a scale.
    pub fn store_float(&mut self, from: f32, decimals: u32, zerofill: u32) {
        if self.is_text() {
            return self.store_floating_point(from.into(), decimals, zerofill, GcvtArg::Float);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_double(from.into(), decimals);
        }
        self.store_bytes(&from.to_le_bytes());
    }

    pub fn store_double(&mut self, from: f64, decimals: u32, zerofill: u32) {
        if self.is_text() {
            return self.store_floating_point(from, decimals, zerofill, GcvtArg::Double);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_double(from, decimals);
        }
        self.store_bytes(&from.to_le_bytes());
    }

    fn store_floating_point(&mut self, value: f64, decimals: u32, zerofill: u32, arg: GcvtArg) {
        self.field_pos += 1;
        let mut text = [0; FLOATING_POINT_BUFFER];
        let (n, _) = if (decimals as i32) < DECIMAL_NOT_SPECIFIED {
            my_fcvt(value, decimals as i32, &mut text)
        } else {
            my_gcvt(value, arg, FLOATING_POINT_BUFFER, &mut text)
        };
        self.store_zero_padded(&text[..n], zerofill);
    }

    /// DATETIME, TIMESTAMP; `precision` is the number of digits of the fraction.
    pub fn store_datetime(&mut self, t: &MysqlTime, precision: u32) {
        self.field_pos += 1;
        if self.is_text() {
            let mut text = [0; MAX_DATE_STRING_REP_LENGTH];
            let length = my_datetime_to_str(t, &mut text, precision);
            return net_store_data(&mut self.packet, &text[..length]);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_datetime(t, precision);
        }
        let length = match () {
            () if t.second_part != 0 => 11,
            () if t.hour != 0 || t.minute != 0 || t.second != 0 => 7,
            () if t.year != 0 || t.month != 0 || t.day != 0 => 4,
            () => 0,
        };
        let mut b = [0; 12];
        b[0] = length;
        b[1..3].copy_from_slice(&(t.year as u16).to_le_bytes());
        b[3..8].copy_from_slice(&[t.month, t.day, t.hour, t.minute, t.second].map(|p| p as u8));
        b[8..].copy_from_slice(&t.second_part.to_le_bytes());
        self.packet.extend_from_slice(&b[..length as usize + 1]);
    }

    pub fn store_date(&mut self, t: &MysqlTime) {
        self.field_pos += 1;
        if self.is_text() {
            let mut text = [0; MAX_DATE_STRING_REP_LENGTH];
            let length = my_date_to_str(t, &mut text);
            return net_store_data(&mut self.packet, &text[..length]);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_date(t);
        }
        if (t.year, t.month, t.day) == (0, 0, 0) {
            return self.packet.push(0);
        }
        let year = (t.year as u16).to_le_bytes();
        self.packet
            .extend_from_slice(&[4, year[0], year[1], t.month as u8, t.day as u8]);
    }

    /// TIME; the hours may be more than 23.
    pub fn store_time(&mut self, t: &MysqlTime, precision: u32) {
        self.field_pos += 1;
        if self.is_text() {
            let mut text = [0; MAX_DATE_STRING_REP_LENGTH];
            let length = my_time_to_str(t, &mut text, precision);
            return net_store_data(&mut self.packet, &text[..length]);
        }
        if let Some(callbacks) = &mut self.callbacks {
            return callbacks.get_time(t, precision);
        }
        let length = match () {
            () if t.second_part != 0 => 12,
            () if t.hour != 0 || t.minute != 0 || t.second != 0 => 8,
            () => 0,
        };
        let mut b = [0; 13];
        b[0] = length;
        b[1] = t.neg.into();
        b[2..6].copy_from_slice(&(t.hour / 24).to_le_bytes());
        b[6..9].copy_from_slice(&[t.hour % 24, t.minute, t.second].map(|p| p as u8));
        b[9..].copy_from_slice(&t.second_part.to_le_bytes());
        self.packet.extend_from_slice(&b[..length as usize + 1]);
    }

    // The ends of a command.

    /// `THD::send_statement_status`: the packet for what stands in the diagnostics area, once. An error of the
    /// connection itself has nobody to be told to.
    pub fn send_statement_status(&mut self, thd: &mut Thd) {
        if thd.da().is_sent {
            return;
        }
        let warnings = thd.da().last_statement_cond_count;
        if self.callbacks.is_some() {
            self.tell_statement_status(thd, warnings);
            thd.da().is_sent = true;
            return;
        }
        let done = match thd.da().status.clone() {
            DiagnosticsStatus::Error(e) => self.send_error(thd, e.mysql_errno, &e.message_text, &e.sqlstate),
            DiagnosticsStatus::Eof => self.send_eof(thd, warnings),
            DiagnosticsStatus::Ok(ok) => {
                self.send_ok(thd, warnings, ok.affected_rows, ok.last_insert_id, &ok.message, false)
            }
            DiagnosticsStatus::Disabled => Ok(()),
            // No statement should end so.
            DiagnosticsStatus::Empty => self.send_ok(thd, 0, 0, 0, b"", false),
        };
        if done.is_ok() {
            thd.da().is_sent = true;
        }
    }

    /// `Protocol_callback::send_ok`, `send_eof`, `send_error`
    fn tell_statement_status(&mut self, thd: &mut Thd, warnings: u32) {
        let Some(callbacks) = &mut self.callbacks else { return };
        let status = thd.server_status;
        match &thd.da().status {
            DiagnosticsStatus::Error(e) => callbacks.handle_error(e.mysql_errno, &e.message_text, &e.sqlstate),
            DiagnosticsStatus::Eof => callbacks.handle_ok(status, warnings, 0, 0, b""),
            DiagnosticsStatus::Ok(ok) => {
                callbacks.handle_ok(status, warnings, ok.affected_rows, ok.last_insert_id, &ok.message)
            }
            DiagnosticsStatus::Disabled => {}
            DiagnosticsStatus::Empty => callbacks.handle_ok(status, 0, 0, 0, b""),
        }
        thd.changed_sysvars.clear();
    }

    /// `net_send_ok`; with `eof_identifier` it ends a result set. The state of the session (`CLIENT_SESSION_TRACK`) is
    /// not told yet.
    fn send_ok(
        &mut self,
        thd: &mut Thd,
        warnings: u32,
        affected_rows: u64,
        id: u64,
        message: &[u8],
        eof_identifier: bool,
    ) -> Result<(), Reported> {
        let eof = eof_identifier && self.has_client_capability(CLIENT_DEPRECATE_EOF);
        let mut packet = vec![if eof { 254 } else { 0 }];
        net_store_length(&mut packet, affected_rows);
        net_store_length(&mut packet, id);
        if self.has_client_capability(CLIENT_PROTOCOL_41) {
            packet.extend_from_slice(&(thd.server_status as u16).to_le_bytes());
            packet.extend_from_slice(&(warnings.min(65535) as u16).to_le_bytes());
        }
        if !message.is_empty() {
            net_store_data(&mut packet, message);
        }
        thd.changed_sysvars.clear();
        self.write_packet(thd, &packet)?;
        self.flush(thd)
    }

    fn send_eof(&mut self, thd: &mut Thd, warnings: u32) -> Result<(), Reported> {
        let command = thd.shared.command();
        let dump = matches!(
            command,
            EnumServerCommand::BinlogDump | EnumServerCommand::BinlogDumpGtid
        );
        if self.has_client_capability(CLIENT_DEPRECATE_EOF) && !dump {
            return self.send_ok(thd, warnings, 0, 0, b"", true);
        }
        self.write_eof_packet(thd, warnings)?;
        self.flush(thd)
    }

    /// The rows that come now are those of a result set whose metadata went before the last command.
    pub fn resume_rows(&mut self, thd: &Thd, num_cols: usize) {
        self.bit_fields = (num_cols + 9) / 8;
        self.field_count = num_cols;
        self.result_cs = thd.variables.character_set_results.get();
        self.send_metadata = false;
    }

    /// The texts of the row that comes now are sent in the character sets that they have.
    pub fn convert_nothing(&mut self) {
        self.result_cs = None;
    }

    /// The end of `send_parameters`: only a client without EOF packets is told that it was the result set of the OUT parameters.
    pub fn end_out_params(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if !self.has_client_capability(CLIENT_DEPRECATE_EOF) {
            return self.send_eof(thd, 0);
        }
        let (status, warnings) = (thd.server_status, thd.da().current_statement_cond_count);
        thd.server_status |= SERVER_PS_OUT_PARAMS | SERVER_MORE_RESULTS_EXISTS;
        let sent = self.send_ok(thd, warnings, 0, 0, b"", true);
        thd.server_status = status;
        sent
    }

    fn write_eof_packet(&mut self, thd: &mut Thd, warnings: u32) -> Result<(), Reported> {
        let mut packet = vec![254];
        if self.has_client_capability(CLIENT_PROTOCOL_41) {
            let mut status = thd.server_status;
            if thd.is_fatal_error {
                status &= !SERVER_MORE_RESULTS_EXISTS;
            }
            packet.extend_from_slice(&(warnings.min(65535) as u16).to_le_bytes());
            packet.extend_from_slice(&(status as u16).to_le_bytes());
        }
        self.write_packet(thd, &packet)
    }

    /// A stored procedure's result set broke off: the client gets its end, and the error later.
    pub fn end_partial_result_set(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.callbacks.is_some() {
            return Ok(());
        }
        self.write_eof_packet(thd, 0)?;
        self.flush(thd)
    }

    fn send_error(&mut self, thd: &mut Thd, errno: u32, text: &[u8], sqlstate: &[u8; 5]) -> Result<(), Reported> {
        if self.net.vio().is_none() && thd.is_bootstrap_system_thread() {
            log_err!(ERROR_LEVEL, EE_NET_SEND_ERROR_IN_BOOTSTRAP, errno, text);
        }
        let mut packet = vec![255];
        packet.extend_from_slice(&(errno as u16).to_le_bytes());
        if self.has_client_capability(CLIENT_PROTOCOL_41) {
            packet.push(b'#');
            packet.extend_from_slice(sqlstate);
        }
        let start = packet.len();
        match thd.variables.character_set_results.get() {
            Some(cs) if cs != my_charset_bin => {
                convert_error_message(&mut packet, text, my_charset_utf8mb3_general_ci, cs)
            }
            _ => packet.extend_from_slice(text),
        }
        packet.truncate(start + MYSQL_ERRMSG_SIZE - 1);
        self.write_packet(thd, &packet)?;
        self.flush(thd)
    }

    /// The answer to COM_STMT_PREPARE; the metadata of the parameters and of the columns follow.
    pub fn store_ps_status(
        &mut self,
        thd: &mut Thd,
        stmt_id: u32,
        column_count: u16,
        param_count: u16,
        cond_count: u64,
    ) -> Result<(), Reported> {
        if self.callbacks.is_some() {
            let warnings = cond_count.min(65535) as i64;
            return self.store_ps_status_row(thd, [stmt_id.into(), column_count.into(), param_count.into(), warnings]);
        }
        let mut packet = vec![0];
        packet.extend_from_slice(&stmt_id.to_le_bytes());
        packet.extend_from_slice(&column_count.to_le_bytes());
        packet.extend_from_slice(&param_count.to_le_bytes());
        packet.push(0);
        packet.extend_from_slice(&(cond_count as u16).to_le_bytes());
        if self.has_client_capability(CLIENT_OPTIONAL_RESULTSET_METADATA) {
            packet.push(thd.variables.resultset_metadata as u8);
        }
        self.write_packet(thd, &packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use strings::my_charset_latin1;

    #[test]
    fn an_error_message_is_converted() {
        let mut out = Vec::new();
        convert_error_message(
            &mut out,
            "Table 'é.ł😀' ".as_bytes(),
            my_charset_utf8mb3_general_ci,
            my_charset_latin1,
        );
        // Four bytes are no character of utf8mb3: each is taken as one.
        assert_eq!(out, b"Table '\xe9.\\0142\xf0\\009F\\0098\\0080' ");
    }
}
