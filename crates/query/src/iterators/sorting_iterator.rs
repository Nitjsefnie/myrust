// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/sorting_iterator.h, sql/iterators/sorting_iterator.cc, sql/filesort.cc (filesort, read_all_rows),
// sql/iterators/composite_iterators.cc (TemptableAggregateIterator, MaterializeIterator).

//! Iterators that need all rows before they give the first: sorting, groups and distinct rows in no order.
//! shortcut: MySQL keeps rows here in a temporary table with a column for each expression and reads that; here the rows of the tables are
//! kept as they are, with the values of the aggregates, and the expressions are computed again. Port create_tmp_table where its columns are
//! visible: in EXPLAIN, `Handler_write`, and with expressions that give another value each time (RAND) in the select list.

use super::RowIterator;
use crate::filesort::{BoundedQueue, Filesort, key_less, make_sortkey, sort_buffer};
use crate::item_buff::{CachedItem, update_item_cache_if_changed};
use crate::pack_rows::TableCollection;
use item::{CachedValue, EvalContext, ItemId, ItemKind};
use session::Reported;
use std::collections::HashMap;

/// A row that was put aside: the tables' columns and the aggregates.
pub type Saved = (Vec<u8>, Vec<CachedValue>);

/// How rows are put aside.
pub struct SavedRows {
    tables: TableCollection,
    sums: Vec<ItemId>,
}

impl SavedRows {
    pub fn new(tables: TableCollection, sums: Vec<ItemId>) -> SavedRows {
        SavedRows { tables, sums }
    }

    pub fn store(&self, cx: &mut EvalContext) -> Result<Saved, Reported> {
        let mut row = Vec::new();
        self.tables.request_row_id(cx.tables);
        self.tables.store(cx.tables, &mut row);
        let sums = self.sums.iter().map(|&s| cx.val_native(s));
        Ok((row, sums.collect::<Result<_, _>>()?))
    }

    pub fn load(&self, cx: &mut EvalContext, (row, sums): &Saved) {
        self.tables.load(cx.thd, cx.tables, row);
        for (&sum, value) in self.sums.iter().zip(sums) {
            hold(cx, sum, Some(value.clone()));
        }
    }

    /// The aggregates belong to the groups that are being made again.
    fn release(&self, cx: &EvalContext) {
        self.sums.iter().for_each(|&s| hold(cx, s, None));
    }
}

fn hold(cx: &EvalContext, sum: ItemId, value: Option<CachedValue>) {
    if let ItemKind::Sum(sum) = &cx.items[sum].kind {
        sum.hold(value);
    }
}

/// `SortingIterator`
pub struct SortingIterator {
    source: Box<dyn RowIterator>,
    filesort: Filesort,
    saved: SavedRows,
    rows_estimate: f64,
    rows: Vec<(Vec<u8>, Saved)>,
    order: Vec<usize>,
    next: usize,
}

impl SortingIterator {
    pub fn new(
        source: Box<dyn RowIterator>,
        filesort: Filesort,
        saved: SavedRows,
        rows_estimate: f64,
    ) -> SortingIterator {
        SortingIterator {
            source,
            filesort,
            saved,
            rows_estimate,
            rows: Vec::new(),
            order: Vec::new(),
            next: 0,
        }
    }

    /// `check_if_pq_applicable`: only the first rows are wanted, and there are many more.
    fn uses_queue(&self) -> bool {
        const PQ_SLOWNESS: f64 = 3.0;
        // shortcut: as many rows as fit into the default sort_buffer_size at 128 bytes each, compute `max_record_length` for the exact number.
        const ROWS_IN_BUFFER: u64 = 2048;
        let limit = self.filesort.limit;
        if self.rows_estimate < 0.0 {
            return limit < ROWS_IN_BUFFER;
        }
        limit != u64::MAX && (limit as f64) < self.rows_estimate.floor() / PQ_SLOWNESS
    }
}

