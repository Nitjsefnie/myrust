// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/rowid_ordered_retrieval.cc, sql/range_optimizer/index_range_scan.cc (init_ror_merged_scan,
// row_in_ranges).

//! Scans of several indexes of a table side by side, each in the order of the positions of its rows: the rows that all of them have, or that one
//! of them has.

use super::basic_row_iterators::{check, handle_error, table_row_iterator};
use super::{IndexRangeScanIterator, RowIterator, with_clone};
use crate::range_optimizer::{IndexRangeScan, NEAR_MAX, NEAR_MIN, NO_MAX_RANGE, NO_MIN_RANGE};
use errors::HaError;
use handler::{HaExtra, Inited, PriorityQueue, Table, TransactionCtx, key_cmp};
use item::{EvalContext, TableId};
use session::{Reported, SqlMode};

/// An `IndexRangeScanIterator` of a merge (`in_ror_merged_scan`): it reads the columns of the index and the position of the row, through another
/// opening of the table, for an engine keeps one place only.
pub struct RowIdScanIterator {
    table: TableId,
    index: u32,
    /// The table itself reads this index.
    reuse_handler: bool,
    clone: Option<usize>,
    scan: IndexRangeScanIterator,
    last_rowid: Vec<u8>,
}

impl RowIdScanIterator {
    pub fn new(scan: IndexRangeScan) -> RowIdScanIterator {
        RowIdScanIterator {
            table: scan.table,
            index: scan.index,
            reuse_handler: scan.reuse_handler,
            clone: None,
            scan: IndexRangeScanIterator::new(scan, true),
            last_rowid: Vec::new(),
        }
    }

    /// Runs with the opening of the table that reads the index in its place.
    fn with_scan<R>(
        &mut self,
        cx: &mut EvalContext,
        run: impl FnOnce(&mut IndexRangeScanIterator, &mut EvalContext) -> R,
    ) -> R {
        let scan = &mut self.scan;
        match self.clone {
            Some(clone) => with_clone(cx, self.table, clone, |cx| run(scan, cx)),
            None => run(scan, cx),
        }
    }
}

impl RowIterator for RowIdScanIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        if self.reuse_handler {
            let _ = table.ha_index_or_rnd_end();
            table.prepare_for_position();
            self.scan.init(cx)?;
            let _ = cx.tables[self.table].file.extra(HaExtra::SecondarySortRowid);
            return Ok(());
        }
        let clone = match self.clone {
            Some(clone) => clone,
            None => *self.clone.insert(table.ha_clone(cx.thd)?),
        };
        table.end_clone_scan(cx.thd, clone);
        let opened = table.open_clone_index(cx.thd, clone, self.index, true);
        if let Some(clone) = &mut table.clones[clone] {
            let _ = clone.file.extra(HaExtra::SecondarySortRowid);
        }
        check(cx, self.table, opened)?;
        self.with_scan(cx, |scan, cx| scan.init(cx))
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if !self.with_scan(cx, |scan, cx| scan.read(cx))? {
            return Ok(false);
        }
        let table = &mut cx.tables[self.table];
        let Some(clone) = self.clone else {
            table.position();
            self.last_rowid.clone_from(&table.position);
            return Ok(true);
        };
        // All scans write into one record in MySQL.
        let Table {
            clones, record, share, ..
        } = table;
        let clone = clones[clone].as_mut().expect("it was put back");
        clone.position();
        self.last_rowid.clone_from(&clone.position);
        for field in clone.read_set.iter() {
            share.fields[field as usize].copy_data(&mut record[0], &clone.record[0]);
        }
        Ok(true)
    }

    fn last_rowid(&self) -> &[u8] {
        &self.last_rowid
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.scan.set_null_row_flag(cx, null_row);
    }

    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.with_scan(cx, |scan, cx| scan.unlock_row(cx));
    }
}

/// `row_in_ranges`: whether the row of the table is in one of the ranges, which are in order.
pub fn row_in_ranges(table: &Table, sql_mode: SqlMode, scan: &IndexRangeScan) -> bool {
    let share = &table.share;
    let parts = &share.keys[scan.index as usize].key_part;
    let compare = |key: &[u8]| key_cmp(sql_mode, &table.record[0], &share.fields, parts, key, false);
    let is_behind = |range: &crate::range_optimizer::QuickRange| {
        let order = (range.flag & NO_MAX_RANGE == 0).then(|| compare(&range.max_key));
        order.is_some_and(|o| o.is_gt() || o.is_eq() && range.flag & NEAR_MAX != 0)
    };
    let at = scan.ranges.partition_point(is_behind);
    scan.ranges.get(at).is_some_and(|range| {
        let order = (range.flag & NO_MIN_RANGE == 0).then(|| compare(&range.min_key));
        order.is_none_or(|o| o.is_gt() || o.is_eq() && range.flag & NEAR_MIN == 0)
    })
}

/// `RowIDIntersectionIterator`
pub struct RowIdIntersectionIterator {
    table: TableId,
    children: Vec<Box<dyn RowIterator>>,
    /// The ranges of the clustered primary key, which are not read.
    cpk_child: Option<IndexRangeScan>,
    retrieve_full_rows: bool,
    last_rowid: Vec<u8>,
}

impl RowIdIntersectionIterator {
    pub fn new(
        table: TableId,
        children: Vec<Box<dyn RowIterator>>,
        cpk_child: Option<IndexRangeScan>,
        retrieve_full_rows: bool,
    ) -> RowIdIntersectionIterator {
        RowIdIntersectionIterator {
            table,
            children,
            cpk_child,
            retrieve_full_rows,
            last_rowid: Vec::new(),
        }
    }

