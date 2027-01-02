// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/composite_iterators.h, sql/iterators/composite_iterators.cc.

//! Iterators that take the rows of others.

use super::basic_row_iterators::no_rows_in_result;
use super::{RowIterator, SingleRowLookups};
use crate::item_buff::{CachedItem, update_item_cache_if_changed};
use crate::pack_rows::TableCollection;
use crate::sql_select::RefSlices;
use errors::ER_SUBQUERY_NO_1_ROW;
use item::item_rollup::NO_ROLLUP_LEVEL;
use item::{EvalContext, ItemId, ItemKind, PROP_AGGREGATION, PROP_GROUPING_FUNC, PROP_WINDOW_FUNCTION, TableId};
use session::Reported;
use std::sync::Arc;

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
    /// Of the group before: the levels that a new group ends, the lowest first.
    OutputtingRollupRows,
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
    /// `m_output_slice`: where the result finds the values of the group.
    slices: Arc<RefSlices>,
    output_slice: Option<usize>,
    /// What has to know the level of the row, if there is a rollup.
    rollup: Option<Vec<ItemId>>,
    level: usize,
    last_unchanged: usize,
    seen_eof: bool,
    single_row_lookups: SingleRowLookups,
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
        slices: Arc<RefSlices>,
        rollup: Option<Vec<ItemId>>,
        single_row_lookups: SingleRowLookups,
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
            slices,
            output_slice: None,
            rollup,
            level: NO_ROLLUP_LEVEL,
            last_unchanged: 0,
            seen_eof: false,
            single_row_lookups,
        }
    }

    /// `SetRollupLevel`
    fn set_level(&mut self, cx: &EvalContext, level: usize) {
        if let Some(rollup) = self.rollup.as_ref().filter(|_| self.level != level) {
            rollup.iter().for_each(|&item| cx.items.set_rollup_level(item, level));
            self.level = level;
        }
    }

    fn clear_sums(&self, cx: &EvalContext) {
        for &sum in &self.sum_funcs {
            if let ItemKind::Sum(sum) = &cx.items[sum].kind {
                sum.imp.clear();
            }
        }
    }

    /// With a rollup the levels from `reset` on begin a new group with the row.
    fn add_row(&self, cx: &mut EvalContext, reset: usize) -> Result<(), Reported> {
        match self.rollup {
            Some(_) => self
                .sum_funcs
                .iter()
                .try_for_each(|&sum| cx.add_row_to_levels(sum, reset))?,
            None => self.sum_funcs.iter().try_for_each(|&sum| cx.add_row(sum))?,
        }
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

impl AggregateIterator {
    fn read_group(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        match self.state {
            AggregateState::ReadingFirstRow => {
                if !self.source.read(cx)? {
                    self.state = AggregateState::DoneOutputtingRows;
                    if !self.is_implicit && self.rollup.is_none() {
                        return Ok(false);
                    }
                    self.fields.iter().for_each(|&f| no_rows_in_result(cx, f));
                    self.clear_fields(cx);
                    self.clear_sums(cx);
                    self.set_level(cx, 0);
                    return Ok(true);
                }
                update_item_cache_if_changed(&mut self.group_fields, cx)?;
                self.tables.store(cx.tables, &mut self.first_row_next_group);
                self.last_unchanged = 0;
            }
            AggregateState::LastRowStartedNewGroup => {}
            AggregateState::OutputtingRollupRows => {
                self.set_level(cx, self.level - 1);
                if self.level <= self.last_unchanged {
                    self.state = match self.seen_eof {
                        true => AggregateState::DoneOutputtingRows,
                        false => AggregateState::LastRowStartedNewGroup,
                    };
                }
                return Ok(true);
            }
            AggregateState::DoneOutputtingRows => {
                self.restore_fields(cx);
                self.set_level(cx, NO_ROLLUP_LEVEL);
                return Ok(false);
            }
        }
        let parts = self.group_fields.len();
        self.set_level(cx, parts);
        std::mem::swap(&mut self.first_row_this_group, &mut self.first_row_next_group);
        self.tables.load(cx.thd, cx.tables, &self.first_row_this_group);
        self.single_row_lookups.invalidate_null_rows(cx.tables);
        if self.rollup.is_none() {
            self.clear_sums(cx);
        }
        self.add_row(cx, self.last_unchanged)?;
        loop {
            if !self.source.read(cx)? {
                self.tables.load(cx.thd, cx.tables, &self.first_row_this_group);
                self.seen_eof = true;
                self.last_unchanged = 0;
                self.state = match self.rollup.is_some() && parts > 0 {
                    true => AggregateState::OutputtingRollupRows,
                    false => AggregateState::DoneOutputtingRows,
                };
                return Ok(true);
            }
            if let Some(changed) = update_item_cache_if_changed(&mut self.group_fields, cx)? {
                self.tables.store(cx.tables, &mut self.first_row_next_group);
                self.tables.load(cx.thd, cx.tables, &self.first_row_this_group);
                self.last_unchanged = if self.rollup.is_some() { changed + 1 } else { 0 };
                self.state = match self.rollup.is_some() && changed + 1 < parts {
                    true => AggregateState::OutputtingRollupRows,
                    false => AggregateState::LastRowStartedNewGroup,
                };
                return Ok(true);
            }
            self.add_row(cx, usize::MAX)?;
        }
    }
}

impl RowIterator for AggregateIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        // It may have been left before its last row.
        self.restore_fields(cx);
        self.single_row_lookups.invalidate();
        self.source.init(cx)?;
        self.output_slice = (!self.is_implicit).then(|| self.slices.current());
        self.state = AggregateState::ReadingFirstRow;
        self.seen_eof = false;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let found = self.read_group(cx);
        if let Some(slice) = self.output_slice {
            self.slices.set(cx.items, slice);
        }
        found
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    /// The rows of the group are gone already.
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `JoinType`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Outer,
    /// The rows without a match.
    Anti,
    Semi,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NestedState {
    NeedsOuterRow,
    ReadingFirstInnerRow,
    ReadingInnerRows,
    EndOfRows,
}

/// `NestedLoopIterator`: for each row of one side all of the other.
pub struct NestedLoopIterator {
    outer: Box<dyn RowIterator>,
    inner: Box<dyn RowIterator>,
    kind: JoinKind,
    state: NestedState,
}

impl NestedLoopIterator {
    pub fn new(outer: Box<dyn RowIterator>, inner: Box<dyn RowIterator>, kind: JoinKind) -> NestedLoopIterator {
        NestedLoopIterator {
            outer,
            inner,
            kind,
            state: NestedState::NeedsOuterRow,
        }
    }
}

impl RowIterator for NestedLoopIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.outer.init(cx)?;
        self.state = NestedState::NeedsOuterRow;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        loop {
            match self.state {
                NestedState::EndOfRows => return Ok(false),
                NestedState::NeedsOuterRow => {
                    if !self.outer.read(cx)? {
                        self.state = NestedState::EndOfRows;
                        return Ok(false);
                    }
                    // Conditions pushed down to the inner side may ask for its row before there is one.
                    self.inner.set_null_row_flag(cx, false);
                    self.inner.init(cx)?;
                    self.state = NestedState::ReadingFirstInnerRow;
                }
                NestedState::ReadingFirstInnerRow | NestedState::ReadingInnerRows => {
                    let first = self.state == NestedState::ReadingFirstInnerRow;
                    let found = self.inner.read(cx)?;
                    cx.thd.check_killed()?;
                    if !found {
                        self.state = NestedState::NeedsOuterRow;
                        if first && matches!(self.kind, JoinKind::Outer | JoinKind::Anti) {
                            self.inner.set_null_row_flag(cx, true);
                            return Ok(true);
                        }
                        self.outer.unlock_row(cx);
                        continue;
                    }
                    self.state = match self.kind {
                        JoinKind::Anti => {
                            // A match: the outer row does not belong to the result.
                            self.state = NestedState::NeedsOuterRow;
                            continue;
                        }
                        JoinKind::Semi => NestedState::NeedsOuterRow,
                        _ => NestedState::ReadingInnerRows,
                    };
                    return Ok(true);
                }
            }
        }
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.outer.set_null_row_flag(cx, null_row);
        self.inner.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.inner.unlock_row(cx);
    }
}
