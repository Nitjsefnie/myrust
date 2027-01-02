// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/index_range_scan.cc, sql/range_optimizer/reverse_index_range_scan.cc,
// sql/range_optimizer/geometry_index_range_scan.cc, sql/handler.cc (multi_range_read_next).

//! Reads the rows in ranges of an index.

use super::basic_row_iterators::{check, handle_error, table_row_iterator};
use super::ds_mrr::{DsMrr, KeyMultiRange, RangeSequence};
use super::{PushedCondition, RowIterator};
use crate::range_optimizer::*;
use errors::HaError;
use handler::{HaResult, IndexRead, Inited, KeyRange, RkeyFunction, key_cmp};
use item::{EvalContext, TableId};
use session::Reported;

/// `IndexRangeScanIterator`, `ReverseIndexRangeScanIterator`, `GeometryIndexRangeScanIterator`
pub struct IndexRangeScanIterator {
    table: TableId,
    scan: IndexRangeScan,
    is_covering: bool,
    /// The range that is read now, and whether its first row was.
    current: usize,
    started: bool,
    pushed: PushedCondition,
    /// Reads the rows by their positions, if that is what the plan says.
    mrr: Option<DsMrr>,
}

/// `quick_range_seq_init`, `quick_range_seq_next`
struct Ranges<'a> {
    ranges: &'a [QuickRange],
    /// The number of the range after the one that is read.
    next: &'a mut usize,
}

impl RangeSequence for Ranges<'_> {
    fn rewind(&mut self) {
        *self.next = 0;
    }
    fn advance(&mut self, _: &mut EvalContext) -> Result<bool, Reported> {
        *self.next += 1;
        Ok(*self.next <= self.ranges.len())
    }
    fn range(&self) -> KeyMultiRange<'_> {
        let range = &self.ranges[*self.next - 1];
        KeyMultiRange {
            start: range.first_key(),
            end: range.end_key(),
            flag: range.flag,
        }
    }
}

impl IndexRangeScanIterator {
    pub fn new(scan: IndexRangeScan, is_covering: bool) -> IndexRangeScanIterator {
        let pushed = PushedCondition::new(scan.index_condition);
        let mrr = scan
            .reads_by_position()
            .then(|| DsMrr::new(scan.mrr_buffer_size, false, false));
        IndexRangeScanIterator {
            table: scan.table,
            scan,
            is_covering,
            current: 0,
            started: false,
            pushed,
            mrr,
        }
    }

    fn read_forward(&mut self, cx: &mut EvalContext) -> HaResult<()> {
        let id = self.table;
        while let Some(range) = self.scan.ranges.get(self.current) {
            let read = if self.started {
                match range.flag & (UNIQUE_RANGE | EQ_RANGE) == UNIQUE_RANGE | EQ_RANGE
                    && range.flag & crate::range_optimizer::NULL_RANGE == 0
                {
                    // There is one row at most.
                    true => Err(HaError::END_OF_FILE),
                    false => self
                        .pushed
                        .read(cx, id, |table, thd, cond| table.ha_read_range_next(thd, cond)),
                }
            } else {
                self.started = true;
                let is_eq = range.flag & EQ_RANGE != 0;
                self.pushed.read(cx, id, |table, thd, cond| {
                    table.ha_read_range_first(thd, range.first_key(), range.end_key(), is_eq, cond)
                })
            };
            match read {
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => {
                    self.current += 1;
                    self.started = false;
                }
                read => return read,
            }
        }
        Err(HaError::END_OF_FILE)
    }

    fn read_backward(&mut self, cx: &mut EvalContext) -> HaResult<()> {
        let id = self.table;
        let share = cx.tables[id].share.clone();
        let key = &share.keys[self.scan.index as usize];
        while let Some(place) = self.scan.ranges.len().checked_sub(self.current + 1) {
            let range = &self.scan.ranges[place];
            // Rows with the same key are wanted backwards, too, if the order goes on with the primary key.
            // So they are when the value is only that of the first columns.
            let is_whole = range.max_key.len() == key.key_length as usize;
            let is_eq = range.flag & EQ_RANGE != 0 && is_whole && !self.scan.using_extended_key_parts;
            if !self.started && self.scan.index_condition.is_some() {
                // Without it the engine would go on behind the range until a row meets the condition.
                let end = range.first_key().filter(|_| !is_eq);
                cx.tables[id].set_end_range(end.as_ref(), !is_eq);
            }
            let how = if self.started {
                match () {
                    () if is_eq && range.flag & UNIQUE_RANGE != 0 => None,
                    () if is_eq => Some(IndexRead::NextSame(&range.min_key)),
                    () => Some(IndexRead::Prev),
                }
            } else if is_eq {
                let how = key.range(&range.min_key, range.min_keypart_map, RkeyFunction::ReadKeyExact);
                Some(IndexRead::Key(how))
            } else if range.flag & NO_MAX_RANGE != 0 {
                Some(IndexRead::LastRow)
            } else {
                let flag = match range.flag & NEAR_MAX != 0 {
                    true => RkeyFunction::ReadBeforeKey,
                    false => RkeyFunction::ReadPrefixLastOrPrev,
                };
                Some(IndexRead::Key(KeyRange {
                    key: &range.max_key,
                    keypart_map: range.max_keypart_map,
                    flag,
                }))
            };
            let read = how.map_or(Err(HaError::END_OF_FILE), |how| {
                self.pushed
                    .read(cx, id, |table, thd, cond| table.ha_index(thd, how, cond))
            });
            self.started = true;
            let is_before = || {
                // `cmp_prev`
                if is_eq || range.flag & NO_MIN_RANGE != 0 || range.min_key.is_empty() {
                    return false;
                }
                let mode = cx.thd.variables.sql_mode;
                let order = key_cmp(
                    mode,
                    &cx.tables[id].record[0],
                    &share.fields,
                    &key.key_part,
                    &range.min_key,
                    false,
                );
                order.is_lt() || order.is_eq() && range.flag & NEAR_MIN != 0
            };
            match read {
                Ok(()) if is_before() => {}
                Ok(()) => return Ok(()),
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => {}
                Err(error) => return Err(error),
            }
            self.current += 1;
            self.started = false;
        }
        Err(HaError::END_OF_FILE)
    }
}

impl RowIterator for IndexRangeScanIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        // `empty_record`
        table.restore_default_values();
        if let Some(mrr) = &mut self.mrr {
            let _ = table.ha_index_or_rnd_end();
            let begun = table.ha_index_init(cx.thd, self.scan.index, false);
            check(cx, self.table, begun)?;
            let ranges = &mut Ranges {
                ranges: &self.scan.ranges,
                next: &mut self.current,
            };
            return mrr.init(cx, self.table, self.scan.index, true, ranges, &mut self.pushed);
        }
        if table.state.inited == Inited::None {
            if self.is_covering {
                table.set_keyread(true);
            }
            let result = table.ha_index_init(cx.thd, self.scan.index, self.scan.sorted || self.scan.reverse);
            check(cx, self.table, result)?;
        }
        (self.current, self.started) = (0, false);
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if let Some(mrr) = &mut self.mrr {
            let ranges = &mut Ranges {
                ranges: &self.scan.ranges,
                next: &mut self.current,
            };
            return Ok(mrr.read(cx, self.table, ranges, &mut self.pushed)?.is_some());
        }
        let read = match self.scan.reverse {
            true => self.read_backward(cx),
            false => self.read_forward(cx),
        };
        handle_error(cx, self.table, read)
    }
    table_row_iterator!();
}