    /// The next row of a scan that is in the ranges of the primary key, too.
    fn skip_to_primary_range(&mut self, cx: &mut EvalContext, child: usize) -> Result<bool, Reported> {
        let Some(ranges) = &self.cpk_child else {
            return Ok(true);
        };
        let child = &mut self.children[child];
        while !row_in_ranges(&cx.tables[self.table], cx.thd.variables.sql_mode, ranges) {
            child.unlock_row(cx);
            if !child.read(cx)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The next position that all scans have.
    fn read_rowid(&mut self, cx: &mut EvalContext, current: &mut usize, holder: &mut usize) -> Result<bool, Reported> {
        let count = self.children.len();
        let mut confirmed = 1;
        while confirmed < count {
            *current = (*current + 1) % count;
            let child = &mut self.children[*current];
            let order = loop {
                if !child.read(cx)? {
                    return Ok(false);
                }
                let order = cx.tables[self.table].file.cmp_ref(child.last_rowid(), &self.last_rowid);
                if order.is_ge() {
                    break order;
                }
                child.unlock_row(cx);
            };
            if order.is_eq() {
                confirmed += 1;
                continue;
            }
            if !self.skip_to_primary_range(cx, *current)? {
                return Ok(false);
            }
            self.last_rowid.clear();
            self.last_rowid.extend(self.children[*current].last_rowid());
            self.children[*holder].unlock_row(cx);
            (*holder, confirmed) = (*current, 1);
        }
        Ok(true)
    }
}

impl RowIterator for RowIdIntersectionIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        if self.retrieve_full_rows && table.state.inited != Inited::Rnd {
            let _ = table.ha_index_or_rnd_end();
            let begun = table.ha_rnd_init(cx.thd, false);
            check(cx, self.table, begun)?;
        }
        self.children.iter_mut().try_for_each(|child| child.init(cx))
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let mut current = 0;
        loop {
            if !self.children[current].read(cx)? || !self.skip_to_primary_range(cx, current)? {
                cx.tables[self.table].set_no_row();
                return Ok(false);
            }
            self.last_rowid.clear();
            self.last_rowid.extend(self.children[current].last_rowid());
            // The scan that has read the candidate first holds its lock.
            let mut holder = current;
            let found = self.read_rowid(cx, &mut current, &mut holder);
            if !matches!(found, Ok(true)) {
                // After a deadlock there is no lock left.
                if !cx.thd.slot::<TransactionCtx>().rollback_request {
                    self.children[holder].unlock_row(cx);
                }
                cx.tables[self.table].set_no_row();
                return found;
            }
            if !self.retrieve_full_rows {
                cx.tables[self.table].set_found_row();
                return Ok(true);
            }
            let read = cx.tables[self.table].ha_rnd_pos(cx.thd, 0, &self.last_rowid);
            if read != Err(HaError::RECORD_DELETED) {
                return handle_error(cx, self.table, read);
            }
        }
    }

    fn last_rowid(&self) -> &[u8] {
        &self.last_rowid
    }
    table_row_iterator!();
}

/// `RowIDUnionIterator`
pub struct RowIdUnionIterator {
    table: TableId,
    children: Vec<Box<dyn RowIterator>>,
    /// The scans that have a row that was not given yet; that with the first position is on top.
    queue: PriorityQueue<usize>,
    prev_rowid: Option<Vec<u8>>,
}

impl RowIdUnionIterator {
    pub fn new(table: TableId, children: Vec<Box<dyn RowIterator>>) -> RowIdUnionIterator {
        RowIdUnionIterator {
            table,
            queue: PriorityQueue::with_capacity(children.len()),
            children,
            prev_rowid: None,
        }
    }
}

/// `Quick_ror_union_less`
fn comes_later(table: &Table, children: &[Box<dyn RowIterator>], a: usize, b: usize) -> bool {
    let order = table.file.cmp_ref(children[a].last_rowid(), children[b].last_rowid());
    order.is_gt()
}

impl RowIterator for RowIdUnionIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.prev_rowid = None;
        self.queue = PriorityQueue::with_capacity(self.children.len());
        for i in 0..self.children.len() {
            self.children[i].init(cx)?;
            if self.children[i].read(cx)? {
                let table = &cx.tables[self.table];
                self.queue.push(i, |&a, &b| comes_later(table, &self.children, a, b));
            }
        }
        let table = &mut cx.tables[self.table];
        let _ = table.ha_index_or_rnd_end();
        let begun = table.ha_rnd_init(cx.thd, false);
        check(cx, self.table, begun)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        loop {
            if self.queue.is_empty() {
                cx.tables[self.table].set_no_row();
                return Ok(false);
            }
            let top = self.queue.top();
            let rowid = self.children[top].last_rowid().to_vec();
            let found = self.children[top].read(cx)?;
            let table = &mut cx.tables[self.table];
            let less = |a: &usize, b: &usize| comes_later(table, &self.children, *a, *b);
            match found {
                true => self.queue.update_top(less),
                false => self.queue.pop(less),
            }
            let is_same = |prev: &Vec<u8>| table.file.cmp_ref(&rowid, prev).is_eq();
            if self.prev_rowid.as_ref().is_some_and(is_same) {
                continue;
            }
            let read = table.ha_rnd_pos(cx.thd, 0, &rowid);
            self.prev_rowid = Some(rowid);
            if read != Err(HaError::RECORD_DELETED) {
                return handle_error(cx, self.table, read);
            }
        }
    }
    table_row_iterator!();
}
