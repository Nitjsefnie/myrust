// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/composite_iterators.cc (MaterializeIterator, StreamingIterator, TemptableAggregateIterator,
// AppendIterator), sql/iterators/basic_row_iterators.cc (FollowTailIterator).

//! Iterators that put rows into a temporary table, and those around them.

use super::{RowIterator, check};
use crate::pack_rows::TableCollection;
use crate::sql_select::RefSlices;
use crate::sql_tmp_table::{TempTableParam, copy_funcs};
use errors::{ER_CTE_MAX_RECURSION_DEPTH, ER_INTERSECT_ALL_MAX_DUPLICATES_EXCEEDED, ER_SUBQUERY_NO_1_ROW, HaError};
use handler::{Key, RkeyFunction, calc_row_hash, check_unique_fields, table_rec_cmp};
use item::{EvalContext, ItemId, ItemKind, Place, TableId};
use session::Reported;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// `CacheInvalidatorIterator::generation`: counts the rows that something was made for that depends on them.
pub type Generation = Arc<AtomicU64>;

/// Works on a table while other parts of the context are needed.
fn with_table<R>(
    cx: &mut EvalContext,
    table: TableId,
    f: impl FnOnce(&mut session::Thd, &mut handler::Table) -> R,
) -> R {
    f(cx.thd, &mut cx.tables[table])
}

/// `create_ondisk_from_heap` for a table and all others that read the same. `true`: the last row was a duplicate.
pub(crate) fn move_to_disk(
    cx: &mut EvalContext,
    table: TableId,
    clones: &[TableId],
    error: HaError,
    insert_last_record: bool,
    ignore_last_dup: bool,
) -> Result<bool, Reported> {
    let ids: Vec<_> = [table].iter().chain(clones).copied().collect();
    let place = |id: &TableId| id.0 as usize;
    let mut boxes: Vec<_> = ids.iter().map(|id| cx.tables.tables[place(id)].take()).collect();
    let mut open: Vec<_> = boxes.iter_mut().flatten().map(|b| &mut **b).collect();
    let result = handler::create_ondisk_from_heap(cx.thd, &mut open, error, insert_last_record, ignore_last_dup);
    for (id, table) in ids.iter().zip(boxes) {
        cx.tables.tables[place(id)] = table;
    }
    result
}

/// A query whose rows go into the table: `MaterializePathParameters::Operand`.
pub struct Operand {
    pub source: Box<dyn RowIterator>,
    /// `copy_items`; `None`: what is below has filled the record already.
    pub items_to_copy: Option<Vec<(ItemId, u16)>>,
    pub disable_deduplication_by_hash_field: bool,
    pub is_recursive_reference: bool,
    pub first_distinct: usize,
    pub operand_idx: usize,
    pub total_operands: usize,
}

/// The rows of INTERSECT and EXCEPT while they fit into `set_operations_buffer_size`: each with its counter, found by their hash number.
struct RowsByHash {
    collection: TableCollection,
    rows: Vec<Vec<u8>>,
    places: HashMap<u64, Vec<usize>>,
    bytes: u64,
}

/// `MaterializeIterator`
pub struct MaterializeIterator {
    pub table: TableId,
    pub operands: Vec<Operand>,
    pub table_iterator: Box<dyn RowIterator>,
    /// The other references to the same common table expression.
    pub clones: Vec<TableId>,
    /// How many rows there are, for the recursive references: `Some` for a recursive query.
    pub recursive_rows: Option<Generation>,
    pub ref_slice: Option<(Arc<RefSlices>, usize)>,
    pub rematerialize: bool,
    pub limit_rows: u64,
    pub reject_multiple_rows: bool,
    pub invalidators: Vec<(Generation, u64)>,
    /// `clear_correlated_query_blocks`: tables whose rows depend on the row around the query.
    pub correlated_tables: Vec<TableId>,
    /// The key of the table, which one that is found by a hash table does not have.
    keys: Vec<Key>,
    hash_map: Option<RowsByHash>,
}

/// `HalfCounter`: rows of the left side in the lower half, matched ones in the upper.
fn halves(counter: u64) -> (u64, u64) {
    (counter & u64::from(u32::MAX), counter >> 32)
}

