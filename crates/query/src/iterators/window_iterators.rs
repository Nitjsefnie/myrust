// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/window_iterators.cc.

//! Window functions. A row of the source is stored in the table of the window first, without what its functions give; those read their
//! arguments from there. With a buffer the rows of a whole partition are put aside, since a frame has others than the rows so far.
//!
//! Not as in MySQL: the buffer lies in memory, and a frame that gives up rows at its beginning is gone through anew for each row, where
//! MySQL takes rows back out of SUM and the like (so its `windowing_use_high_precision` makes no difference here).
//! shortcut: a partition larger than memory fails, and sliding frames cost rows times frame, take rows back when that hurts.

use super::RowIterator;
use crate::item_buff::CachedItem;
use crate::pack_rows::TableCollection;
use crate::sql_lex::{Lex, WindowComparator};
use crate::sql_select::RefSlices;
use crate::sql_tmp_table::copy_funcs;
use crate::{OrderDirection, WindowPath};
use item::item_window::{ItemWindowFunction, WindowFunctionKind};
use item::*;
use parser::{WindowBorderType, WindowFrameUnit};
use session::Reported;
use std::sync::Arc;

pub struct WindowIterator {
    source: Box<dyn RowIterator>,
    path: WindowPath,
    functions: Vec<ItemId>,
    partition_items: Vec<CachedItem>,
    order_items: Vec<CachedItem>,
    order_refs: Vec<(ItemId, bool)>,
    comparators: [Vec<WindowComparator>; 2],
    unit: WindowFrameUnit,
    from: (WindowBorderType, Option<ItemId>),
    to: (WindowBorderType, Option<ItemId>),
    slices: Arc<RefSlices>,
    input_slice: usize,
    /// The table of the window, as what is put aside.
    table: TableCollection,
    rows: Vec<Vec<u8>>,
    /// The first row of the next partition.
    next_partition: Option<Vec<u8>>,
    has_rows: bool,
    eof: bool,
    /// The row that is output, from 1.
    current: usize,
    first_peer: usize,
    last_peer: usize,
    dense_rank: i64,
    frame: (usize, usize),
    /// Up to this row of the partition they are in the aggregates.
    aggregated: usize,
}

fn cmp(items: &mut [CachedItem], cx: &mut EvalContext) -> Result<bool, Reported> {
    let mut changed = false;
    for item in items {
        changed |= item.cmp(cx)?;
    }
    Ok(changed)
}

/// Lets a cache take the value of the row that is read now (`cache_value`).
fn fill_cache(cx: &mut EvalContext, cache: ItemId) -> Result<(), Reported> {
    let items = cx.items;
    let ItemKind::Cache(c) = &items[cache].kind else {
        unreachable!("a comparator has one");
    };
    let value = cx.val_native(c.example)?;
    *c.value.borrow_mut() = Some(value);
    Ok(())
}

/// The value of an argument, and in `of` that it is one.
fn kept(cx: &mut EvalContext, arg: ItemId, of: &mut Option<ItemId>) -> Result<CachedValue, Reported> {
    *of = Some(arg);
    cx.val_native(arg)
}

impl WindowIterator {
    pub fn new(
        source: Box<dyn RowIterator>,
        path: &WindowPath,
        lex: &Lex,
        table: TableCollection,
        slices: Arc<RefSlices>,
    ) -> WindowIterator {
        let w = &lex.windows[path.window as usize];
        let frame = w.frame();
        let order = lex.effective_order(path.window, false);
        let refs = w.order_by_items.iter().zip(order);
        WindowIterator {
            source,
            path: path.clone(),
            functions: w.functions.clone(),
            partition_items: w.partition_items.iter().map(|&i| CachedItem::new(i)).collect(),
            order_items: w.order_by_items.iter().map(|&i| CachedItem::new(i)).collect(),
            order_refs: refs.map(|(&i, o)| (i, o.direction != OrderDirection::Desc)).collect(),
            comparators: w.comparators.clone(),
            unit: frame.unit,
            from: (frame.from.border_type, frame.from.value),
            to: (frame.to.border_type, frame.to.value),
            slices,
            input_slice: 0,
            table,
            rows: Vec::new(),
            next_partition: None,
            has_rows: false,
            eof: false,
            current: 0,
            first_peer: 1,
            last_peer: 0,
            dense_rank: 0,
            frame: (1, 0),
            aggregated: 0,
        }
    }