impl RowIterator for SortingIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.saved.release(cx);
        self.rows.clear();
        self.order.clear();
        self.next = 0;
        self.source.init(cx)?;
        let queue_capacity = self.filesort.limit.saturating_add(1) as usize;
        let mut queue = self.uses_queue().then(BoundedQueue::default);
        let order = self.filesort.order.clone();
        while self.source.read(cx)? {
            cx.thd.check_killed()?;
            let mut key = Vec::new();
            make_sortkey(cx, &order, &mut key)?;
            let row = (key, self.saved.store(cx)?);
            let place = queue.as_ref().and_then(|q| q.next_place(queue_capacity));
            match place {
                Some(place) => self.rows[place] = row,
                None => self.rows.push(row),
            }
            let less = |a: usize, b: usize| key_less(&order, &self.rows[a].0, &self.rows[b].0);
            match (&mut queue, place) {
                (Some(q), Some(_)) => q.update_top(&less),
                (Some(q), None) => q.push(&less),
                (None, _) => {}
            }
        }
        let mut numbers = (0..self.rows.len()).collect();
        let less = |a: usize, b: usize| key_less(&order, &self.rows[a].0, &self.rows[b].0);
        sort_buffer(&mut numbers, self.filesort.limit, &less);
        self.order = numbers;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let Some(&place) = self.order.get(self.next) else {
            return Ok(false);
        };
        self.next += 1;
        self.saved.load(cx, &self.rows[place].1);
        Ok(true)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// The part of `TemptableAggregateIterator` that finds the groups: gives the rows of each one after the other, the groups in the order of
/// their first rows.
pub struct GroupingIterator {
    source: Box<dyn RowIterator>,
    group_fields: Vec<ItemId>,
    saved: SavedRows,
    groups: Vec<Vec<Saved>>,
    next: (usize, usize),
}

impl GroupingIterator {
    pub fn new(source: Box<dyn RowIterator>, group_fields: Vec<ItemId>, saved: SavedRows) -> GroupingIterator {
        GroupingIterator {
            source,
            group_fields,
            saved,
            groups: Vec::new(),
            next: (0, 0),
        }
    }
}

impl RowIterator for GroupingIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.groups.clear();
        self.next = (0, 0);
        self.source.init(cx)?;
        let mut numbers = HashMap::new();
        let fields: Vec<_> = self.group_fields.iter().map(|&item| ascending(item)).collect();
        while self.source.read(cx)? {
            cx.thd.check_killed()?;
            let mut key = Vec::new();
            make_sortkey(cx, &fields, &mut key)?;
            let number = *numbers.entry(key).or_insert(self.groups.len());
            if number == self.groups.len() {
                self.groups.push(Vec::new());
            }
            self.groups[number].push(self.saved.store(cx)?);
        }
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let (group, row) = self.next;
        let Some(rows) = self.groups.get(group) else {
            return Ok(false);
        };
        self.saved.load(cx, &rows[row]);
        self.next = if row + 1 < rows.len() {
            (group, row + 1)
        } else {
            (group + 1, 0)
        };
        Ok(true)
    }
    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {}
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

fn ascending(item: ItemId) -> crate::filesort::SortField {
    crate::filesort::SortField { item, reverse: false }
}

/// `MaterializeIterator` with deduplication: the first row of those with the same values in the select list.
pub struct DistinctIterator {
    source: Box<dyn RowIterator>,
    fields: Vec<ItemId>,
    seen: std::collections::HashSet<Vec<u8>>,
    /// The row before, which many are equal to where rows come in order.
    last: Vec<CachedItem>,
}

impl DistinctIterator {
    pub fn new(source: Box<dyn RowIterator>, fields: Vec<ItemId>) -> DistinctIterator {
        DistinctIterator {
            source,
            fields,
            seen: Default::default(),
            last: Vec::new(),
        }
    }
}

impl RowIterator for DistinctIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.seen.clear();
        self.fields.retain(|&f| !cx.items[f].base.hidden);
        self.last = self.fields.iter().map(|&f| CachedItem::new(f)).collect();
        self.source.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let fields: Vec<_> = self.fields.iter().map(|&item| ascending(item)).collect();
        while self.source.read(cx)? {
            cx.thd.check_killed()?;
            if update_item_cache_if_changed(&mut self.last, cx)?.is_none() && !self.seen.is_empty() {
                continue;
            }
            let mut key = Vec::new();
            make_sortkey(cx, &fields, &mut key)?;
            if self.seen.insert(key) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}