impl MaterializeIterator {
    pub fn new(table: TableId, operands: Vec<Operand>, table_iterator: Box<dyn RowIterator>) -> MaterializeIterator {
        MaterializeIterator {
            table,
            operands,
            table_iterator,
            clones: Vec::new(),
            recursive_rows: None,
            ref_slice: None,
            rematerialize: false,
            limit_rows: handler::HA_POS_ERROR,
            reject_multiple_rows: false,
            invalidators: Vec::new(),
            correlated_tables: Vec::new(),
            keys: Vec::new(),
            hash_map: None,
        }
    }

    fn is_out_of_date(&self) -> bool {
        self.rematerialize || self.invalidators.iter().any(|(g, seen)| g.load(Relaxed) != *seen)
    }

    /// Makes the table empty, or makes it at all.
    fn start(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let uses_map = |t: &handler::Table| t.set_op.is_some_and(|op| op.use_hash_map);
        let id = self.table;
        for &t in &self.correlated_tables {
            if let Some(table) = cx.tables.tables[t.0 as usize].as_mut() {
                let _ = table.empty_result_table(cx.thd);
            }
        }
        if !cx.tables[id].created {
            if self.keys.is_empty() {
                self.keys.clone_from(&cx.tables[id].share.keys);
            }
            with_table(cx, id, handler::instantiate_tmp_table)?;
            cx.tables[id].restore_default_values();
        } else {
            let _ = cx.tables[id].ha_index_or_rnd_end();
            let result = cx.tables[id].ha_delete_all_rows(cx.thd);
            check(cx, id, result)?;
        }
        cx.tables[id].set_not_started();
        self.hash_map = None;
        if uses_map(&cx.tables[id]) {
            let map = handler::HA_POS_ERROR;
            let collection = TableCollection::new(cx.tables, &[(id, map, false)], false, 0);
            self.hash_map = Some(RowsByHash {
                collection,
                rows: Vec::new(),
                places: HashMap::new(),
                bytes: 0,
            });
        } else if cx.tables[id].hash_field.is_some() {
            let result = cx.tables[id].ha_index_init(cx.thd, 0, false);
            check(cx, id, result)?;
        }
        Ok(())
    }

    fn fill(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.start(cx)?;
        let mut stored_rows = 0;
        let is_plain = cx.tables[self.table].set_op.is_none();
        if self.recursive_rows.is_some() {
            self.materialize_recursive(cx)?;
        } else {
            for i in 0..self.operands.len() {
                self.materialize_operand(cx, i, &mut stored_rows)?;
                if is_plain {
                    if self.reject_multiple_rows && stored_rows > 1 {
                        return Err(cx.thd.my_error(ER_SUBQUERY_NO_1_ROW, &[]));
                    }
                    if stored_rows >= self.limit_rows {
                        break;
                    }
                } else {
                    let is_empty = self.hash_map.as_ref().map_or(stored_rows == 0, |m| m.rows.is_empty());
                    if is_empty {
                        break;
                    }
                }
            }
        }
        self.hash_map = None;
        let table = &mut cx.tables[self.table];
        let _ = table.ha_index_or_rnd_end();
        table.materialized = true;
        for (generation, seen) in &mut self.invalidators {
            *seen = generation.load(Relaxed);
        }
        Ok(())
    }

    /// `MaterializeRecursive`
    fn materialize_recursive(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let saved = (cx.thd.strict_error_handler, cx.thd.check_for_truncated_fields);
        if cx.thd.is_strict_mode() {
            cx.thd.strict_error_handler = true;
            cx.thd.check_for_truncated_fields = session::CheckFields::Warn;
        }
        let result = self.recursion(cx);
        (cx.thd.strict_error_handler, cx.thd.check_for_truncated_fields) = saved;
        result
    }

    fn recursion(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let mut stored_rows = 0;
        let is_recursive: Vec<bool> = self.operands.iter().map(|o| o.is_recursive_reference).collect();
        self.recursive_rows
            .as_ref()
            .expect("the caller looked")
            .store(0, Relaxed);
        for (i, _) in is_recursive.iter().enumerate().filter(|(_, r)| !**r) {
            self.materialize_operand(cx, i, &mut stored_rows)?;
        }
        loop {
            let last_stored_rows = stored_rows;
            for (i, _) in is_recursive.iter().enumerate().filter(|(_, r)| **r) {
                self.materialize_operand(cx, i, &mut stored_rows)?;
            }
            if stored_rows <= last_stored_rows {
                return Ok(());
            }
        }
    }

