// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/group_index_skip_scan.h, sql/range_optimizer/group_index_skip_scan.cc.

//! One row for each group of an index, which jumps from group to group: for DISTINCT, and for GROUP BY with MIN and MAX, whose values it finds
//! at the ends of the group.

use super::RowIterator;
use super::basic_row_iterators::{check, handle_error, table_row_iterator};
use crate::range_optimizer::{
    EQ_RANGE, GroupIndexSkipScan, NEAR_MAX, NEAR_MIN, NO_MAX_RANGE, NO_MIN_RANGE, NULL_RANGE, QuickRange, UNIQUE_RANGE,
};
use errors::HaError;
use handler::{HaResult, Key, KeyPart, KeyRange, RkeyFunction, Table, TableShare, is_index_access_error};
use handler::{key_cmp, key_copy, key_restore, make_keypart_map, make_prev_keypart_map};
use item::{EvalContext, ItemId, ItemKind, TableId};
use session::{Reported, SqlMode, Thd};
use std::cmp::Ordering;
use std::sync::Arc;

/// `GroupIndexSkipScanIterator`
pub struct GroupIndexSkipScanIterator {
    table: TableId,
    scan: GroupIndexSkipScan,
    seen_eof: bool,
    seen_first_key: bool,
    /// The prefix of the last group.
    last_prefix: Vec<u8>,
    /// That of this one, with the values of the infix and an end of the range of MIN or MAX behind it.
    group_prefix: Vec<u8>,
    /// `cur_prefix_range_idx`, `last_prefix_range`
    next_prefix_range: usize,
    prefix_range: Option<usize>,
    infix_position: Vec<usize>,
    seen_all_infix_ranges: bool,
}

/// What a read needs: the table and the key.
pub(super) struct Reader<'a> {
    pub thd: &'a mut Thd,
    pub table: &'a mut Table,
    share: Arc<TableShare>,
    index: usize,
}

impl<'a> Reader<'a> {
    pub fn new(cx: &'a mut EvalContext, id: TableId, index: u32) -> Reader<'a> {
        let table = &mut cx.tables[id];
        Reader {
            thd: &mut *cx.thd,
            share: table.share.clone(),
            table,
            index: index as usize,
        }
    }
    pub fn key(&self) -> &Key {
        &self.share.keys[self.index]
    }
    fn mode(&self) -> SqlMode {
        self.thd.variables.sql_mode
    }
    /// `ha_index_read_map`
    pub fn read(&mut self, key: &[u8], map: u64, flag: RkeyFunction) -> HaResult<()> {
        let range = self.share.keys[self.index].range(key, map, flag);
        self.table.ha_index_read(self.thd, range)
    }
    /// The row with the beginning of a key.
    pub fn compare(&self, key: &[u8]) -> Ordering {
        self.compare_parts(&self.key().key_part, key)
    }
    fn compare_parts(&self, parts: &[KeyPart], key: &[u8]) -> Ordering {
        let (row, fields) = (&self.table.record[0], &self.share.fields);
        key_cmp(self.mode(), row, fields, parts, key, false)
    }
    pub fn saved_key(&self, length: u32) -> Vec<u8> {
        let mut key = vec![0; length as usize];
        key_copy(&mut key, &self.table.record[0], &self.share.fields, self.key(), length);
        key
    }
    fn restore_key(&mut self, key: &[u8]) {
        let (fields, index) = (&self.share.fields, &self.share.keys[self.index]);
        key_restore(
            self.thd,
            &mut self.table.record[0],
            key,
            fields,
            index,
            key.len() as u32,
        );
    }
}

/// `make_min_endpoint`, `make_max_endpoint` with a length: the first parts of an end.
fn shortened(end: Option<KeyRange<'_>>, length: usize, map: u64) -> Option<KeyRange<'_>> {
    end.map(|end| KeyRange {
        key: &end.key[..end.key.len().min(length)],
        keypart_map: end.keypart_map & map,
        flag: end.flag,
    })
}

/// `get_search_mode`: how the first candidate for MIN or MAX in a range is looked up.
fn get_search_mode(range: &QuickRange, is_asc: bool, is_min: bool) -> RkeyFunction {
    use RkeyFunction::*;
    let (no_end, near) = match is_min {
        true => (NO_MIN_RANGE, NEAR_MIN),
        false => (NO_MAX_RANGE, NEAR_MAX),
    };
    let is_first = is_min == is_asc;
    if range.flag & no_end != 0 {
        return if is_first { ReadKeyExact } else { ReadPrefixLast };
    }
    let exact = match is_min && is_asc {
        true => EQ_RANGE | NULL_RANGE,
        false => EQ_RANGE,
    };
    match (range.flag & exact != 0, range.flag & near != 0, is_first) {
        (true, ..) => ReadKeyExact,
        (_, true, true) => ReadAfterKey,
        (_, true, false) => ReadBeforeKey,
        (_, false, true) => ReadKeyOrNext,
        (_, false, false) => ReadPrefixLastOrPrev,
    }
}

impl GroupIndexSkipScanIterator {
    pub fn new(scan: GroupIndexSkipScan) -> GroupIndexSkipScanIterator {
        GroupIndexSkipScanIterator {
            table: scan.table,
            seen_eof: false,
            seen_first_key: false,
            last_prefix: Vec::new(),
            group_prefix: Vec::new(),
            next_prefix_range: 0,
            prefix_range: None,
            infix_position: vec![0; scan.key_infix_ranges.len()],
            seen_all_infix_ranges: false,
            scan,
        }
    }

    fn reader<'a>(&self, cx: &'a mut EvalContext) -> Reader<'a> {
        Reader::new(cx, self.table, self.scan.index)
    }

