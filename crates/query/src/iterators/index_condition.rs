// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_index_cond).

//! Index condition pushdown: the engine asks for a condition on the columns of an index before it reads the row.

use handler::{IcpResult, IndexCondition, Record, Table};
use item::{EvalContext, ItemId, TableId};
use session::Thd;

/// `pushed_idx_cond`. While the engine works on the table, a second one with the columns of the index entry stands in its place for the items.
pub struct PushedCondition {
    condition: Option<ItemId>,
    entry: Option<Box<Table>>,
}

impl PushedCondition {
    pub fn new(condition: Option<ItemId>) -> PushedCondition {
        PushedCondition { condition, entry: None }
    }

    /// Lets `read` work on the table, with the condition if there is one.
    pub fn read<R>(
        &mut self,
        cx: &mut EvalContext,
        table: TableId,
        read: impl FnOnce(&mut Table, &mut Thd, Option<&mut IndexCondition>) -> R,
    ) -> R {
        let Some(condition) = self.condition else {
            return read(&mut cx.tables[table], cx.thd, None);
        };
        let place = table.0 as usize;
        let mut real = cx.tables.tables[place].take().expect("the table is open");
        let entry = self.entry.take();
        cx.tables.tables[place] = Some(entry.unwrap_or_else(|| Box::new(Table::new(real.share.clone()))));
        let (items, tables, services) = (cx.items, &mut *cx.tables, cx.services);
        let result = {
            let mut test = |thd: &mut Thd, row: &Record| {
                let entry = &mut tables[table];
                entry.record[0].buf.copy_from_slice(&row.buf);
                (entry.status, entry.null_row) = (0, false);
                let cx = &mut EvalContext {
                    thd,
                    items,
                    tables,
                    services,
                };
                let holds = cx.val_bool(condition)? == Some(true);
                cx.thd.check_error()?;
                Ok(if holds { IcpResult::Match } else { IcpResult::NoMatch })
            };
            read(&mut real, cx.thd, Some(&mut test))
        };
        self.entry = cx.tables.tables[place].replace(real);
        result
    }
}
