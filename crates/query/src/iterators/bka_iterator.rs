// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/bka_iterator.h, sql/iterators/bka_iterator.cc.

//! Batched key access: outer rows are put into a buffer, and the inner rows of all of them are read at once, in the order in which the table
//! has them.

use super::basic_row_iterators::{check, table_row_iterator};
use super::ds_mrr::{DsMrr, KeyMultiRange, RangeSequence};
use super::ref_row_iterators::construct_lookup;
use super::{JoinKind, PushedCondition, RowIterator, SingleRowLookups};
use crate::access_path::BkaJoinPath;
use crate::pack_rows::TableCollection;
use crate::range_optimizer::EQ_RANGE;
use crate::sql_opt_exec_shared::IndexLookup;
use handler::{Inited, KeyRange, RkeyFunction, make_prev_keypart_map};
use item::{EvalContext, TableId};
use session::Reported;
use std::cell::RefCell;
use std::rc::Rc;

/// What the join and the reader of its inner table share.
#[derive(Clone, Debug, Default)]
pub struct BkaBatch {
    /// `None` until the iterators are made.
    pub kind: Option<JoinKind>,
    pub outer_tables: TableCollection,
    rows: Vec<Vec<u8>>,
    /// `m_match_flag_buffer`: which outer rows have a match. Empty for an inner join.
    matched: Vec<bool>,
    /// `m_last_row_returned`
    last_row: usize,
    mrr_buffer_size: usize,
}

impl BkaBatch {
    /// `NeedMatchFlags`
    fn needs_match_flags(&self) -> bool {
        self.kind != Some(JoinKind::Inner)
    }
}

/// Which rows come next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    NeedOuter,
    ReturningJoined,
    ReturningNullComplemented,
    End,
}

/// `sizeof(BufferRow)`
const BUFFER_ROW_SIZE: usize = 16;

/// `BKAIterator`
pub struct BkaIterator {
    outer: Box<dyn RowIterator>,
    inner: Box<dyn RowIterator>,
    batch: Rc<RefCell<BkaBatch>>,
    kind: JoinKind,
    bytes_for_inner_row: usize,
    /// For the inner rows that are expected for an outer one.
    bytes_per_row: usize,
    single_row_lookups: SingleRowLookups,
    state: State,
    bytes_used: usize,
    end_of_outer_rows: bool,
    outer_row: Vec<u8>,
    /// `outer_row` found no room in the batch before.
    has_row_from_previous_batch: bool,
    /// The next outer row that may be without a match.
    current: usize,
}

impl BkaIterator {
    pub fn new(
        outer: Box<dyn RowIterator>,
        inner: Box<dyn RowIterator>,
        path: &BkaJoinPath,
        single_row_lookups: SingleRowLookups,
    ) -> BkaIterator {
        let bytes_per_row = path.mrr_length_per_rec as f64 * f64::from(path.rec_per_key as f32).max(1.0);
        BkaIterator {
            outer,
            inner,
            batch: path.batch.clone(),
            kind: path.kind,
            bytes_for_inner_row: path.mrr_length_per_rec,
            bytes_per_row: bytes_per_row.round_ties_even() as usize,
            single_row_lookups,
            state: State::NeedOuter,
            bytes_used: 0,
            end_of_outer_rows: false,
            outer_row: Vec::new(),
            has_row_from_previous_batch: false,
            current: 0,
        }
    }

    fn begin_new_batch(&mut self) {
        self.batch.borrow_mut().rows.clear();
        self.bytes_used = 0;
        self.state = State::NeedOuter;
        self.single_row_lookups.invalidate();
    }

    /// Fills the batch and begins to read its inner rows.
    fn read_outer_rows(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let max_memory = cx.thd.variables.join_buffer_size as usize;
        let batch = self.batch.clone();
        loop {
            if self.has_row_from_previous_batch {
                // The records have other rows by now.
                self.has_row_from_previous_batch = false;
                let batch = batch.borrow();
                batch.outer_tables.load(cx.thd, cx.tables, &self.outer_row);
            } else {
                if !self.outer.read(cx)? {
                    self.end_of_outer_rows = true;
                    break;
                }
                let batch = batch.borrow();
                batch.outer_tables.request_row_id(cx.tables);
                batch.outer_tables.store(cx.tables, &mut self.outer_row);
            }
            let batch = &mut *batch.borrow_mut();
            let (count, size) = (batch.rows.len() + 1, self.outer_row.len());
            let mut needed = self.bytes_used + size + (self.bytes_per_row + BUFFER_ROW_SIZE) * count;
            if batch.needs_match_flags() {
                needed += count.div_ceil(8);
            }
            if count > 1 && needed > max_memory {
                self.has_row_from_previous_batch = true;
                break;
            }
            batch.rows.push(self.outer_row.clone());
            self.bytes_used += size;
        }
        {
            let batch = &mut *batch.borrow_mut();
            let count = batch.rows.len();
            if count == 0 {
                self.state = State::End;
                return Ok(false);
            }
            let wanted = self.bytes_per_row * count;
            let left = max_memory.saturating_sub(self.bytes_used);
            batch.mrr_buffer_size = if self.bytes_used + wanted < max_memory {
                // More, in case the estimate is too low.
                (wanted * 2 + 16384).min(left)
            } else {
                // One row must fit, even if that is over the limit.
                left.max(self.bytes_for_inner_row)
            };
            batch.matched.clear();
            if batch.needs_match_flags() {
                batch.matched.resize(count, false);
            }
        }
        self.inner.init(cx)?;
        self.state = State::ReturningJoined;
        self.inner.set_null_row_flag(cx, false);
        Ok(true)
    }