    fn real_prefix_len(&self) -> usize {
        (self.scan.group_prefix_len + self.scan.key_infix_len) as usize
    }

    /// `next_prefix`: the first row of the next group that the conditions on its columns allow.
    fn next_prefix(&mut self, r: &mut Reader) -> HaResult<()> {
        let length = self.scan.group_prefix_len as usize;
        if !self.scan.prefix_ranges.is_empty() {
            self.get_next_prefix(r)?;
        } else if !self.seen_first_key {
            r.table.ha_index_first(r.thd)?;
        } else if self.scan.is_index_scan {
            // `index_next_different`
            while r.compare(&self.group_prefix[..length]).is_eq() {
                r.table.ha_index_next(r.thd)?;
            }
        } else {
            let map = make_prev_keypart_map(self.scan.group_key_parts);
            r.read(&self.group_prefix, map, RkeyFunction::ReadAfterKey)?;
        }
        self.seen_first_key = true;
        let prefix = r.saved_key(self.scan.group_prefix_len);
        self.group_prefix[..length].copy_from_slice(&prefix);
        Ok(())
    }

    /// `get_next_prefix`
    fn get_next_prefix(&mut self, r: &mut Reader) -> HaResult<()> {
        let length = self.scan.group_prefix_len as usize;
        let map = make_prev_keypart_map(self.scan.group_key_parts);
        loop {
            if let Some(at) = self.prefix_range {
                let range = &self.scan.prefix_ranges[at];
                r.table.set_end_range(None, false);
                r.read(&self.group_prefix, map, RkeyFunction::ReadAfterKey)?;
                let Some(end) = shortened(range.end_key(), length, map) else {
                    return Ok(());
                };
                let on_equal = match end.flag {
                    RkeyFunction::ReadBeforeKey => Ordering::Greater,
                    _ => Ordering::Less,
                };
                if r.compare(end.key).then(on_equal).is_lt() {
                    return Ok(());
                }
            }
            let Some(range) = self.scan.prefix_ranges.get(self.next_prefix_range) else {
                self.prefix_range = None;
                return Err(HaError::END_OF_FILE);
            };
            self.prefix_range = Some(self.next_prefix_range);
            self.next_prefix_range += 1;
            let start = shortened(range.first_key(), length, map);
            let end = shortened(range.end_key(), length, map);
            let read = r
                .table
                .ha_read_range_first(r.thd, start, end, range.flag & EQ_RANGE != 0, None);
            if range.flag & (UNIQUE_RANGE | EQ_RANGE) == UNIQUE_RANGE | EQ_RANGE {
                self.prefix_range = None;
            }
            if read != Err(HaError::END_OF_FILE) {
                return read;
            }
            self.prefix_range = None;
        }
    }

    /// `append_next_infix`: the next values of the columns between those of the group and that of MIN and MAX. `false`: there are no more.
    fn append_next_infix(&mut self) -> bool {
        if self.seen_all_infix_ranges {
            return false;
        }
        let mut at = self.scan.group_prefix_len as usize;
        for (ranges, &position) in self.scan.key_infix_ranges.iter().zip(&self.infix_position) {
            let value = &ranges[position].min_key;
            self.group_prefix[at..at + value.len()].copy_from_slice(value);
            at += value.len();
        }
        for (ranges, position) in self.scan.key_infix_ranges.iter().zip(&mut self.infix_position).rev() {
            *position += 1;
            if *position < ranges.len() {
                return true;
            }
            *position = 0;
        }
        self.seen_all_infix_ranges = true;
        true
    }

