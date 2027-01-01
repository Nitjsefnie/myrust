// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/basic_row_iterators.h, sql/iterators/basic_row_iterators.cc, sql/iterators/row_iterator.h.

//! Iterators that have no other below them.

use super::RowIterator;
use super::window_iterators::hold_without_window;
use errors::HaError;
use handler::{HaResult, Inited, SetOperation};
use item::{CachedValue, EvalContext, ItemId, ItemKind, SlotId, Sumfunctype, TableId};
use session::Reported;

/// `FakeSingleRowIterator`: one row, which reads no table.
#[derive(Default)]
pub struct FakeSingleRowIterator {
    has_row: bool,
}

impl RowIterator for FakeSingleRowIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        self.has_row = true;
        Ok(())
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        cx.thd.examined_row_count += u64::from(self.has_row);
        Ok(std::mem::take(&mut self.has_row))
    }
    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {}
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `TableValueConstructorIterator`: the rows of `VALUES`, which the columns read through these places.
pub struct TableValueConstructorIterator {
    pub rows: Vec<Vec<ItemId>>,
    pub slots: Vec<SlotId>,
    pub next: usize,
}

impl RowIterator for TableValueConstructorIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        self.next = 0;
        Ok(())
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let Some(row) = self.rows.get(self.next) else {
            return Ok(false);
        };
        self.next += 1;
        for (&slot, &item) in self.slots.iter().zip(row) {
            cx.items.set_slot(slot, item);
        }
        Ok(true)
    }
    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {}
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `ZeroRowsIterator`. The tables are those that the plan does not read since there is no row.
pub struct ZeroRowsIterator {
    pub pruned_tables: Vec<TableId>,
}

impl RowIterator for ZeroRowsIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        Ok(())
    }
    fn read(&mut self, _: &mut EvalContext) -> Result<bool, Reported> {
        Ok(false)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        for &table in &self.pruned_tables {
            set_null_row(cx, table, null_row);
        }
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `ZeroRowsAggregatedIterator`: the one row of an aggregation that has no row to aggregate.
pub struct ZeroRowsAggregatedIterator {
    pub tables: Vec<TableId>,
    pub fields: Vec<ItemId>,
    /// Those over windows
    pub functions: Vec<ItemId>,
    pub has_row: bool,
}

impl RowIterator for ZeroRowsAggregatedIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        self.has_row = true;
        Ok(())
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if !std::mem::take(&mut self.has_row) {
            return Ok(false);
        }
        self.tables.iter().for_each(|&t| cx.tables[t].set_null_row());
        self.fields.iter().for_each(|&f| no_rows_in_result(cx, f));
        self.functions.iter().try_for_each(|&f| hold_without_window(cx, f))?;
        Ok(true)
    }
    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {
        unreachable!("an aggregation is no table of a join");
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `Item::no_rows_in_result`
pub(super) fn no_rows_in_result(cx: &mut EvalContext, item: ItemId) {
    if let ItemKind::Sum(sum) = &cx.items[item].kind {
        sum.imp.clear();
    }
}

pub(super) fn set_null_row(cx: &mut EvalContext, table: TableId, null_row: bool) {
    let table = &mut cx.tables[table];
    if null_row {
        table.set_null_row();
    } else {
        table.reset_null_row();
    }
}

/// `TableRowIterator::HandleError`: `false` where there is no more row; an error is reported.
pub(super) fn handle_error(cx: &mut EvalContext, table: TableId, read: HaResult<()>) -> Result<bool, Reported> {
    let Err(error) = read else {
        return Ok(true);
    };
    cx.thd.check_killed()?;
    if matches!(error, HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) {
        cx.tables[table].set_no_row();
        return Ok(false);
    }
    Err(cx.tables[table].print_error(cx.thd, error))
}

/// Reports an error of a call that is no read.
pub(crate) fn check(cx: &mut EvalContext, table: TableId, result: HaResult<()>) -> Result<(), Reported> {
    result.map_err(|error| cx.tables[table].print_error(cx.thd, error))
}

/// What `TableRowIterator` does for every iterator over one table.
macro_rules! table_row_iterator {
    () => {
        fn set_null_row_flag(&mut self, cx: &mut item::EvalContext, null_row: bool) {
            $crate::iterators::basic_row_iterators::set_null_row(cx, self.table, null_row);
        }
        fn unlock_row(&mut self, cx: &mut item::EvalContext) {
            cx.tables[self.table].file.unlock_row();
        }
    };
}

pub(super) use table_row_iterator;

/// `UnqualifiedCountIterator`: one row with the number of rows of the tables, which their engines count.
pub struct UnqualifiedCountIterator {
    pub tables: Vec<TableId>,
    pub fields: Vec<ItemId>,
    pub has_row: bool,
}

impl RowIterator for UnqualifiedCountIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        self.has_row = true;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if !std::mem::replace(&mut self.has_row, false) {
            return Ok(false);
        }
        // `get_exact_record_count`
        let mut count = 1u64;
        for &table in &self.tables {
            match cx.tables[table].ha_records(cx.thd) {
                Ok(rows) => count = count.wrapping_mul(rows),
                Err(e) => return Err(cx.tables[table].print_error(cx.thd, e)),
            }
        }
        for &field in &self.fields {
            // MIN() and MAX() beside it have their values already.
            if let ItemKind::Sum(sum) = &cx.items[field].kind
                && sum.functype == Sumfunctype::Count
            {
                sum.hold(Some(CachedValue::Int(count as i64)));
            }
        }
        Ok(true)
    }

    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {}
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `TableScanIterator`: all rows, in the order the engine has them.
pub struct TableScanIterator {
    pub table: TableId,
    /// `m_remaining_dups`: how often the row of a set operation is still to be given.
    pub remaining_dups: u64,
}

