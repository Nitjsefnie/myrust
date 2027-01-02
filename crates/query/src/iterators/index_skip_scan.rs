// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/index_skip_scan.h, sql/range_optimizer/index_skip_scan.cc.

//! A range of a later part of an index, read behind each value that the parts before it have.

use super::RowIterator;
use super::basic_row_iterators::{check, handle_error, table_row_iterator};
use super::group_index_skip_scan::Reader;
use crate::range_optimizer::{EQ_RANGE, IndexSkipScan, NEAR_MAX, NEAR_MIN, NULL_RANGE};
use errors::HaError;
use handler::{Bitmap, HaResult, KeyRange, RkeyFunction, make_prev_keypart_map};
use item::{EvalContext, TableId};
use session::Reported;

/// `IndexSkipScanIterator`
pub struct IndexSkipScanIterator {
    table: TableId,
    scan: IndexSkipScan,
    seen_first_key: bool,
    is_prefix_valid: bool,
    /// Of each of the first parts, which of its values is looked for; `eq_prefix` has them.
    position: Vec<usize>,
    eq_prefix: Vec<u8>,
    /// The value of all parts before that of the range.
    distinct_prefix: Vec<u8>,
    /// `column_bitmap`: what the query reads, and the skipped parts.
    columns: Option<Bitmap>,
}

impl IndexSkipScanIterator {
    pub fn new(scan: IndexSkipScan) -> IndexSkipScanIterator {
        IndexSkipScanIterator {
            table: scan.table,
            seen_first_key: false,
            is_prefix_valid: false,
            position: vec![0; scan.eq_prefixes.len()],
            eq_prefix: Vec::new(),
            distinct_prefix: Vec::new(),
            columns: None,
            scan,
        }
    }

    fn set_eq_prefix(&mut self) {
        let values = self.scan.eq_prefixes.iter().zip(&self.position);
        self.eq_prefix = values.flat_map(|(values, &at)| values[at].iter().copied()).collect();
    }

    /// `next_eq_prefix`: the next values of the first parts, as the key is ordered. `false`: there are no more.
    fn next_eq_prefix(&mut self) -> bool {
        for (values, at) in self.scan.eq_prefixes.iter().zip(&mut self.position).rev() {
            *at += 1;
            if *at < values.len() {
                self.set_eq_prefix();
                return true;
            }
            *at = 0;
        }
        false
    }

    /// Finds the next value of the parts before the range that the conditions allow.
    fn next_prefix(&mut self, r: &mut Reader) -> HaResult<()> {
        let distinct_parts = self.scan.num_used_key_parts - 1;
        loop {
            if self.seen_first_key {
                let map = make_prev_keypart_map(distinct_parts);
                r.read(&self.distinct_prefix, map, RkeyFunction::ReadAfterKey)?;
            } else if self.eq_prefix.is_empty() {
                r.table.ha_index_first(r.thd)?;
            } else {
                let map = make_prev_keypart_map(self.scan.eq_prefixes.len() as u32);
                r.read(&self.eq_prefix, map, RkeyFunction::ReadKeyOrNext)?;
            }
            self.seen_first_key = true;
            let parts = &r.key().key_part[..distinct_parts as usize];
            self.distinct_prefix = r.saved_key(parts.iter().map(|p| u32::from(p.store_length)).sum());
            if self.eq_prefix.is_empty() || r.compare(&self.eq_prefix).is_eq() {
                return Ok(());
            }
            if !self.next_eq_prefix() {
                return Err(HaError::END_OF_FILE);
            }
            self.seen_first_key = false;
        }
    }

    fn read_range(&self, r: &mut Reader) -> HaResult<()> {
        let range = &self.scan.range;
        let parts = self.scan.num_used_key_parts;
        let (min, max) = (
            [&self.distinct_prefix[..], &range.min_key].concat(),
            [&self.distinct_prefix[..], &range.max_key].concat(),
        );
        // Without an end of its own the range goes as far as the value of the parts before it.
        let map = |end: &[u8]| make_prev_keypart_map(if end.is_empty() { parts - 1 } else { parts });
        let start = KeyRange {
            key: &min,
            keypart_map: map(&range.min_key),
            flag: match () {
                () if range.min_key.is_empty() => RkeyFunction::ReadKeyOrNext,
                () if range.flag & (EQ_RANGE | NULL_RANGE) != 0 => RkeyFunction::ReadKeyExact,
                () if range.flag & NEAR_MIN != 0 => RkeyFunction::ReadAfterKey,
                () => RkeyFunction::ReadKeyOrNext,
            },
        };
        let end = KeyRange {
            key: &max,
            keypart_map: map(&range.max_key),
            flag: match range.flag & NEAR_MAX != 0 && !range.max_key.is_empty() {
                true => RkeyFunction::ReadBeforeKey,
                false => RkeyFunction::ReadAfterKey,
            },
        };
        r.table
            .ha_read_range_first(r.thd, Some(start), Some(end), range.flag & EQ_RANGE != 0, None)
    }

    fn read_row(&mut self, r: &mut Reader) -> HaResult<()> {
        loop {
            r.thd.check_killed().map_err(|_| HaError::QUERY_INTERRUPTED)?;
            let read = if self.is_prefix_valid {
                r.table.ha_read_range_next(r.thd, None)
            } else {
                self.next_prefix(r)?;
                self.is_prefix_valid = true;
                self.read_range(r)
            };
            match read {
                Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => self.is_prefix_valid = false,
                read => return read,
            }
        }
    }

    /// Runs with the columns of `columns`.
    fn with_columns<T>(&mut self, cx: &mut EvalContext, run: impl FnOnce(&mut Self, &mut EvalContext) -> T) -> T {
        let Some(columns) = self.columns.take() else {
            return run(self, cx);
        };
        let own = std::mem::replace(&mut cx.tables[self.table].read_set, columns);
        let result = run(self, cx);
        self.columns = Some(std::mem::replace(&mut cx.tables[self.table].read_set, own));
        result
    }
}

impl RowIterator for IndexSkipScanIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        // `empty_record`
        table.restore_default_values();
        table.set_keyread(true);
        let _ = table.ha_index_or_rnd_end();
        let mut columns = table.read_set.clone();
        let parts = &table.share.keys[self.scan.index as usize].key_part;
        for part in &parts[..self.scan.num_used_key_parts as usize - 1] {
            columns.set(part.field_index.into());
        }
        self.columns = Some(columns);
        self.with_columns(cx, |me, cx| {
            let begun = cx.tables[me.table].ha_index_init(cx.thd, me.scan.index, true);
            check(cx, me.table, begun)
        })?;
        (self.seen_first_key, self.is_prefix_valid) = (false, false);
        self.position.fill(0);
        self.set_eq_prefix();
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let read = self.with_columns(cx, |me, cx| {
            let (id, index) = (me.table, me.scan.index);
            me.read_row(&mut Reader::new(cx, id, index))
        });
        cx.thd.check_killed()?;
        handle_error(cx, self.table, read)
    }
    table_row_iterator!();
}