    fn min_max_part<'a>(&self, r: &'a Reader) -> &'a KeyPart {
        &r.key().key_part[self.scan.min_max_arg_part.expect("there is MIN or MAX")]
    }

    /// `next_min`, `next_max`: the row with the least or the greatest value of the group.
    fn next_min_max(&mut self, r: &mut Reader, is_min: bool) -> HaResult<()> {
        let is_asc = !self.min_max_part(r).is_reverse();
        if !self.scan.min_max_ranges.is_empty() {
            let saved = r.saved_key(self.scan.max_used_key_length);
            let found = match is_min {
                true => self.next_min_in_range(r, is_asc),
                false => self.next_max_in_range(r, is_asc),
            };
            if found.is_err() {
                r.restore_key(&saved);
            }
            return found;
        }
        let parts = self.scan.real_key_parts;
        // The row that `next_prefix` found has the first value already.
        let is_first = is_min == is_asc;
        if self.scan.key_infix_len > 0 || !is_first {
            let flag = match is_first {
                true => RkeyFunction::ReadKeyExact,
                false => RkeyFunction::ReadPrefixLast,
            };
            r.read(&self.group_prefix, make_prev_keypart_map(parts), flag)?;
        }
        if !is_min || !self.min_max_part(r).is_null_in(&r.table.record[0]) {
            return Ok(());
        }
        // The least value that is not NULL, if the group has one.
        let saved = r.saved_key(self.scan.max_used_key_length);
        let flag = match is_asc {
            true => RkeyFunction::ReadAfterKey,
            false => RkeyFunction::ReadBeforeKey,
        };
        match r.read(&saved, make_keypart_map(parts), flag) {
            Ok(()) => {
                if r.compare(&self.group_prefix[..self.real_prefix_len()]).is_ne() {
                    r.restore_key(&saved);
                }
                Ok(())
            }
            Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => Ok(()),
            error => error,
        }
    }

    /// Looks up the end of a range behind the prefix of the group.
    fn read_end(&mut self, r: &mut Reader, range: usize, is_asc: bool, is_min: bool) -> HaResult<()> {
        let range = &self.scan.min_max_ranges[range];
        let (end, no_end) = match is_min {
            true => (&range.min_key, NO_MIN_RANGE),
            false => (&range.max_key, NO_MAX_RANGE),
        };
        let at = (self.scan.group_prefix_len + self.scan.key_infix_len) as usize;
        let parts = self.scan.real_key_parts;
        let map = match range.flag & no_end != 0 {
            true => make_prev_keypart_map(parts),
            false => {
                self.group_prefix[at..at + end.len()].copy_from_slice(end);
                make_keypart_map(parts)
            }
        };
        r.read(&self.group_prefix, map, get_search_mode(range, is_asc, is_min))
    }

    /// The row with the other end of the range, as the values are ordered and not the key.
    fn compare_other_end(&self, r: &Reader, end: &[u8], is_asc: bool) -> Ordering {
        let key = [&self.group_prefix[..self.real_prefix_len()], end].concat();
        let order = r.compare(&key);
        if is_asc { order } else { order.reverse() }
    }

    /// `next_min_in_range`: of the ranges for the argument, from the first on, the least value.
    fn next_min_in_range(&mut self, r: &mut Reader, is_asc: bool) -> HaResult<()> {
        let mut result = Err(HaError::KEY_NOT_FOUND);
        let mut found_null = false;
        for at in 0..self.scan.min_max_ranges.len() {
            let range = &self.scan.min_max_ranges[at];
            let flag = range.flag;
            if at > 0 && flag & NO_MAX_RANGE == 0 && result.is_ok() {
                let part = std::slice::from_ref(self.min_max_part(r));
                let order = r.compare_parts(part, &range.max_key);
                if order == if is_asc { Ordering::Greater } else { Ordering::Less } {
                    continue;
                }
            }
            result = self.read_end(r, at, is_asc, true);
            match result {
                Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) if flag & (EQ_RANGE | NULL_RANGE) != 0 => continue,
                Err(_) => break,
                Ok(()) => {}
            }
            if flag & EQ_RANGE != 0 {
                break;
            }
            if is_asc && flag & NULL_RANGE != 0 {
                // It is the value if no other condition has one that is not NULL.
                let [row, kept] = &mut r.table.record;
                kept.copy_from(row);
                found_null = true;
                continue;
            }
            if r.compare(&self.group_prefix[..self.real_prefix_len()]).is_ne() {
                result = Err(HaError::KEY_NOT_FOUND);
                continue;
            }
            if flag & NO_MAX_RANGE == 0 {
                let order = self.compare_other_end(r, &self.scan.min_max_ranges[at].max_key, is_asc);
                if order.is_gt() || order.is_eq() && flag & NEAR_MAX != 0 {
                    result = Err(HaError::KEY_NOT_FOUND);
                    continue;
                }
            }
            break;
        }
        if found_null && result.is_err() {
            let [row, kept] = &mut r.table.record;
            row.copy_from(kept);
            result = Ok(());
        }
        result
    }

    /// `next_max_in_range`: from the last range back, the greatest value.
    fn next_max_in_range(&mut self, r: &mut Reader, is_asc: bool) -> HaResult<()> {
        let count = self.scan.min_max_ranges.len();
        for at in (0..count).rev() {
            let flag = self.scan.min_max_ranges[at].flag;
            match self.read_end(r, at, is_asc, false) {
                Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) if flag & EQ_RANGE != 0 => continue,
                Err(error) => return Err(error),
                Ok(()) if flag & EQ_RANGE != 0 => return Ok(()),
                Ok(()) => {}
            }
            if r.compare(&self.group_prefix[..self.real_prefix_len()]).is_ne() {
                continue;
            }
            if flag & NO_MIN_RANGE == 0 {
                let order = self.compare_other_end(r, &self.scan.min_max_ranges[at].min_key, is_asc);
                if order.is_lt() || order.is_eq() && flag & NEAR_MIN != 0 {
                    continue;
                }
            }
            return Ok(());
        }
        Err(HaError::KEY_NOT_FOUND)
    }

    /// The values that the infixes of this group give. `Ok(None)`: there was nothing to look for.
    fn read_group(&mut self, cx: &mut EvalContext) -> Result<Option<HaResult<()>>, Reported> {
        let is_asc = self
            .scan
            .min_max_arg_part
            .is_some_and(|_| !self.min_max_part(&self.reader(cx)).is_reverse());
        // The end at which the group begins comes first: without it the other one need not be looked for.
        let mut ends = [
            (true, self.scan.min_functions.clone()),
            (false, self.scan.max_functions.clone()),
        ];
        if !is_asc {
            ends.reverse();
        }
        let ends: Vec<_> = ends.into_iter().filter(|(_, sums)| !sums.is_empty()).collect();
        let clear = |cx: &EvalContext, sums: &[ItemId]| {
            for &sum in sums {
                if let ItemKind::Sum(sum) = &cx.items[sum].kind {
                    sum.imp.clear();
                }
            }
        };
        ends.iter().for_each(|(_, sums)| clear(cx, sums));
        let (mut found, mut result) = (false, None);
        while self.append_next_infix() {
            cx.thd.check_killed()?;
            if ends.is_empty() {
                if self.scan.key_infix_len == 0 {
                    continue;
                }
                let map = make_prev_keypart_map(self.scan.real_key_parts);
                let read = self
                    .reader(cx)
                    .read(&self.group_prefix, map, RkeyFunction::ReadKeyExact);
                match read {
                    Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => result = Some(read),
                    read => return Ok(Some(read)),
                }
                continue;
            }
            let mut last = Ok(());
            for (is_min, sums) in &ends {
                last = self.next_min_max(&mut self.reader(cx), *is_min);
                match last {
                    Ok(()) => sums.iter().try_for_each(|&sum| cx.add_row(sum))?,
                    Err(error) if is_index_access_error(error) => return Ok(Some(last)),
                    Err(_) => break,
                }
            }
            found |= last.is_ok();
            result = Some(last);
        }
        Ok(if found { Some(Ok(())) } else { result })
    }
}