    /// `MaterializeOperand`
    fn materialize_operand(&mut self, cx: &mut EvalContext, i: usize, stored_rows: &mut u64) -> Result<(), Reported> {
        let id = self.table;
        let is_plain = cx.tables[id].set_op.is_none();
        self.operands[i].source.init(cx)?;
        while *stored_rows < self.limit_rows {
            let operand = &mut self.operands[i];
            if !operand.source.read(cx)? {
                cx.thd.check_error()?;
                if self.hash_map.is_some() && operand.operand_idx + 1 == operand.total_operands {
                    self.write_hash_map(cx, stored_rows)?;
                }
                break;
            }
            cx.thd.check_error()?;
            cx.thd.check_killed()?;
            if let Some(copy) = &operand.items_to_copy {
                copy_funcs(cx, id, copy)?;
            }
            if is_plain {
                if !operand.disable_deduplication_by_hash_field && !with_table(cx, id, check_unique_fields) {
                    continue;
                }
            } else if self.hash_map.is_some() {
                if self.process_row_hash(cx, i)? {
                    self.leave_hash_map(cx, stored_rows)?;
                }
                continue;
            } else if self.process_row(cx, i)? {
                continue;
            }
            self.write_row(cx, i, is_plain, stored_rows)?;
        }
        Ok(())
    }

    fn write_row(
        &mut self,
        cx: &mut EvalContext,
        i: usize,
        is_plain: bool,
        stored_rows: &mut u64,
    ) -> Result<(), Reported> {
        let id = self.table;
        match cx.tables[id].ha_write_row(cx.thd) {
            Ok(()) => *stored_rows += 1,
            Err(error) if handler::is_ignorable_error(error) => {}
            Err(error) => {
                let is_duplicate = move_to_disk(cx, id, &self.clones, error, true, true)?;
                self.index_again(cx)?;
                if !is_duplicate && (is_plain || self.operands[i].operand_idx == 0) {
                    *stored_rows += 1;
                }
            }
        }
        if let Some(rows) = &self.recursive_rows {
            rows.store(*stored_rows, Relaxed);
        }
        Ok(())
    }

    fn index_again(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        if cx.tables[self.table].hash_field.is_some() {
            let result = cx.tables[self.table].ha_index_init(cx.thd, 0, false);
            check(cx, self.table, result)?;
        }
        Ok(())
    }

    fn counter(&self, cx: &mut EvalContext, record: usize) -> Result<u64, Reported> {
        let table = &cx.tables[self.table];
        let op = table.set_op.expect("a set operation has a counter");
        let field = &table.share.fields[op.set_counter as usize];
        Ok(field.val_int(cx.thd, &table.record[record])? as u64)
    }

    fn store_counter(&self, cx: &mut EvalContext, value: u64) {
        let table = &mut cx.tables[self.table];
        let op = table.set_op.expect("a set operation has a counter");
        let field = &table.share.fields[op.set_counter as usize];
        let _ = field.store_int(cx.thd, &mut table.record[0], value as i64, true);
    }

    /// The counter that a row has after it came from this operand once more. `known`: the one it has; `None`: it is new. The answer is `None`
    /// where nothing changes.
    fn next_counter(&self, cx: &mut EvalContext, i: usize, known: Option<u64>) -> Result<Option<u64>, Reported> {
        let operand = &self.operands[i];
        let op = cx.tables[self.table].set_op.expect("a set operation has a counter");
        let is_left = operand.operand_idx == 0;
        Ok(match (op.is_except, op.last_operation_is_distinct, is_left, known) {
            (true, _, true, known) => Some(known.unwrap_or(0) + 1),
            (true, _, false, Some(count)) if count > 0 => Some(if operand.operand_idx < operand.first_distinct {
                count - 1
            } else {
                0
            }),
            (false, false, true, None) => Some(1),
            (false, false, true, Some(count)) => {
                if halves(count).0 + 1 > u64::from(u32::MAX) {
                    return Err(cx.thd.my_error(ER_INTERSECT_ALL_MAX_DUPLICATES_EXCEEDED, &[]));
                }
                Some(count + 1)
            }
            (false, false, false, Some(count)) => {
                let (left, matched) = halves(count);
                (matched < left).then_some(count + (1 << 32))
            }
            (false, true, true, None) => Some(operand.total_operands as u64 - 1),
            (false, true, false, Some(count)) if count == (operand.total_operands - operand.operand_idx) as u64 => {
                Some(count - 1)
            }
            _ => None,
        })
    }

