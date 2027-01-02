// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cursor.cc (Materialized_cursor, Query_result_materialize).

//! The rows of a cursor: all are read when it is opened, into a temporary table.

use errors::{ER_STMT_HAS_NO_OPEN_CURSOR, HaError};
use handler::{FieldType, Table, TableShare, close_tmp_table};
use item::{EvalContext, ItemId, Items, TableId};
use protocol::{Protocol, SEND_NUM_ROWS, SendField, make_send_field};
use query::{QueryResult, Resolver, send_row};
use session::{Reported, SERVER_STATUS_CURSOR_EXISTS, SERVER_STATUS_LAST_ROW_SENT, Slot, Thd};
use std::sync::Arc;

/// `Query_result_materialize`. With a client behind it COM_STMT_EXECUTE describes the columns, which are those of the table.
pub struct QueryResultMaterialize<'a> {
    client: Option<&'a mut Protocol>,
    table: TableId,
    share: Arc<TableShare>,
    first: usize,
}

impl QueryResultMaterialize<'_> {
    /// `table`: one from `Resolver::new_table_of_rows`
    pub fn new<'a>(r: &Resolver, client: Option<&'a mut Protocol>, table: TableId) -> QueryResultMaterialize<'a> {
        QueryResultMaterialize {
            client,
            table,
            share: r.tables[table].share.clone(),
            first: r.tables[table].hidden_field_count.into(),
        }
    }
}

fn is_visible(items: &Items, field: ItemId) -> bool {
    !items[field].base.hidden
}

impl QueryResult for QueryResultMaterialize<'_> {
    /// `Materialized_cursor::send_result_set_metadata`
    fn send_result_set_metadata(
        &mut self,
        thd: &mut Thd,
        items: &Items,
        fields: &[ItemId],
        _: u32,
    ) -> Result<(), Reported> {
        let Some(protocol) = &mut self.client else {
            return Ok(());
        };
        thd.result_set_started = true;
        let visible: Vec<ItemId> = fields.iter().copied().filter(|&f| is_visible(items, f)).collect();
        let columns: Vec<_> = (self.share.fields[self.first..].iter().zip(&visible))
            .map(|(field, &item)| {
                let own = SendField {
                    table_name: items.make_field(item).table_name,
                    ..make_send_field(field)
                };
                let is_text = field.is_str() && field.field_type() != FieldType::Json;
                let charset = is_text.then_some(field.charset);
                (own, charset.unwrap_or(strings::my_charset_bin))
            })
            .collect();
        protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS)
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        let items = cx.items;
        let visible: Vec<ItemId> = fields.iter().copied().filter(|&f| is_visible(items, f)).collect();
        send_row(cx, self.table, &visible)
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        thd.check_error()?;
        if self.client.is_some() {
            thd.result_set_started = false;
            thd.my_eof();
        }
        Ok(())
    }
}

/// What COM_STMT_EXECUTE wants, and what it and OPEN get
#[derive(Default)]
pub struct CursorWish {
    pub wanted: bool,
    pub made: Option<Box<Table>>,
}

impl Slot for CursorWish {}

/// `Materialized_cursor::open`
pub fn open(thd: &mut Thd, mut table: Box<Table>) -> Result<Box<Table>, Reported> {
    if let Err(error) = table.ha_rnd_init(thd, true) {
        let reported = table.print_error(thd, error);
        close_tmp_table(thd, &mut table);
        return Err(reported);
    }
    thd.server_status |= SERVER_STATUS_CURSOR_EXISTS;
    Ok(table)
}

/// `Materialized_cursor::fetch` of one row, into `record[0]`. After the last one, and after an error, the table is closed.
pub fn read_row(thd: &mut Thd, cursor: &mut Option<Box<Table>>) -> Result<bool, Reported> {
    let Some(table) = cursor else {
        return Ok(false);
    };
    let result = match table.ha_rnd_next(thd) {
        Ok(()) => return Ok(true),
        Err(HaError::END_OF_FILE) => {
            thd.server_status |= SERVER_STATUS_LAST_ROW_SENT;
            Ok(false)
        }
        Err(error) => Err(table.print_error(thd, error)),
    };
    close(thd, cursor);
    result
}

/// `Materialized_cursor::close`
pub fn close(thd: &mut Thd, cursor: &mut Option<Box<Table>>) {
    if let Some(mut table) = cursor.take() {
        close_tmp_table(thd, &mut table);
    }
}

/// `mysqld_stmt_fetch`: gives the table back while it may have more rows.
pub fn fetch(
    thd: &mut Thd,
    protocol: &mut Protocol,
    mut cursor: Option<Box<Table>>,
    stmt_id: u32,
    num_rows: u32,
) -> Option<Box<Table>> {
    let Some(table) = &cursor else {
        thd.my_error(ER_STMT_HAS_NO_OPEN_CURSOR, &[stmt_id.into()]);
        return None;
    };
    let (share, first) = (table.share.clone(), usize::from(table.hidden_field_count));
    let fields = &share.fields[first..];
    protocol.resume_rows(thd, fields.len());
    for _ in 0..num_rows {
        match read_row(thd, &mut cursor) {
            Ok(true) => {}
            Ok(false) => {
                thd.my_eof();
                return None;
            }
            Err(_) => return None,
        }
        protocol.start_row();
        let row = &cursor.as_ref()?.record[0];
        let stored = fields
            .iter()
            .try_for_each(|field| protocol.store_field(thd, field, row));
        if stored.and_then(|()| protocol.end_row(thd)).is_err() {
            return cursor;
        }
        thd.sent_row_count += 1;
    }
    thd.server_status |= SERVER_STATUS_CURSOR_EXISTS;
    thd.my_eof();
    cursor
}
