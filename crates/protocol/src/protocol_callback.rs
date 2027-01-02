// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/protocol_callback.cc, include/mysql/service_command.h (st_command_service_cbs).

//! A client that is no connection: who runs a command for somebody else (the X plugin) gets its results as calls. A [`Protocol`] with
//! such a client sends no packets, and hands each value on in the type in which the statement has it.

use crate::{Net, Protocol, ProtocolType, SendField};
use handler::FieldType;
use mysys::{MyDecimal, MysqlTime};
use session::{Reported, Thd};
use std::any::Any;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci};

/// `st_command_service_cbs`. A function that can fail says why in the diagnostics area, and the statement ends.
pub trait CommandCallbacks: Any + Send {
    /// `CS_TEXT_REPRESENTATION`: the columns of tables come as text, whatever their type.
    fn is_text(&self) -> bool;
    /// `CLIENT_…`
    fn get_client_capabilities(&self) -> u32;
    /// `result_cs` is what text should be converted to, which is left to this side.
    fn start_result_metadata(
        &mut self,
        thd: &mut Thd,
        num_cols: usize,
        flags: u32,
        result_cs: Option<&'static CharsetInfo>,
    ) -> Result<(), Reported>;
    fn field_metadata(&mut self, field: &SendField<'_>, charset: &'static CharsetInfo);
    fn end_result_metadata(&mut self, thd: &mut Thd, server_status: u32, warn_count: u32) -> Result<(), Reported>;
    fn start_row(&mut self);
    fn end_row(&mut self, thd: &mut Thd) -> Result<(), Reported>;
    fn abort_row(&mut self);
    fn get_null(&mut self);
    /// TINYINT, SMALLINT, MEDIUMINT, INT, YEAR
    fn get_integer(&mut self, value: i64);
    fn get_longlong(&mut self, value: i64, is_unsigned: bool);
    fn get_decimal(&mut self, value: &MyDecimal);
    /// FLOAT too
    fn get_double(&mut self, value: f64, decimals: u32);
    fn get_date(&mut self, value: &MysqlTime);
    fn get_time(&mut self, value: &MysqlTime, decimals: u32);
    fn get_datetime(&mut self, value: &MysqlTime, decimals: u32);
    fn get_string(&mut self, value: &[u8], charset: &'static CharsetInfo);
    /// The end of a statement, and of a result set.
    fn handle_ok(
        &mut self,
        server_status: u32,
        warn_count: u32,
        affected_rows: u64,
        last_insert_id: u64,
        message: &[u8],
    );
    fn handle_error(&mut self, sql_errno: u32, err_msg: &[u8], sqlstate: &[u8; 5]);
    /// Somebody is there who gets the result.
    fn connection_alive(&self) -> bool {
        true
    }
}

impl Protocol {
    /// `Protocol_callback`. [`Protocol::into_callbacks`] gives the callbacks back.
    pub fn with_callbacks(net: Net, callbacks: Box<dyn CommandCallbacks>) -> Protocol {
        let mut protocol = Protocol::new(net);
        protocol.set_client_capabilities(callbacks.get_client_capabilities());
        protocol.set_protocol_type(ProtocolType::Callback);
        protocol.callbacks = Some(callbacks);
        protocol
    }

    pub fn into_callbacks(self) -> Option<Box<dyn CommandCallbacks>> {
        self.callbacks
    }

    /// `store_ps_status`: a row of four numbers, of which the first is the number of the statement.
    pub(crate) fn store_ps_status_row(&mut self, thd: &mut Thd, numbers: [i64; 4]) -> Result<(), Reported> {
        const NAMES: [&[u8]; 4] = [b"stmt_id", b"column_no", b"param_no", b"warning_no"];
        let column = |name| SendField {
            db_name: b"",
            table_name: b"",
            org_table_name: b"",
            col_name: name,
            org_col_name: b"",
            length: 32 * 3,
            flags: 0,
            decimals: 0,
            field_type: FieldType::VarString,
        };
        let columns = NAMES.iter().map(|name| (column(*name), my_charset_utf8mb3_general_ci));
        self.send_result_metadata(thd, columns, crate::SEND_NUM_ROWS | crate::SEND_EOF)?;
        self.start_row();
        for number in numbers {
            self.store_long(number, 0);
        }
        self.end_row(thd)
    }
}