    /// `process_row`: `true` if the row is done with, `false` if it is to be written.
    fn process_row(&mut self, cx: &mut EvalContext, i: usize) -> Result<bool, Reported> {
        let id = self.table;
        let is_new = with_table(cx, id, check_unique_fields);
        let known = if is_new { None } else { Some(self.counter(cx, 1)?) };
        if is_new && self.operands[i].operand_idx > 0 {
            return Ok(true);
        }
        let Some(counter) = self.next_counter(cx, i, known)? else {
            return Ok(true);
        };
        self.store_counter(cx, counter);
        if is_new {
            return Ok(false);
        }
        match cx.tables[id].ha_update_row(cx.thd) {
            Ok(()) | Err(HaError::RECORD_IS_THE_SAME) => {}
            Err(error) if handler::is_ignorable_error(error) => {}
            Err(error) => {
                move_to_disk(cx, id, &self.clones, error, false, true)?;
                self.index_again(cx)?;
                let _ = with_table(cx, id, check_unique_fields);
                let result = cx.tables[id].ha_update_row(cx.thd);
                check(cx, id, result)?;
            }
        }
        Ok(true)
    }

    /// `process_row_hash`: `true` if the rows no longer fit into memory.
    fn process_row_hash(&mut self, cx: &mut EvalContext, i: usize) -> Result<bool, Reported> {
        let id = self.table;
        let hash = calc_row_hash(&cx.tables[id]);
        let table = &mut cx.tables[id];
        let hash_field = table.hash_field.expect("a set operation has one") as usize;
        let field = &table.share.fields[hash_field];
        let _ = field.store_int(cx.thd, &mut table.record[0], hash as i64, true);
        let map = self.hash_map.as_ref().expect("the caller looked");
        let mut found = None;
        // The row stays in record[1] while others are looked at.
        table.record.swap(0, 1);
        for &place in map.places.get(&hash).into_iter().flatten() {
            map.collection.load(cx.thd, cx.tables, &map.rows[place]);
            if !table_rec_cmp(&cx.tables[id]) {
                found = Some(place);
                break;
            }
        }
        let known = match found {
            Some(_) => Some(self.counter(cx, 0)?),
            None => None,
        };
        cx.tables[id].record.swap(0, 1);
        if known.is_none() && self.operands[i].operand_idx > 0 {
            return Ok(false);
        }
        let Some(counter) = self.next_counter(cx, i, known)? else {
            return Ok(false);
        };
        self.store_counter(cx, counter);
        let map = self.hash_map.as_mut().expect("the caller looked");
        let mut row = Vec::new();
        map.collection.store(cx.tables, &mut row);
        match found {
            Some(place) => map.rows[place] = row,
            None => {
                map.bytes += row.len() as u64 + 48;
                map.places.entry(hash).or_default().push(map.rows.len());
                map.rows.push(row);
            }
        }
        Ok(map.bytes >= cx.thd.variables.set_operations_buffer_size)
    }

    /// `materialize_hash_map`
    fn write_hash_map(&mut self, cx: &mut EvalContext, stored_rows: &mut u64) -> Result<(), Reported> {
        let map = self.hash_map.take().expect("the caller looked");
        for row in &map.rows {
            map.collection.load(cx.thd, cx.tables, row);
            self.write_row(cx, 0, false, stored_rows)?;
        }
        Ok(())
    }

