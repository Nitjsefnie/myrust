// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/command_delegate.h, plugin/x/src/callback_command_delegate.cc,
// plugin/x/src/buffering_command_delegate.cc, plugin/x/src/sql_data_result.cc.

//! What a command of the server answers, for the plugin itself: how it ended, and its rows in memory.

use crate::xpl_error::{ErrorCode, Result};
use errors::ER_DATA_OUT_OF_RANGE;
use handler::FieldType;
use mysys::{MyDecimal, MysqlTime};
use protocol::mysql_com::CLIENT_DEPRECATE_EOF;
use protocol::{CommandCallbacks, SendField};
use session::{Reported, SERVER_MORE_RESULTS_EXISTS, SERVER_PS_OUT_PARAMS, Thd};
use strings::CharsetInfo;

/// `Command_delegate::Info`, and the error
#[derive(Clone, Debug, Default)]
pub struct Info {
    pub affected_rows: u64,
    pub last_insert_id: u64,
    pub num_warnings: u32,
    pub message: Vec<u8>,
    pub server_status: u32,
    pub error: Option<ErrorCode>,
    /// Nothing comes after it.
    pub got_eof: bool,
}

impl Info {
    /// `call_handle_ok`, `Command_delegate::handle_ok`
    pub fn set_ok(&mut self, status: u32, warnings: u32, affected_rows: u64, last_insert_id: u64, message: &[u8]) {
        self.set_eof(status);
        self.server_status = status;
        self.num_warnings = warnings;
        self.affected_rows = affected_rows;
        self.last_insert_id = last_insert_id;
        self.message = message.to_vec();
    }

    pub fn set_eof(&mut self, status: u32) {
        self.got_eof |= status & (SERVER_MORE_RESULTS_EXISTS | SERVER_PS_OUT_PARAMS) == 0;
    }

    pub fn set_error(&mut self, error: u32, message: &[u8], sqlstate: &[u8; 5]) {
        self.error = Some(ErrorCode {
            error,
            message: message.to_vec(),
            sql_state: *sqlstate,
            is_fatal: false,
        });
    }
}

/// Who runs commands needs to know how they ended.
pub trait CommandDelegate: CommandCallbacks {
    fn info(&self) -> &Info;
    /// Before each command
    fn reset(&mut self);
}

/// `Field_value`
#[derive(Clone, Debug, PartialEq)]
pub enum FieldValue {
    Null,
    Integer(i64, bool),
    Double(f64),
    String(Vec<u8>),
    /// A decimal or a time, which the plugin never asks for
    Other,
}

/// `Collect_resultset`: every row. The plugin's own questions have few.
#[derive(Debug, Default)]
pub struct CollectDelegate {
    pub info: Info,
    pub types: Vec<FieldType>,
    pub rows: Vec<Vec<FieldValue>>,
}

impl CollectDelegate {
    fn add(&mut self, value: FieldValue) {
        if let Some(row) = self.rows.last_mut() {
            row.push(value);
        }
    }
}

impl CommandDelegate for CollectDelegate {
    fn info(&self) -> &Info {
        &self.info
    }
    fn reset(&mut self) {
        *self = CollectDelegate::default();
    }
}

impl CommandCallbacks for CollectDelegate {
    fn is_text(&self) -> bool {
        true
    }
    fn get_client_capabilities(&self) -> u32 {
        CLIENT_DEPRECATE_EOF
    }
    fn start_result_metadata(
        &mut self,
        _: &mut Thd,
        _: usize,
        _: u32,
        _: Option<&'static CharsetInfo>,
    ) -> std::result::Result<(), Reported> {
        self.types.clear();
        Ok(())
    }
    fn field_metadata(&mut self, field: &SendField<'_>, _: &'static CharsetInfo) {
        self.types.push(field.field_type);
    }
    fn end_result_metadata(&mut self, _: &mut Thd, _: u32, _: u32) -> std::result::Result<(), Reported> {
        Ok(())
    }
    fn start_row(&mut self) {
        self.rows.push(Vec::new());
    }
    fn end_row(&mut self, _: &mut Thd) -> std::result::Result<(), Reported> {
        Ok(())
    }
    fn abort_row(&mut self) {}
    fn get_null(&mut self) {
        self.add(FieldValue::Null);
    }
    fn get_integer(&mut self, value: i64) {
        self.add(FieldValue::Integer(value, false));
    }
    fn get_longlong(&mut self, value: i64, is_unsigned: bool) {
        self.add(FieldValue::Integer(value, is_unsigned));
    }
    fn get_decimal(&mut self, _: &MyDecimal) {
        self.add(FieldValue::Other);
    }
    fn get_double(&mut self, value: f64, _: u32) {
        self.add(FieldValue::Double(value));
    }
    fn get_date(&mut self, _: &MysqlTime) {
        self.add(FieldValue::Other);
    }
    fn get_time(&mut self, _: &MysqlTime, _: u32) {
        self.add(FieldValue::Other);
    }
    fn get_datetime(&mut self, _: &MysqlTime, _: u32) {
        self.add(FieldValue::Other);
    }
    fn get_string(&mut self, value: &[u8], _: &'static CharsetInfo) {
        self.add(FieldValue::String(value.to_vec()));
    }
    fn handle_ok(&mut self, status: u32, warnings: u32, rows: u64, id: u64, message: &[u8]) {
        self.info.set_ok(status, warnings, rows, id, message);
    }
    fn handle_error(&mut self, error: u32, message: &[u8], sqlstate: &[u8; 5]) {
        self.info.set_error(error, message, sqlstate);
    }
}

fn out_of_range(message: impl Into<Vec<u8>>) -> ErrorCode {
    ErrorCode::new(ER_DATA_OUT_OF_RANGE, message)
}

/// `Sql_data_result`: the values of a row, one after the other, each in the type it should have.
pub struct RowReader<'a> {
    row: &'a [FieldValue],
    types: &'a [FieldType],
    index: usize,
}

impl CollectDelegate {
    pub fn row(&self, number: usize) -> Result<RowReader<'_>> {
        let row = self.rows.get(number).ok_or_else(|| {
            out_of_range(match self.rows.is_empty() {
                true => "Resultset doesn't contain data",
                false => "No more rows in resultset",
            })
        })?;
        Ok(RowReader {
            row,
            types: &self.types,
            index: 0,
        })
    }
}

impl<'a> RowReader<'a> {
    fn next(&mut self, types: &[FieldType]) -> Result<&'a FieldValue> {
        let index = self.index;
        let (Some(value), Some(field_type)) = (self.row.get(index), self.types.get(index)) else {
            let last = self.row.len().wrapping_sub(1) as u32;
            return Err(out_of_range(format!(
                "Field index of of range. Request index: {index}, last index: {last}"
            )));
        };
        if !types.contains(field_type) {
            let number = *field_type as u32;
            return Err(out_of_range(format!(
                "Invalid column type ({number}) for index {index}"
            )));
        }
        self.index += 1;
        Ok(value)
    }

    pub fn integer(&mut self) -> Result<i64> {
        match self.next(&[FieldType::Longlong])? {
            FieldValue::Integer(value, _) => Ok(*value),
            _ => Err(out_of_range("Null values received")),
        }
    }

    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.integer()? != 0)
    }

    pub fn string(&mut self) -> Result<Option<&'a [u8]>> {
        use FieldType::*;
        match self.next(&[Varchar, String, MediumBlob, Blob, Vector, LongBlob])? {
            FieldValue::String(value) => Ok(Some(value)),
            _ => Ok(None),
        }
    }
}
