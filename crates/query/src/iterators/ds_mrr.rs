// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.h (RANGE_SEQ_IF, DsMrr_impl), sql/handler.cc (multi_range_read_next, DsMrr_impl).

//! Multi-range read: the rows in many ranges of one index, either as the index has them, or in the order in which the table has them: another
//! opening of the table reads the index and fills a buffer with positions, which are sorted.

use super::PushedCondition;
use super::basic_row_iterators::{check, handle_error};
use crate::range_optimizer::{EQ_RANGE, NULL_RANGE, UNIQUE_RANGE};
use handler::{KeyRange, Table};
use item::{EvalContext, OpenTables, TableId};
use session::Reported;

/// `KEY_MULTI_RANGE`
pub struct KeyMultiRange<'a> {
    pub start: Option<KeyRange<'a>>,
    pub end: Option<KeyRange<'a>>,
    pub flag: u32,
}

/// `RANGE_SEQ_IF`: who knows the ranges.
pub trait RangeSequence {
    /// `init`: begins with the first range again.
    fn rewind(&mut self);
    /// `next`: goes to the next range; `false`: there is none.
    fn advance(&mut self, cx: &mut EvalContext) -> Result<bool, Reported>;
    /// The range that `advance` went to.
    fn range(&self) -> KeyMultiRange<'_>;
    /// `KEY_MULTI_RANGE::ptr`: what the caller knows that range by.
    fn range_info(&self) -> u32 {
        0
    }
    /// `skip_record`: a row of this range is no longer wanted.
    fn skip_record(&self, _range_info: u32) -> bool {
        false
    }
}

/// `handler::multi_range_read_init`, `multi_range_read_next`: one range after the other.
#[derive(Default)]
pub struct MultiRangeRead {
    have_range: bool,
}

impl MultiRangeRead {
    pub fn restart(&mut self, ranges: &mut impl RangeSequence) {
        self.have_range = false;
        ranges.rewind();
    }

    /// Reads the next row with the index that is open.
    pub fn read(
        &mut self,
        cx: &mut EvalContext,
        table: TableId,
        ranges: &mut impl RangeSequence,
        pushed: &mut PushedCondition,
    ) -> Result<bool, Reported> {
        // A range of one value of a unique key has one row at most.
        if self.have_range && ranges.range().flag & (UNIQUE_RANGE | EQ_RANGE | NULL_RANGE) != UNIQUE_RANGE | EQ_RANGE {
            let read = pushed.read(cx, table, |table, thd, cond| table.ha_read_range_next(thd, cond));
            if handle_error(cx, table, read)? {
                return Ok(true);
            }
        }
        loop {
            self.have_range = ranges.advance(cx)?;
            if !self.have_range {
                return Ok(false);
            }
            let KeyMultiRange { start, end, flag } = ranges.range();
            let read = pushed.read(cx, table, |table, thd, cond| {
                table.ha_read_range_first(thd, start, end, flag & EQ_RANGE != 0, cond)
            });
            if handle_error(cx, table, read)? {
                return Ok(true);
            }
        }
    }
}

/// Lets `run` find a clone of the table in its place.
pub fn with_clone<R>(cx: &mut EvalContext, table: TableId, clone: usize, run: impl FnOnce(&mut EvalContext) -> R) -> R {
    let place = |tables: &mut OpenTables, with: Option<Box<Table>>| {
        std::mem::replace(&mut tables.tables[table.0 as usize], with)
    };
    // The expression that tells the partition of a row is there once.
    let lend_function = |from: &mut Table, to: &mut Table| {
        if let (Some(from), Some(to)) = (&mut from.part_info, &mut to.part_info) {
            std::mem::swap(&mut from.function, &mut to.function);
        }
    };
    let mut real = place(cx.tables, None).expect("the table is open");
    let mut other = real.clones[clone].take().expect("nobody uses it");
    lend_function(&mut real, &mut other);
    place(cx.tables, Some(other));
    let result = run(cx);
    let mut other = place(cx.tables, None).expect("it was put there");
    lend_function(&mut other, &mut real);
    real.clones[clone] = Some(other);
    place(cx.tables, Some(real));
    result
}

/// `DsMrr_impl`
pub struct DsMrr {
    /// `use_default_impl`: one range after the other, by the index that the caller opened.
    use_default_impl: bool,
    /// `h2`
    clone: Option<usize>,
    /// `is_mrr_assoc`: the caller wants to know the range of each row.
    is_assoc: bool,
    buffer_size: usize,
    /// How many positions fit into the buffer.
    capacity: usize,
    scan: MultiRangeRead,
    /// The positions one after the other, and for each its place there with its range, sorted by position.
    positions: Vec<u8>,
    rows: Vec<(usize, u32)>,
    next: usize,
    eof: bool,
}