    fn function(items: &Items, id: ItemId) -> (&ItemSum, Option<ItemWindowFunction>) {
        let ItemKind::Sum(sum) = &items[id].kind else {
            unreachable!("a function over a window");
        };
        let any: &dyn std::any::Any = sum.imp.as_ref();
        (sum, any.downcast_ref::<ItemWindowFunction>().copied())
    }

    fn load(&self, cx: &mut EvalContext, row: usize) {
        self.table.load(cx.thd, cx.tables, &self.rows[row - 1]);
    }

    /// The columns that no window function is part of.
    fn store_plain(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        let Some(table) = self.path.table else {
            return Ok(());
        };
        let items = cx.items;
        let plain = |c: &&(ItemId, u16)| !items[c.0].base.has(PROP_WINDOW_FUNCTION);
        let plain: Vec<_> = self.path.items_to_copy.iter().filter(plain).copied().collect();
        copy_funcs(cx, table, &plain)
    }

    /// What the functions have given for the row, and in the end what is computed from them.
    fn store_functions(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        let Some(table) = self.path.table else {
            return Ok(());
        };
        let items = cx.items;
        let (own, rest): (Vec<_>, Vec<_>) = self
            .path
            .items_to_copy
            .iter()
            .copied()
            .filter(|c| items[c.0].base.has(PROP_WINDOW_FUNCTION))
            .partition(|c| matches!(items[c.0].kind, ItemKind::Sum(_)));
        copy_funcs(cx, table, &own)?;
        copy_funcs(cx, table, &rest)
    }

    /// Without a buffer: each row is added to what was before it in the partition.
    fn read_streaming(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.slices.set(cx.items, self.input_slice);
        let found = self.source.read(cx)?;
        if !found {
            self.switch_to_output(cx);
            return Ok(false);
        }
        self.store_plain(cx)?;
        self.switch_to_output(cx);
        let new_partition = cmp(&mut self.partition_items, cx)? | !self.has_rows;
        self.has_rows = true;
        if new_partition {
            (self.current, self.first_peer, self.dense_rank) = (0, 1, 0);
            self.clear_aggregates(cx);
        }
        self.current += 1;
        if cmp(&mut self.order_items, cx)? | new_partition {
            (self.first_peer, self.dense_rank) = (self.current, self.dense_rank + 1);
        }
        for id in self.functions.clone() {
            use WindowFunctionKind::*;
            let (sum, own) = Self::function(cx.items, id);
            let mut of = None;
            let value = match own.map(|f| f.kind) {
                None => {
                    cx.add_row(id)?;
                    sum.imp.value(cx, &cx.items[id].base)?
                }
                Some(RowNumber) => CachedValue::Int(self.current as i64),
                Some(Rank) => CachedValue::Int(self.first_peer as i64),
                Some(DenseRank) => CachedValue::Int(self.dense_rank),
                Some(FirstLastValue { is_first: true }) if self.current > 1 => continue,
                Some(FirstLastValue { .. }) => kept(cx, sum.args[0], &mut of)?,
                Some(NthValue { .. }) => {
                    let n = cx.val_int(sum.args[1])?;
                    match n == Some(self.current as i64) {
                        true => kept(cx, sum.args[0], &mut of)?,
                        false if self.current == 1 => CachedValue::Null,
                        false => continue,
                    }
                }
                Some(_) => unreachable!("it needs a buffer"),
            };
            match of {
                Some(argument) => sum.hold_argument(value, argument),
                None => sum.hold(Some(value)),
            }
        }
        self.store_functions(cx)?;
        Ok(true)
    }

    fn switch_to_output(&self, cx: &EvalContext) {
        if let Some(slice) = self.path.output_slice {
            self.slices.set(cx.items, slice);
        }
    }

    fn clear_aggregates(&self, cx: &EvalContext) {
        for &id in &self.functions {
            let (sum, own) = Self::function(cx.items, id);
            if own.is_none() {
                sum.imp.clear();
            }
        }
    }

