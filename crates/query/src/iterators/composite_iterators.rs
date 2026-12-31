// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/composite_iterators.h, sql/iterators/composite_iterators.cc.

//! Iterators that take the rows of others.

use super::RowIterator;
use super::basic_row_iterators::no_rows_in_result;
use crate::item_buff::{CachedItem, update_item_cache_if_changed};
use crate::pack_rows::TableCollection;
use errors::ER_SUBQUERY_NO_1_ROW;
use item::{EvalContext, ItemId, ItemKind, PROP_AGGREGATION, PROP_GROUPING_FUNC, PROP_WINDOW_FUNCTION, TableId};
use session::Reported;

/// `FilterIterator`: the rows for which a condition holds.
pub struct FilterIterator {
    source: Box<dyn RowIterator>,
    condition: ItemId,
    /// A part of the condition that is the same for every row is false.
    no_rows: bool,
}

impl FilterIterator {
    pub fn new(source: Box<dyn RowIterator>, condition: ItemId) -> FilterIterator {
        FilterIterator {
            source,
            condition,
            no_rows: false,
        }
    }

    /// `WalkConjunction`: whether an operand of the AND that is a constant now does not hold.
    fn constant_part_fails(cx: &mut EvalContext, condition: ItemId) -> Result<bool, Reported> {
        let items = cx.items;
        if let ItemKind::Cond(c) = &items[condition].kind
            && c.is_and
        {
            for &part in &c.list {
                if FilterIterator::constant_part_fails(cx, part)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        Ok(items[condition].base.const_for_execution() && !cx.val_bool(condition)?.unwrap_or(false))
    }
}

impl RowIterator for FilterIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let after_groups = PROP_AGGREGATION | PROP_WINDOW_FUNCTION | PROP_GROUPING_FUNC;
        self.no_rows = !cx.items[self.condition].base.has(after_groups)
            && FilterIterator::constant_part_fails(cx, self.condition)?;
        cx.thd.check_error()?;
        if self.no_rows {
            return Ok(());
        }
        self.source.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if self.no_rows {
            return Ok(false);
        }
        while self.source.read(cx)? {
            let matched = cx.val_bool(self.condition)?.unwrap_or(false);
            cx.thd.check_killed()?;
            cx.thd.check_error()?;
            if matched {
                return Ok(true);
            }
            self.source.unlock_row(cx);
        }
        Ok(false)
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.source.unlock_row(cx);
    }
}

/// `LimitOffsetIterator`
pub struct LimitOffsetIterator {
    source: Box<dyn RowIterator>,
    /// The offset is part of it.
    limit: u64,
    offset: u64,
    count_all_rows: bool,
    /// More than one row is an error: a scalar subquery that is joined.
    reject_multiple_rows: bool,
    /// At first as many as the limit where there is an offset, so that `read` has only one thing to look at.
    seen_rows: u64,
    needs_offset: bool,
    skipped_rows: u64,
}

impl LimitOffsetIterator {
    pub fn new(
        source: Box<dyn RowIterator>,
        limit: u64,
        offset: u64,
        count_all_rows: bool,
        reject_multiple_rows: bool,
    ) -> LimitOffsetIterator {
        LimitOffsetIterator {
            source,
            limit,
            offset,
            count_all_rows,
            reject_multiple_rows,
            seen_rows: 0,
            needs_offset: false,
            skipped_rows: 0,
        }
    }
}