    /// `handle_hash_map_full`. shortcut: MySQL goes on with chunk files (`SpillState`); here the table gets its key and takes all rows, so that only
    /// the order of the rows is another one.
    fn leave_hash_map(&mut self, cx: &mut EvalContext, stored_rows: &mut u64) -> Result<(), Reported> {
        let id = self.table;
        let row = cx.tables[id].record[0].clone();
        with_table(cx, id, handler::close_tmp_table);
        let table = &mut cx.tables[id];
        let share = Arc::make_mut(&mut table.share);
        share.keys.clone_from(&self.keys);
        share.tmp_open_count = Arc::default();
        table.file = share.db_type.create_handler(false);
        table.set_op.as_mut().expect("a set operation").use_hash_map = false;
        with_table(cx, id, handler::instantiate_tmp_table)?;
        self.index_again(cx)?;
        self.write_hash_map(cx, stored_rows)?;
        cx.tables[id].record[0] = row;
        Ok(())
    }
}

impl RowIterator for MaterializeIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let id = self.table;
        if !cx.tables[id].materialized && !self.rematerialize {
            // Another reference has filled the table.
            let is_filled = |&&t: &&TableId| cx.tables.tables[t.0 as usize].as_ref().is_some_and(|t| t.materialized);
            if self.clones.iter().any(|t| is_filled(&t)) {
                if !cx.tables[id].created {
                    with_table(cx, id, handler::open_tmp_table)?;
                }
                cx.tables[id].materialized = true;
                for (generation, seen) in &mut self.invalidators {
                    *seen = generation.load(Relaxed);
                }
            }
        }
        if !cx.tables[id].materialized || self.is_out_of_date() {
            self.fill(cx)?;
        }
        self.table_iterator.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        // For the items that are read from the table now.
        if let Some((slices, slice)) = &self.ref_slice {
            slices.set(cx.items, *slice);
        }
        self.table_iterator.read(cx)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.table_iterator.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `StreamingIterator`: puts each row into the record of a table without writing it.
pub struct StreamingIterator {
    pub source: Box<dyn RowIterator>,
    pub table: TableId,
    pub items_to_copy: Vec<(ItemId, u16)>,
    pub slices: Arc<RefSlices>,
    pub output_slice: Option<usize>,
    pub input_slice: usize,
    pub correlated_tables: Vec<TableId>,
}

