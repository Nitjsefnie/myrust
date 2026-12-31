// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cursor.cc (Materialized_cursor, Query_result_materialize).

//! The rows of a cursor: all are read when it is opened.
//! shortcut: they are kept in memory, take a temporary table once `query` makes them with files.

use item::{CachedValue, EvalContext, ItemBase, ItemId, Items};
use query::QueryResult;
use session::{Reported, Thd};
use std::rc::Rc;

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
