// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cursor.cc (Materialized_cursor, Query_result_materialize).

//! The rows of a cursor: all are read when it is opened. Those of a stored program are values, those of the protocol lie in a temporary table.
//! shortcut: the former are kept in memory, take a `ClientCursor` when programs with cursors over large tables need more than there is.

use errors::{ER_STMT_HAS_NO_OPEN_CURSOR, HaError};
use handler::{FieldType, Table, TableShare, close_tmp_table};
use item::{CachedValue, EvalContext, ItemBase, ItemId, Items, TableId};
use protocol::{Protocol, SEND_NUM_ROWS, SendField, make_send_field};
use query::{QueryResult, Resolver, send_row};
use session::{Reported, SERVER_STATUS_CURSOR_EXISTS, SERVER_STATUS_LAST_ROW_SENT, Slot, Thd};
use std::rc::Rc;
use std::sync::Arc;

/// `Materialized_cursor`
pub struct MaterializedCursor {
    /// The types of the columns.
    pub columns: Rc<[ItemBase]>,
    pub rows: std::vec::IntoIter<Vec<CachedValue>>,
}

/// `Query_result_materialize`
#[derive(Default)]
pub struct QueryResultMaterialize {
    columns: Vec<ItemBase>,
    rows: Vec<Vec<CachedValue>>,
}

impl QueryResultMaterialize {
    pub fn into_cursor(self) -> MaterializedCursor {
        MaterializedCursor {
            columns: self.columns.into(),
            rows: self.rows.into_iter(),
        }
    }
}

impl QueryResult for QueryResultMaterialize {
    fn send_result_set_metadata(
        &mut self,
        _: &mut Thd,
        items: &Items,
        fields: &[ItemId],
        _: u32,
    ) -> Result<(), Reported> {
        let visible = fields.iter().filter(|&&f| !items[f].base.hidden);
        self.columns = visible.map(|&f| items[f].base.clone()).collect();
        Ok(())
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        let items = cx.items;
        let visible = fields.iter().filter(|&&f| !items[f].base.hidden);
        self.rows
            .push(visible.map(|&f| cx.val_native(f)).collect::<Result<_, _>>()?);
        cx.thd.check_error()
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        thd.check_error()
    }
}

/// `Query_result_materialize` with a `Query_fetch_protocol_binary`: COM_STMT_EXECUTE describes the columns, which are those of the table, and the rows
/// wait in it.
pub struct ClientCursor<'a> {
    pub protocol: &'a mut Protocol,
    table: TableId,
    share: Arc<TableShare>,
    first: usize,
}

impl ClientCursor<'_> {
    /// `table`: one from `Resolver::new_table_of_rows`
    pub fn new<'a>(r: &Resolver, protocol: &'a mut Protocol, table: TableId) -> ClientCursor<'a> {
        ClientCursor {
            protocol,
            table,
            share: r.tables[table].share.clone(),
            first: r.tables[table].hidden_field_count.into(),
        }
    }
}

fn is_visible(items: &Items, field: ItemId) -> bool {
    !items[field].base.hidden
}

impl QueryResult for ClientCursor<'_> {
    /// `Materialized_cursor::send_result_set_metadata`
    fn send_result_set_metadata(
        &mut self,
        thd: &mut Thd,
        items: &Items,
        fields: &[ItemId],
        _: u32,
    ) -> Result<(), Reported> {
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
        self.protocol
            .send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS)
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        let items = cx.items;
        let visible: Vec<ItemId> = fields.iter().copied().filter(|&f| is_visible(items, f)).collect();
        send_row(cx, self.table, &visible)
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        thd.check_error()?;
        thd.result_set_started = false;
        thd.my_eof();
        Ok(())
    }
}

/// What COM_STMT_EXECUTE wants, and what it gets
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

/// `mysqld_stmt_fetch`, `Materialized_cursor::fetch`: gives the table back while it may have more rows.
pub fn fetch(
    thd: &mut Thd,
    protocol: &mut Protocol,
    table: Option<Box<Table>>,
    stmt_id: u32,
    num_rows: u32,
) -> Option<Box<Table>> {
    let Some(mut table) = table else {
        thd.my_error(ER_STMT_HAS_NO_OPEN_CURSOR, &[stmt_id.into()]);
        return None;
    };
    let share = table.share.clone();
    let fields = &share.fields[usize::from(table.hidden_field_count)..];
    protocol.resume_rows(thd, fields.len());
    for _ in 0..num_rows {
        match table.ha_rnd_next(thd) {
            Ok(()) => {}
            Err(HaError::END_OF_FILE) => {
                thd.server_status |= SERVER_STATUS_LAST_ROW_SENT;
                thd.my_eof();
                close_tmp_table(thd, &mut table);
                return None;
            }
            Err(error) => {
                table.print_error(thd, error);
                close_tmp_table(thd, &mut table);
                return None;
            }
        }
        protocol.start_row();
        let row = &table.record[0];
        let stored = fields
            .iter()
            .try_for_each(|field| protocol.store_field(thd, field, row));
        if stored.and_then(|()| protocol.end_row(thd)).is_err() {
            return Some(table);
        }
        thd.sent_row_count += 1;
    }
    thd.server_status |= SERVER_STATUS_CURSOR_EXISTS;
    thd.my_eof();
    Some(table)
}