impl RowIterator for LimitOffsetIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.source.init(cx)?;
        self.needs_offset = self.offset > 0;
        self.seen_rows = if self.needs_offset { self.limit } else { 0 };
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if self.seen_rows >= self.limit {
            if self.needs_offset {
                for _ in 0..self.offset {
                    if !self.source.read(cx)? {
                        return Ok(false);
                    }
                    self.skipped_rows += 1;
                    self.source.unlock_row(cx);
                }
                self.seen_rows = self.offset;
                self.needs_offset = false;
            }
            if self.seen_rows >= self.limit {
                if self.count_all_rows {
                    while self.source.read(cx)? {
                        self.skipped_rows += 1;
                    }
                }
                return Ok(false);
            }
        }
        let found = self.source.read(cx)?;
        if self.reject_multiple_rows && found && self.seen_rows > self.offset {
            return Err(cx.thd.my_error(ER_SUBQUERY_NO_1_ROW, &[]));
        }
        self.seen_rows += 1;
        Ok(found)
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.source.unlock_row(cx);
    }
    fn skipped_rows(&self) -> u64 {
        self.skipped_rows
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AggregateState {
    ReadingFirstRow,
    LastRowStartedNewGroup,
    DoneOutputtingRows,
}

/// `AggregateIterator`: a row for each group of rows that come one after the other; the columns have the values of the first of them.
pub struct AggregateIterator {
    source: Box<dyn RowIterator>,
    /// There is one group, whether it has rows or not (`!grouped`).
    is_implicit: bool,
    /// `sum_funcs`
    sum_funcs: Vec<ItemId>,
    group_fields: Vec<CachedItem>,
    /// `get_current_fields`
    fields: Vec<ItemId>,
    leaf_tables: Vec<TableId>,
    tables: TableCollection,
    state: AggregateState,
    first_row_this_group: Vec<u8>,
    first_row_next_group: Vec<u8>,
    /// `m_save_nullinfo`: the tables that were given a row of NULL for a group without rows, with their NULL bits before.
    saved_null_flags: Vec<(TableId, Vec<u8>)>,
}

impl AggregateIterator {
    pub fn new(
        source: Box<dyn RowIterator>,
        is_implicit: bool,
        sum_funcs: Vec<ItemId>,
        group_fields: &[ItemId],
        fields: Vec<ItemId>,
        leaf_tables: Vec<TableId>,
        tables: TableCollection,
    ) -> AggregateIterator {
        AggregateIterator {
            source,
            is_implicit,
            sum_funcs,
            group_fields: group_fields.iter().map(|&item| CachedItem::new(item)).collect(),
            fields,
            leaf_tables,
            tables,
            state: AggregateState::ReadingFirstRow,
            first_row_this_group: Vec::new(),
            first_row_next_group: Vec::new(),
            saved_null_flags: Vec::new(),
        }
    }

    fn clear_sums(&self, cx: &EvalContext) {
        for &sum in &self.sum_funcs {
            if let ItemKind::Sum(sum) = &cx.items[sum].kind {
                sum.imp.clear();
            }
        }
    }

    fn add_row(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.sum_funcs.iter().try_for_each(|&sum| cx.add_row(sum))?;
        cx.thd.check_error()
    }

    /// `clear_fields`
    fn clear_fields(&mut self, cx: &mut EvalContext) {
        for &id in &self.leaf_tables {
            let table = &mut cx.tables[id];
            if !table.null_row {
                self.saved_null_flags.push((id, table.null_flags().to_vec()));
                table.set_null_row();
            }
        }
    }

    fn restore_fields(&mut self, cx: &mut EvalContext) {
        for (id, flags) in self.saved_null_flags.drain(..) {
            let table = &mut cx.tables[id];
            table.restore_null_flags(&flags);
            table.reset_null_row();
        }
    }
}

impl RowIterator for AggregateIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        // It may have been left before its last row.
        self.restore_fields(cx);
        self.source.init(cx)?;
        self.state = AggregateState::ReadingFirstRow;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        match self.state {
            AggregateState::ReadingFirstRow => {
                if !self.source.read(cx)? {
                    self.state = AggregateState::DoneOutputtingRows;
                    if !self.is_implicit {
                        return Ok(false);
                    }
                    self.fields.iter().for_each(|&f| no_rows_in_result(cx, f));
                    self.clear_fields(cx);
                    self.clear_sums(cx);
                    return Ok(true);
                }
                update_item_cache_if_changed(&mut self.group_fields, cx)?;
                self.tables.store(cx.tables, &mut self.first_row_next_group);
            }
            AggregateState::LastRowStartedNewGroup => {}
            AggregateState::DoneOutputtingRows => {
                self.restore_fields(cx);
                return Ok(false);
            }
        }
        std::mem::swap(&mut self.first_row_this_group, &mut self.first_row_next_group);
        self.tables.load(cx.thd, cx.tables, &self.first_row_this_group);
        self.clear_sums(cx);
        self.add_row(cx)?;
        loop {
            if !self.source.read(cx)? {
                self.tables.load(cx.thd, cx.tables, &self.first_row_this_group);
                self.state = AggregateState::DoneOutputtingRows;
                return Ok(true);
            }
            if update_item_cache_if_changed(&mut self.group_fields, cx)?.is_some() {
                self.tables.store(cx.tables, &mut self.first_row_next_group);
                self.tables.load(cx.thd, cx.tables, &self.first_row_this_group);
                self.state = AggregateState::LastRowStartedNewGroup;
                return Ok(true);
            }
            self.add_row(cx)?;
        }
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    /// The rows of the group are gone already.
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}