/// `sizeof(void *)`: what the range of a row takes in the buffer.
pub const RANGE_INFO_SIZE: usize = 8;

impl DsMrr {
    pub fn new(buffer_size: usize, is_assoc: bool, use_default_impl: bool) -> DsMrr {
        DsMrr {
            use_default_impl,
            clone: None,
            is_assoc,
            buffer_size,
            capacity: 0,
            scan: MultiRangeRead::default(),
            positions: Vec::new(),
            rows: Vec::new(),
            next: 0,
            eof: false,
        }
    }

    pub fn set_buffer_size(&mut self, size: usize) {
        self.buffer_size = size;
    }

    /// `dsmrr_init`; `restarts`: the scan of the index is begun anew.
    pub fn init(
        &mut self,
        cx: &mut EvalContext,
        table: TableId,
        key: u32,
        restarts: bool,
        ranges: &mut impl RangeSequence,
        pushed: &mut PushedCondition,
    ) -> Result<(), Reported> {
        if self.use_default_impl {
            self.scan.restart(ranges);
            return Ok(());
        }
        if self.is_assoc {
            cx.thd.shared.status.ha_multi_range_read_init_count.add(1);
        }
        let open = &mut cx.tables[table];
        let elem_size = open.file.ref_length() as usize + usize::from(self.is_assoc) * RANGE_INFO_SIZE;
        self.capacity = (self.buffer_size / elem_size).max(1);
        let clone = match self.clone {
            Some(clone) => clone,
            None => {
                let clone = open.ha_clone(cx.thd)?;
                open.prepare_for_position();
                *self.clone.insert(clone)
            }
        };
        if restarts {
            open.end_clone_scan(cx.thd, clone);
        }
        if open.clones[clone]
            .as_ref()
            .is_some_and(|c| c.state.inited == handler::Inited::None)
        {
            let opened = open.open_clone_index(cx.thd, clone, key, false);
            check(cx, table, opened)?;
        }
        let _ = cx.tables[table].ha_index_or_rnd_end();
        self.scan.restart(ranges);
        self.fill_buffer(cx, table, ranges, pushed)?;
        let begun = cx.tables[table].ha_rnd_init(cx.thd, false);
        check(cx, table, begun)
    }

    /// `dsmrr_fill_buffer`
    fn fill_buffer(
        &mut self,
        cx: &mut EvalContext,
        table: TableId,
        ranges: &mut impl RangeSequence,
        pushed: &mut PushedCondition,
    ) -> Result<(), Reported> {
        self.positions.clear();
        self.rows.clear();
        self.next = 0;
        let clone = self.clone.expect("init made it");
        with_clone(cx, table, clone, |cx| {
            while self.rows.len() < self.capacity {
                if !self.scan.read(cx, table, ranges, pushed)? {
                    self.eof = true;
                    return Ok(());
                }
                let open = &mut cx.tables[table];
                open.position();
                self.rows.push((self.positions.len(), ranges.range_info()));
                self.positions.extend(&open.position);
            }
            self.eof = false;
            Ok(())
        })?;
        let open = &cx.tables[table];
        let length = open.file.ref_length() as usize;
        let position = |at: usize| &self.positions[at..at + length];
        self.rows
            .sort_by(|a, b| open.file.cmp_ref(position(a.0), position(b.0)));
        Ok(())
    }

    /// `dsmrr_next`: the range of the row that was read; `None` after the last one.
    pub fn read(
        &mut self,
        cx: &mut EvalContext,
        table: TableId,
        ranges: &mut impl RangeSequence,
        pushed: &mut PushedCondition,
    ) -> Result<Option<u32>, Reported> {
        if self.use_default_impl {
            while self.scan.read(cx, table, ranges, pushed)? {
                if !ranges.skip_record(ranges.range_info()) {
                    return Ok(Some(ranges.range_info()));
                }
            }
            return Ok(None);
        }
        loop {
            if self.next == self.rows.len() {
                if !self.eof {
                    self.fill_buffer(cx, table, ranges, pushed)?;
                }
                if self.next == self.rows.len() {
                    cx.tables[table].set_no_row();
                    return Ok(None);
                }
            }
            let (at, range_info) = self.rows[self.next];
            self.next += 1;
            if self.is_assoc && ranges.skip_record(range_info) {
                continue;
            }
            let open = &mut cx.tables[table];
            let length = open.file.ref_length() as usize;
            let read = open.ha_rnd_pos(cx.thd, 0, &self.positions[at..at + length]);
            return Ok(handle_error(cx, table, read)?.then_some(range_info));
        }
    }
}