    /// Reads the next partition into the buffer; `false`: there is none.
    fn read_partition(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.rows.clear();
        if let Some(row) = self.next_partition.take() {
            self.table.load(cx.thd, cx.tables, &row);
            self.switch_to_output(cx);
            cmp(&mut self.partition_items, cx)?;
            self.rows.push(row);
        }
        while !self.eof {
            self.slices.set(cx.items, self.input_slice);
            if !self.source.read(cx)? {
                self.eof = true;
                break;
            }
            self.store_plain(cx)?;
            self.switch_to_output(cx);
            let mut row = Vec::new();
            self.table.store(cx.tables, &mut row);
            let changed = cmp(&mut self.partition_items, cx)?;
            if changed && !self.rows.is_empty() {
                self.next_partition = Some(row);
                break;
            }
            self.rows.push(row);
        }
        self.switch_to_output(cx);
        (self.current, self.first_peer, self.last_peer, self.dense_rank) = (0, 1, 0, 0);
        (self.frame, self.aggregated) = ((1, 0), 0);
        self.clear_aggregates(cx);
        Ok(!self.rows.is_empty())
    }

    /// `before_or_after_frame`: whether the row that is read lies before the frame of the current row (`border` 0) or after it (1).
    fn is_outside(&self, cx: &mut EvalContext, border: usize, of_current: &[bool]) -> Result<bool, Reported> {
        let before = border == 0;
        for ((c, &(item, ascending)), &current_null) in
            self.comparators[border].iter().zip(&self.order_refs).zip(of_current)
        {
            let is_null = cx.is_null(item)?;
            cx.thd.check_error()?;
            let nulls_outside = if before { ascending } else { !ascending };
            match (current_null, is_null) {
                (true, true) => continue,
                (true, false) => return Ok(!nulls_outside),
                (false, true) => return Ok(nulls_outside),
                (false, false) => {}
            }
            let less = cx.val_int(c.less)?.unwrap_or(0) != 0;
            let greater = !less && cx.val_int(c.greater)?.unwrap_or(0) != 0;
            cx.thd.check_error()?;
            if less || greater {
                return Ok(before == (less == ascending));
            }
        }
        Ok(false)
    }

    /// The first and the last row of the frame; there is none if the last comes before the first.
    fn find_frame(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        use WindowBorderType::*;
        let (count, current) = (self.rows.len(), self.current);
        if self.unit == WindowFrameUnit::Rows {
            let mut offset = |value: Option<ItemId>| -> Result<usize, Reported> {
                let value = cx.val_int(value.expect("the border has one"))?.unwrap_or(0);
                Ok(usize::try_from(value).unwrap_or(usize::MAX))
            };
            let first = match self.from.0 {
                UnboundedPreceding => 1,
                CurrentRow => current,
                ValuePreceding => current.saturating_sub(offset(self.from.1)?).max(1),
                ValueFollowing => current.saturating_add(offset(self.from.1)?),
                UnboundedFollowing => unreachable!("it was refused"),
            };
            let last = match self.to.0 {
                UnboundedFollowing => count,
                CurrentRow => current,
                ValuePreceding => current.saturating_sub(offset(self.to.1)?),
                ValueFollowing => current.saturating_add(offset(self.to.1)?),
                UnboundedPreceding => unreachable!("it was refused"),
            };
            self.frame = (first, last.min(count));
            return Ok(());
        }
        // The rows are sorted, so both ends only move forwards.
        self.load(cx, current);
        let mut nulls = Vec::with_capacity(self.order_refs.len());
        for &(item, _) in &self.order_refs {
            nulls.push(cx.is_null(item)?);
        }
        for c in self.comparators.iter().flatten() {
            fill_cache(cx, c.cache)?;
        }
        let (mut first, mut last) = self.frame;
        if self.from.0 != UnboundedPreceding {
            while first <= count {
                self.load(cx, first);
                if !self.is_outside(cx, 0, &nulls)? {
                    break;
                }
                first += 1;
            }
        }
        if self.to.0 == UnboundedFollowing {
            last = count;
        } else {
            while last < count {
                self.load(cx, last + 1);
                if self.is_outside(cx, 1, &nulls)? {
                    break;
                }
                last += 1;
            }
        }
        self.frame = (first, last);
        Ok(())
    }

    /// Moves to the peers of the current row: those with the same values of ORDER BY.
    fn find_peers(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        if self.current <= self.last_peer {
            return Ok(());
        }
        (self.first_peer, self.last_peer) = (self.current, self.current);
        self.dense_rank += 1;
        self.load(cx, self.current);
        cmp(&mut self.order_items, cx)?;
        while self.last_peer < self.rows.len() {
            self.load(cx, self.last_peer + 1);
            if cmp(&mut self.order_items, cx)? {
                break;
            }
            self.last_peer += 1;
        }
        Ok(())
    }