    fn batch_finished(&mut self) {
        if self.end_of_outer_rows {
            self.state = State::End;
        } else {
            self.begin_new_batch();
        }
    }

    /// The next outer row without a match.
    fn make_null_complemented_row(&mut self, cx: &mut EvalContext) -> bool {
        let batch = self.batch.borrow();
        while let Some(row) = batch.rows.get(self.current) {
            let matched = batch.matched[self.current];
            self.current += 1;
            if !matched {
                batch.outer_tables.load(cx.thd, cx.tables, row);
                return true;
            }
        }
        drop(batch);
        self.inner.set_null_row_flag(cx, false);
        false
    }
}

impl RowIterator for BkaIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.begin_new_batch();
        self.end_of_outer_rows = false;
        self.has_row_from_previous_batch = false;
        self.outer.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        loop {
            match self.state {
                State::End => return Ok(false),
                State::NeedOuter => {
                    if !self.read_outer_rows(cx)? {
                        return Ok(false);
                    }
                }
                State::ReturningJoined => {
                    if self.inner.read(cx)? {
                        let batch = &mut *self.batch.borrow_mut();
                        if let Some(matched) = batch.matched.get_mut(batch.last_row) {
                            *matched = true;
                        }
                        if self.kind == JoinKind::Anti {
                            continue;
                        }
                        return Ok(true);
                    }
                    if matches!(self.kind, JoinKind::Outer | JoinKind::Anti) {
                        self.state = State::ReturningNullComplemented;
                        self.current = 0;
                        self.inner.set_null_row_flag(cx, true);
                    } else {
                        self.batch_finished();
                    }
                }
                State::ReturningNullComplemented => {
                    if self.make_null_complemented_row(cx) {
                        return Ok(true);
                    }
                    self.batch_finished();
                }
            }
        }
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.outer.set_null_row_flag(cx, null_row);
        self.inner.set_null_row_flag(cx, null_row);
    }

    /// The outer row may still be joined with others.
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        if self.state == State::ReturningJoined {
            self.inner.unlock_row(cx);
        }
    }
}

/// `MultiRangeRowIterator`
pub struct MultiRangeRowIterator {
    table: TableId,
    lookup: IndexLookup,
    batch: Rc<RefCell<BkaBatch>>,
    mrr: DsMrr,
    pushed: PushedCondition,
    /// The outer row whose key is looked up next, and that of the range now.
    next: usize,
    current: usize,
}

impl MultiRangeRowIterator {
    pub fn new(
        table: TableId,
        lookup: IndexLookup,
        batch: Rc<RefCell<BkaBatch>>,
        mrr_is_on: bool,
    ) -> MultiRangeRowIterator {
        MultiRangeRowIterator {
            table,
            pushed: PushedCondition::new(lookup.index_condition),
            lookup,
            batch,
            mrr: DsMrr::new(0, true, !mrr_is_on),
            next: 0,
            current: 0,
        }
    }
}

/// `MrrInitCallback`, `MrrNextCallback`, `MrrSkipRecord`: a range for the key of each outer row.
struct Keys<'a> {
    batch: &'a BkaBatch,
    lookup: &'a mut IndexLookup,
    next: &'a mut usize,
    current: &'a mut usize,
}

impl RangeSequence for Keys<'_> {
    fn rewind(&mut self) {
        *self.next = 0;
    }

    fn advance(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        while let Some(row) = self.batch.rows.get(*self.next) {
            self.batch.outer_tables.load(cx.thd, cx.tables, row);
            *self.current = *self.next;
            *self.next += 1;
            if construct_lookup(cx, self.lookup)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn range(&self) -> KeyMultiRange<'_> {
        let key = |flag| KeyRange {
            key: &self.lookup.key_buff.buf[..self.lookup.key_length as usize],
            keypart_map: make_prev_keypart_map(self.lookup.key_parts),
            flag,
        };
        KeyMultiRange {
            start: Some(key(RkeyFunction::ReadKeyExact)),
            end: Some(key(RkeyFunction::ReadAfterKey)),
            flag: EQ_RANGE,
        }
    }

    fn range_info(&self) -> u32 {
        *self.current as u32
    }

    fn skip_record(&self, row: u32) -> bool {
        matches!(self.batch.kind, Some(JoinKind::Semi | JoinKind::Anti)) && self.batch.matched[row as usize]
    }
}

impl RowIterator for MultiRangeRowIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let batch = self.batch.borrow();
        let key = self.lookup.key.expect("the table is read by an index");
        if cx.tables[self.table].state.inited == Inited::None {
            let begun = cx.tables[self.table].ha_index_init(cx.thd, key, true);
            check(cx, self.table, begun)?;
        }
        self.mrr.set_buffer_size(batch.mrr_buffer_size);
        let (lookup, next, current) = (&mut self.lookup, &mut self.next, &mut self.current);
        let keys = &mut Keys {
            batch: &batch,
            lookup,
            next,
            current,
        };
        self.mrr.init(cx, self.table, key, false, keys, &mut self.pushed)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let row = {
            let batch = self.batch.borrow();
            let (lookup, next, current) = (&mut self.lookup, &mut self.next, &mut self.current);
            let keys = &mut Keys {
                batch: &batch,
                lookup,
                next,
                current,
            };
            let Some(row) = self.mrr.read(cx, self.table, keys, &mut self.pushed)? else {
                return Ok(false);
            };
            batch.outer_tables.load(cx.thd, cx.tables, &batch.rows[row as usize]);
            row
        };
        self.batch.borrow_mut().last_row = row as usize;
        Ok(true)
    }
    table_row_iterator!();
}
