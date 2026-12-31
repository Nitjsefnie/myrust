// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/composite_iterators.h, sql/iterators/composite_iterators.cc.

//! Iterators that take the rows of others.

use super::RowIterator;
use errors::ER_SUBQUERY_NO_1_ROW;
use item::{EvalContext, ItemId, ItemKind, PROP_AGGREGATION, PROP_GROUPING_FUNC, PROP_WINDOW_FUNCTION};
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