    /// The value of an argument in a row of the partition.
    fn value_at(
        &self,
        cx: &mut EvalContext,
        arg: ItemId,
        row: usize,
        of: &mut Option<ItemId>,
    ) -> Result<CachedValue, Reported> {
        self.load(cx, row);
        kept(cx, arg, of)
    }

    fn aggregate_frame(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let (first, last) = self.frame;
        let aggregates: Vec<ItemId> = self
            .functions
            .iter()
            .copied()
            .filter(|&f| Self::function(cx.items, f).1.is_none())
            .collect();
        if aggregates.is_empty() {
            return Ok(());
        }
        let grows = self.from.0 == WindowBorderType::UnboundedPreceding;
        let begin = if grows { self.aggregated + 1 } else { first };
        if !grows {
            self.clear_aggregates(cx);
        }
        for row in begin..=last {
            self.load(cx, row);
            aggregates.iter().try_for_each(|&f| cx.add_row(f))?;
            cx.thd.check_error()?;
        }
        if grows {
            self.aggregated = self.aggregated.max(last);
        }
        for id in aggregates {
            let value = Self::function(cx.items, id).0.imp.value(cx, &cx.items[id].base)?;
            Self::function(cx.items, id).0.hold(Some(value));
        }
        Ok(())
    }

    fn read_buffered(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if self.current == self.rows.len() && !self.read_partition(cx)? {
            return Ok(false);
        }
        cx.thd.check_killed()?;
        self.switch_to_output(cx);
        self.current += 1;
        self.find_peers(cx)?;
        self.find_frame(cx)?;
        self.aggregate_frame(cx)?;
        let (count, (first, last)) = (self.rows.len(), self.frame);
        for id in self.functions.clone() {
            use WindowFunctionKind::*;
            let (sum, Some(own)) = Self::function(cx.items, id) else {
                continue;
            };
            let in_frame = first <= last;
            let mut of = None;
            let value = match own.kind {
                RowNumber => CachedValue::Int(self.current as i64),
                Rank => CachedValue::Int(self.first_peer as i64),
                DenseRank => CachedValue::Int(self.dense_rank),
                CumeDist => CachedValue::Real(self.last_peer as f64 / count as f64),
                PercentRank if self.first_peer == 1 => CachedValue::Real(0.0),
                PercentRank => CachedValue::Real((self.first_peer - 1) as f64 / (count - 1) as f64),
                Ntile => {
                    let buckets = cx.val_int(sum.args[0])?.unwrap_or(1).max(1) as usize;
                    CachedValue::Int(ntile(self.current - 1, count, buckets) as i64)
                }
                FirstLastValue { is_first } if in_frame => {
                    self.value_at(cx, sum.args[0], if is_first { first } else { last }, &mut of)?
                }
                NthValue { .. } if in_frame => {
                    let n = cx.val_int(sum.args[1])?.unwrap_or(0) as usize;
                    match n >= 1 && first + n - 1 <= last {
                        true => self.value_at(cx, sum.args[0], first + n - 1, &mut of)?,
                        false => CachedValue::Null,
                    }
                }
                FirstLastValue { .. } | NthValue { .. } => CachedValue::Null,
                LeadLag { is_lead } => {
                    let n = match sum.args.get(1) {
                        Some(&n) => cx.val_int(n)?.unwrap_or(0) as usize,
                        None => 1,
                    };
                    let row = match is_lead {
                        true => self.current.checked_add(n).filter(|&r| r <= count),
                        false => self.current.checked_sub(n).filter(|&r| r >= 1),
                    };
                    match (row, sum.args.get(2)) {
                        (Some(row), _) => self.value_at(cx, sum.args[0], row, &mut of)?,
                        (None, Some(&default)) => self.value_at(cx, default, self.current, &mut of)?,
                        (None, None) => CachedValue::Null,
                    }
                }
            };
            match of {
                Some(argument) => sum.hold_argument(value, argument),
                None => sum.hold(Some(value)),
            }
        }
        self.load(cx, self.current);
        self.store_functions(cx)?;
        cx.thd.check_error()?;
        Ok(true)
    }
}