impl RowIterator for StreamingIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        for &t in &self.correlated_tables {
            if let Some(table) = cx.tables.tables[t.0 as usize].as_mut() {
                let _ = table.empty_result_table(cx.thd);
            }
        }
        cx.tables[self.table].reset_null_row();
        self.source.init(cx)?;
        self.input_slice = self.slices.current();
        Ok(())
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.slices.set(cx.items, self.input_slice);
        let found = self.source.read(cx).and_then(|found| {
            if found {
                copy_funcs(cx, self.table, &self.items_to_copy)?;
                cx.tables[self.table].set_found_row();
            }
            Ok(found)
        });
        if let Some(slice) = self.output_slice {
            self.slices.set(cx.items, slice);
        }
        found
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        super::basic_row_iterators::set_null_row(cx, self.table, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `TemptableAggregateIterator`: the groups are rows of a table, found by a key.
pub struct TemptableAggregateIterator {
    pub source: Box<dyn RowIterator>,
    pub table: TableId,
    pub table_iterator: Box<dyn RowIterator>,
    pub param: TempTableParam,
    /// How many of `items_to_copy` are columns (`CFT_FIELDS`); they stand in front.
    pub columns_to_copy: usize,
    /// The aggregates, each with an item that reads its column.
    pub sums: Vec<(ItemId, ItemId)>,
    pub slices: Arc<RefSlices>,
    pub ref_slice: usize,
}

impl TemptableAggregateIterator {
    fn update_sums(&self, cx: &mut EvalContext, first: bool) -> Result<(), Reported> {
        for &(sum, column) in &self.sums {
            cx.sum_in_field(sum, column, first)?;
            cx.thd.check_error()?;
        }
        Ok(())
    }

    /// Finds the group of the row in the record; the group is in `record[1]` then.
    fn find_group(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let id = self.table;
        if cx.tables[id].hash_field.is_some() {
            return Ok(!with_table(cx, id, check_unique_fields));
        }
        let key = &mut self.param.group_key;
        for (&item, part) in self.param.group_items.iter().zip(&key.parts) {
            let _ = cx.save_in_field_no_warnings(item, &part.field, Place::Row(&mut key.buffer), true);
            cx.thd.check_error()?;
            if let Some(null_byte) = part.null_byte {
                key.buffer.buf[null_byte] = cx.is_null(item)?.into();
            }
        }
        Ok(self.read_group(cx))
    }

    fn read_group(&self, cx: &mut EvalContext) -> bool {
        let table = &mut cx.tables[self.table];
        let bytes = match table.hash_field {
            Some(field) => {
                let offset = table.share.fields[field as usize].offset as usize;
                table.record[0].buf[offset..offset + 8].to_vec()
            }
            None => self.param.group_key.buffer.buf.to_vec(),
        };
        let share = table.share.clone();
        let parts = share.keys[0].user_defined_key_parts;
        let range = share.keys[0].range(&bytes, (1 << parts) - 1, RkeyFunction::ReadKeyExact);
        table.record.swap(0, 1);
        let found = table.ha_index_read(cx.thd, range).is_ok();
        table.record.swap(0, 1);
        found
    }

    fn to_disk(&self, cx: &mut EvalContext, error: HaError, was_insert: bool) -> Result<(), Reported> {
        move_to_disk(cx, self.table, &[], error, was_insert, false)?;
        let result = cx.tables[self.table].ha_index_init(cx.thd, 0, false);
        check(cx, self.table, result)
    }

    fn update_group(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        let id = self.table;
        let [row, group] = &mut cx.tables[id].record;
        row.copy_from(group);
        self.update_sums(cx, false)?;
        match cx.tables[id].ha_update_row(cx.thd) {
            Ok(()) | Err(HaError::RECORD_IS_THE_SAME) => Ok(()),
            Err(error) => {
                self.to_disk(cx, error, false)?;
                if !self.read_group(cx) {
                    return Err(cx.tables[id].print_error(cx.thd, HaError::KEY_NOT_FOUND));
                }
                let [row, group] = &mut cx.tables[id].record;
                row.copy_from(group);
                self.update_sums(cx, false)?;
                match cx.tables[id].ha_update_row(cx.thd) {
                    Ok(()) | Err(HaError::RECORD_IS_THE_SAME) => Ok(()),
                    Err(error) => Err(cx.tables[id].print_error(cx.thd, error)),
                }
            }
        }
    }

    fn write_group(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let id = self.table;
        if cx.tables[id].hash_field.is_none() {
            // The NULL byte in front of each column of the group.
            let table = &mut cx.tables[id];
            let share = table.share.clone();
            for (part, of_key) in share.keys[0].key_part.iter().zip(&self.param.group_key.parts) {
                if let Some(null_byte) = of_key.null_byte.filter(|_| part.null_bit != 0) {
                    let at = part.field(&share.fields).offset as usize - 1;
                    table.record[0].buf[at] = self.param.group_key.buffer.buf[null_byte];
                }
            }
            copy_funcs(cx, id, &self.param.items_to_copy[self.columns_to_copy..])?;
        }
        self.update_sums(cx, true)?;
        match cx.tables[id].ha_write_row(cx.thd) {
            Ok(()) => Ok(()),
            Err(error) => self.to_disk(cx, error, true),
        }
    }
}

impl RowIterator for TemptableAggregateIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let id = self.table;
        self.slices.set(cx.items, crate::sql_select::REF_SLICE_SAVED_BASE);
        let items = cx.items;
        let is_column = |item: ItemId| matches!(items[items.real_item(item)].kind, ItemKind::Field(_));
        let copies = &mut self.param.items_to_copy;
        copies.sort_by_key(|&(item, _)| !is_column(item));
        self.columns_to_copy = copies.partition_point(|&(item, _)| is_column(item));
        self.source.init(cx)?;
        if !cx.tables[id].created {
            with_table(cx, id, handler::instantiate_tmp_table)?;
            cx.tables[id].restore_default_values();
        } else {
            let _ = cx.tables[id].ha_index_or_rnd_end();
            let result = cx.tables[id].ha_delete_all_rows(cx.thd);
            check(cx, id, result)?;
        }
        let result = cx.tables[id].ha_index_init(cx.thd, 0, false);
        check(cx, id, result)?;
        while self.source.read(cx)? {
            cx.thd.check_error()?;
            cx.thd.check_killed()?;
            if cx.tables[id].hash_field.is_some() {
                copy_funcs(cx, id, &self.param.items_to_copy)?;
            }
            if self.find_group(cx)? {
                self.update_group(cx)?;
            } else {
                // A column is read from its own table: one that is a reference would read the row that is made.
                if cx.tables[id].hash_field.is_none() {
                    copy_funcs(cx, id, &self.param.items_to_copy[..self.columns_to_copy])?;
                }
                // Items refer to columns of the new group while its row is made.
                let before = self.slices.current();
                self.slices.set(cx.items, self.ref_slice);
                let written = self.write_group(cx);
                self.slices.set(cx.items, before);
                written?;
            }
        }
        cx.thd.check_error()?;
        let table = &mut cx.tables[id];
        let _ = table.ha_index_end();
        table.materialized = true;
        self.table_iterator.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.slices.set(cx.items, self.ref_slice);
        self.table_iterator.read(cx)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.table_iterator.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `AppendIterator`: the rows of several queries, one after the other.
pub struct AppendIterator {
    pub children: Vec<Box<dyn RowIterator>>,
    pub current: usize,
}

impl RowIterator for AppendIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.current = 0;
        self.children[0].init(cx)
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        while self.current < self.children.len() {
            if self.children[self.current].read(cx)? {
                return Ok(true);
            }
            self.current += 1;
            if let Some(next) = self.children.get_mut(self.current) {
                next.init(cx)?;
            }
        }
        Ok(false)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.children[self.current].set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.children[self.current].unlock_row(cx);
    }
}