impl RowIterator for GroupIndexSkipScanIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        // `empty_record`
        table.restore_default_values();
        table.set_keyread(true);
        let _ = table.ha_index_or_rnd_end();
        let begun = table.ha_index_init(cx.thd, self.scan.index, true);
        check(cx, self.table, begun)?;
        (self.seen_eof, self.seen_first_key) = (false, false);
        (self.next_prefix_range, self.prefix_range) = (0, None);
        let part = self.scan.min_max_arg_part;
        let min_max = part.map_or(0, |_| self.min_max_part(&self.reader(cx)).store_length as usize);
        self.group_prefix = vec![0; self.real_prefix_len() + min_max];
        let r = self.reader(cx);
        match r.table.ha_index_last(r.thd) {
            Err(HaError::END_OF_FILE) => self.seen_eof = true,
            read => {
                check(cx, self.table, read)?;
                self.last_prefix = self.reader(cx).saved_key(self.scan.group_prefix_len);
            }
        }
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if self.seen_eof {
            return Ok(false);
        }
        let mut is_last = true;
        let result = loop {
            cx.thd.check_killed()?;
            let mut r = self.reader(cx);
            match self.next_prefix(&mut r) {
                Ok(()) => is_last = r.compare(&self.last_prefix).is_eq(),
                Err(HaError::KEY_NOT_FOUND) if !is_last => continue,
                error => break error,
            }
            self.infix_position.fill(0);
            self.seen_all_infix_ranges = false;
            match self.read_group(cx)? {
                None => break Ok(()),
                Some(Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE)) if !is_last => {}
                Some(result) => break result,
            }
        };
        let has_row = handle_error(cx, self.table, result)?;
        self.seen_eof = !has_row;
        Ok(has_row)
    }
    table_row_iterator!();
}