impl TableScanIterator {
    pub fn new(table: TableId) -> TableScanIterator {
        TableScanIterator {
            table,
            remaining_dups: 0,
        }
    }

    fn read_next(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        loop {
            match cx.tables[self.table].ha_rnd_next(cx.thd) {
                Ok(()) => return Ok(true),
                Err(HaError::RECORD_DELETED) => cx.thd.check_killed()?,
                read => return handle_error(cx, self.table, read),
            }
        }
    }

    /// The rows of INTERSECT and EXCEPT that belong to the result, each as often as its counter says.
    fn read_counted(&mut self, cx: &mut EvalContext, op: SetOperation) -> Result<bool, Reported> {
        loop {
            if self.remaining_dups > 0 {
                self.remaining_dups -= 1;
                return Ok(true);
            }
            if !self.read_next(cx)? {
                return Ok(false);
            }
            let table = &cx.tables[self.table];
            let field = &table.share.fields[op.set_counter as usize];
            let count = field.val_int(cx.thd, &table.record[0])? as u64;
            match (op.is_except, op.last_operation_is_distinct) {
                (true, true) if count >= 1 => return Ok(true),
                (false, true) if count == 0 => return Ok(true),
                (_, true) => {}
                (true, false) => self.remaining_dups = count,
                (false, false) => self.remaining_dups = (count & u64::from(u32::MAX)).min(count >> 32),
            }
        }
    }
}

impl RowIterator for TableScanIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.remaining_dups = 0;
        let table = &mut cx.tables[self.table];
        // `empty_record`
        table.restore_default_values();
        let nulls = table.share.null_bytes as usize;
        table.record[0].buf[..nulls].fill(0xff);
        let result = table.ha_rnd_init(cx.thd, true);
        check(cx, self.table, result)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        match cx.tables[self.table].set_op {
            Some(op) => self.read_counted(cx, op),
            None => self.read_next(cx),
        }
    }
    table_row_iterator!();
}

/// `IndexScanIterator`: all rows in the order of an index, or against it.
pub struct IndexScanIterator {
    pub table: TableId,
    pub idx: u32,
    pub use_order: bool,
    pub reverse: bool,
    /// The index has all columns that are read (`covering_keys`).
    pub is_covering: bool,
    pub first: bool,
}

impl RowIterator for IndexScanIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        if table.state.inited == Inited::None {
            if self.is_covering {
                table.set_keyread(true);
            }
            let result = table.ha_index_init(cx.thd, self.idx, self.use_order);
            check(cx, self.table, result)?;
        }
        self.first = true;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let table = &mut cx.tables[self.table];
        let read = match (std::mem::take(&mut self.first), self.reverse) {
            (true, false) => table.ha_index_first(cx.thd),
            (false, false) => table.ha_index_next(cx.thd),
            (true, true) => table.ha_index_last(cx.thd),
            (false, true) => table.ha_index_prev(cx.thd),
        };
        handle_error(cx, self.table, read)
    }
    table_row_iterator!();
}