/// `CacheInvalidatorIterator`: a row of the outer tables is another one, so what was made for the last must be made again.
pub struct CacheInvalidatorIterator {
    pub source: Box<dyn RowIterator>,
    pub generation: Generation,
}

impl RowIterator for CacheInvalidatorIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.generation.fetch_add(1, Relaxed);
        self.source.init(cx)
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.generation.fetch_add(1, Relaxed);
        self.source.read(cx)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.generation.fetch_add(1, Relaxed);
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.source.unlock_row(cx);
    }
}

/// `FollowTailIterator`: reads the table of a recursive common table expression while it grows.
pub struct FollowTailIterator {
    pub table: TableId,
    pub stored_rows: Generation,
    pub read_rows: u64,
    pub end_of_current_iteration: u64,
    pub recursive_iteration_count: u64,
    /// The scan goes on where it was: it is begun once for each filling of the table, on this definition of it.
    pub scanned: Option<Arc<handler::TableShare>>,
}

impl FollowTailIterator {
    /// Begins the scan; again if the table went to disk meanwhile (`RepositionCursorAfterSpillToDisk`).
    fn scan(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let id = self.table;
        let is_same = self
            .scanned
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &cx.tables[id].share));
        if is_same {
            return Ok(());
        }
        if !cx.tables[id].created {
            with_table(cx, id, handler::open_tmp_table)?;
        }
        let _ = cx.tables[id].ha_index_or_rnd_end();
        let result = cx.tables[id].ha_rnd_init(cx.thd, true);
        check(cx, id, result)?;
        for _ in 0..self.read_rows {
            let result = cx.tables[id].ha_rnd_next(cx.thd);
            check(cx, id, result)?;
        }
        self.scanned = Some(cx.tables[id].share.clone());
        Ok(())
    }
}

impl RowIterator for FollowTailIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        if self.stored_rows.load(Relaxed) < self.read_rows || self.scanned.is_none() {
            self.scanned = None;
            (
                self.read_rows,
                self.end_of_current_iteration,
                self.recursive_iteration_count,
            ) = (0, 0, 0);
        }
        self.scan(cx)
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let stored = self.stored_rows.load(Relaxed);
        if self.read_rows == stored {
            // More rows may come later: the scan must not see its end.
            return Ok(false);
        }
        if self.read_rows == self.end_of_current_iteration {
            self.recursive_iteration_count += 1;
            if self.recursive_iteration_count > cx.thd.variables.cte_max_recursion_depth.into() {
                let count = self.recursive_iteration_count;
                return Err(cx.thd.my_error(ER_CTE_MAX_RECURSION_DEPTH, &[count.into()]));
            }
            self.end_of_current_iteration = stored;
        }
        self.scan(cx)?;
        let id = self.table;
        let result = cx.tables[id].ha_rnd_next(cx.thd);
        check(cx, id, result)?;
        self.read_rows += 1;
        Ok(true)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        super::basic_row_iterators::set_null_row(cx, self.table, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}
