// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/query_result.h, sql/query_result.cc, sql/sql_do.cc.

//! Where the rows of a query go.

use item::{EvalContext, ItemId, Items};
use protocol::Protocol;
use session::{Reported, Thd};
use strings::SqlString;

/// `Query_result`. `fields` are those of the select list, with the hidden ones.
pub trait QueryResult {
    /// `start_execution`
    fn start_execution(&mut self, _thd: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
    fn send_result_set_metadata(
        &mut self,
        thd: &mut Thd,
        items: &Items,
        fields: &[ItemId],
        flags: u32,
    ) -> Result<(), Reported>;
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported>;
    /// No further row is wanted.
    fn is_done(&self) -> bool {
        false
    }
    /// `send_eof`: after the last row.
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported>;
}

/// `Query_result_send`: to the client.
pub struct QueryResultSend<'a> {
    pub protocol: &'a mut Protocol,
    pub buffer: SqlString,
}

impl QueryResultSend<'_> {
    pub fn new(protocol: &mut Protocol) -> QueryResultSend<'_> {
        QueryResultSend {
            protocol,
            buffer: SqlString::default(),
        }
    }
}

impl QueryResult for QueryResultSend<'_> {
    fn send_result_set_metadata(
        &mut self,
        thd: &mut Thd,
        items: &Items,
        fields: &[ItemId],
        flags: u32,
    ) -> Result<(), Reported> {
        thd.result_set_started = true;
        items.send_result_metadata(thd, self.protocol, fields, flags)
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        cx.thd.sent_row_count += 1;
        cx.send_result_set_row(self.protocol, fields, &mut self.buffer)
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        thd.check_error()?;
        thd.result_set_started = false;
        thd.my_eof();
        Ok(())
    }
}

/// `Query_result_do`: nowhere, but every value is computed.
pub struct QueryResultDo;

impl QueryResult for QueryResultDo {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        for &field in fields.iter().filter(|&&f| !cx.items[f].base.hidden) {
            cx.val_native(field)?;
        }
        Ok(())
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        thd.check_error()?;
        thd.my_ok(0, 0, b"");
        Ok(())
    }
}