/// What a function gives where no window runs, as over its own row alone: for the one row of an aggregation that had none.
pub(super) fn hold_without_window(cx: &mut EvalContext, id: ItemId) -> Result<(), Reported> {
    use WindowFunctionKind::*;
    let (sum, own) = WindowIterator::function(cx.items, id);
    let mut of = None;
    let value = match own.map(|f| f.kind) {
        None => {
            sum.imp.clear();
            cx.add_row(id)?;
            sum.imp.value(cx, &cx.items[id].base)?
        }
        Some(RowNumber | Rank | DenseRank | Ntile) => CachedValue::Int(1),
        Some(CumeDist) => CachedValue::Real(1.0),
        Some(PercentRank) => CachedValue::Real(0.0),
        Some(FirstLastValue { .. }) => kept(cx, sum.args[0], &mut of)?,
        Some(NthValue { .. }) => match cx.val_int(sum.args[1])? {
            Some(1) => kept(cx, sum.args[0], &mut of)?,
            _ => CachedValue::Null,
        },
        Some(LeadLag { .. }) => {
            let n = sum.args.get(1).map_or(Ok(Some(1)), |&n| cx.val_int(n))?;
            match (n, sum.args.get(2)) {
                (Some(0), _) => kept(cx, sum.args[0], &mut of)?,
                (_, Some(&default)) => kept(cx, default, &mut of)?,
                _ => CachedValue::Null,
            }
        }
    };
    match of {
        Some(argument) => sum.hold_argument(value, argument),
        None => sum.hold(Some(value)),
    }
    Ok(())
}

/// `Item_ntile::val_int`: the larger groups come first.
fn ntile(row: usize, count: usize, buckets: usize) -> usize {
    let (full, rest) = (count / buckets, count % buckets);
    let first_of_small = rest * (full + 1);
    match row.checked_sub(first_of_small) {
        Some(row) if full > 0 => row / full + 1 + rest,
        _ => row / (full + 1) + 1,
    }
}

impl RowIterator for WindowIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.source.init(cx)?;
        self.input_slice = self.slices.current();
        self.rows.clear();
        self.next_partition = None;
        (self.has_rows, self.eof, self.current) = (false, false, 0);
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if self.path.table.is_none() {
            return self.read_single(cx);
        }
        match self.path.needs_buffering {
            true => self.read_buffered(cx),
            false => self.read_streaming(cx),
        }
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    /// The row is in the buffer, or in a table of its own.
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

impl WindowIterator {
    /// `!has_windowing_steps()`: a row that is alone is a partition, a frame and a peer set; its functions are computed where they stand.
    fn read_single(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if !self.source.read(cx)? {
            return Ok(false);
        }
        self.clear_aggregates(cx);
        for id in self.functions.clone() {
            use WindowFunctionKind::*;
            let (sum, own) = Self::function(cx.items, id);
            let zero = |cx: &mut EvalContext, arg: Option<&ItemId>| -> Result<bool, Reported> {
                Ok(match arg {
                    Some(&arg) => cx.val_int(arg)? == Some(0),
                    None => false,
                })
            };
            let mut of = None;
            let value = match own.map(|f| f.kind) {
                None => {
                    cx.add_row(id)?;
                    sum.imp.value(cx, &cx.items[id].base)?
                }
                Some(RowNumber | Rank | DenseRank | Ntile) => CachedValue::Int(1),
                Some(CumeDist) => CachedValue::Real(1.0),
                Some(PercentRank) => CachedValue::Real(0.0),
                Some(FirstLastValue { .. }) => kept(cx, sum.args[0], &mut of)?,
                Some(NthValue { .. }) => match cx.val_int(sum.args[1])? {
                    Some(1) => kept(cx, sum.args[0], &mut of)?,
                    _ => CachedValue::Null,
                },
                Some(LeadLag { .. }) => match (zero(cx, sum.args.get(1))?, sum.args.get(2)) {
                    (true, _) => kept(cx, sum.args[0], &mut of)?,
                    (false, Some(&default)) => kept(cx, default, &mut of)?,
                    (false, None) => CachedValue::Null,
                },
            };
            match of {
                Some(argument) => sum.hold_argument(value, argument),
                None => sum.hold(Some(value)),
            }
        }
        cx.thd.check_error()?;
        Ok(true)
    }
}
