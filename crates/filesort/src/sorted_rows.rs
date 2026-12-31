// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/sorting_iterator.cc (the iterators over what a sort has left).

use crate::filesort::{Filesort, SortResult, SortedResult};
use crate::sort_param::{AddonFields, SIZE_OF_LENGTH_FIELD, SortTables, length_at};
use errors::HaError;
use session::{Reported, Thd};

/// Reads the rows of a sort in their order into the records of the tables: `SortBufferIterator`, `SortBufferIndirectIterator`, `SortFileIterator`,
/// `SortFileIndirectIterator`.
#[derive(Debug, Default)]
pub struct SortedRows {
    result: SortResult,
    /// How many rows, or bytes of positions, have been read.
    at: usize,
    /// A row, or its positions, from the file.
    row: Vec<u8>,
    sum_ref_length: usize,
    /// In front of the position is a byte for a table that may have no row.
    has_null_flags: bool,
    /// A row that is gone is passed over.
    ignore_not_found_rows: bool,
}

impl SortedRows {
    pub fn new(result: SortResult) -> SortedRows {
        SortedRows {
            result,
            has_null_flags: true,
            ..SortedRows::default()
        }
    }

    /// The rows that `Unique` has collected.
    pub fn of_unique(result: SortResult, ignore_not_found_rows: bool) -> SortedRows {
        SortedRows {
            result,
            ignore_not_found_rows,
            ..SortedRows::default()
        }
    }

    pub fn found_records(&self) -> u64 {
        self.result.found_records
    }

    /// `Init`: to the first row, also again. `sort` is what the rows were sorted with, `None` for those of `Unique`.
    pub fn init(
        &mut self,
        thd: &mut Thd,
        tables: &mut impl SortTables,
        sort: Option<&Filesort>,
    ) -> Result<(), Reported> {
        self.at = 0;
        if let SortedResult::File(file) = &mut self.result.rows {
            file.read_from(thd, 0)?;
        }
        if self.result.found_records == 0 || sort.is_some_and(|s| s.param.using_addon_fields()) {
            return Ok(());
        }
        self.sum_ref_length = 0;
        for i in 0..tables.table_count() {
            let table = tables.table_mut(i);
            let _ = table.ha_index_or_rnd_end();
            if let Err(e) = table.ha_rnd_init(thd, false) {
                return Err(table.print_error(thd, e));
            }
            let null_flag = self.has_null_flags && table.nullable;
            self.sum_ref_length += table.file.ref_length() as usize + usize::from(null_flag);
        }
        Ok(())
    }

    /// `Read`: `false` after the last row.
    pub fn read(
        &mut self,
        thd: &mut Thd,
        tables: &mut impl SortTables,
        sort: Option<&Filesort>,
    ) -> Result<bool, Reported> {
        if self.result.found_records == 0 {
            return Ok(false);
        }
        if let Some((sort, addon_fields)) = sort.and_then(|s| Some((s, s.param.addon_fields.as_ref()?))) {
            return self.read_addon_fields(thd, tables, sort, addon_fields);
        }
        loop {
            let length = self.sum_ref_length;
            let positions = match &mut self.result.rows {
                SortedResult::Positions(positions) => {
                    let end = self.result.found_records as usize * length;
                    if self.at == end {
                        return Ok(false);
                    }
                    self.at += length;
                    &positions[self.at - length..self.at]
                }
                SortedResult::File(file) => {
                    self.row.resize(length, 0);
                    if !file.read(thd, &mut self.row)? {
                        return Ok(false);
                    }
                    &self.row[..]
                }
                _ => return Ok(false),
            };
            if read_positions(thd, tables, positions, self.has_null_flags, self.ignore_not_found_rows)? {
                return Ok(true);
            }
        }
    }

    fn read_addon_fields(
        &mut self,
        thd: &mut Thd,
        tables: &mut impl SortTables,
        sort: &Filesort,
        addon_fields: &AddonFields,
    ) -> Result<bool, Reported> {
        match &mut self.result.rows {
            SortedResult::Buffer => {
                if self.at as u64 == self.result.found_records {
                    return Ok(false);
                }
                let record = sort.buffer.get_sorted_record(self.at);
                self.at += 1;
                addon_fields.unpack(thd, tables, &record[sort.param.key_length(record)..]);
            }
            SortedResult::File(file) => {
                let packed = addon_fields.using_packed_addons;
                let mut length = sort.param.fixed_res_length as usize;
                self.row.resize(if packed { SIZE_OF_LENGTH_FIELD } else { length }, 0);
                if !file.read(thd, &mut self.row)? {
                    return Ok(false);
                }
                if packed {
                    length = SIZE_OF_LENGTH_FIELD + length_at(&self.row);
                    self.row.resize(length, 0);
                    file.read(thd, &mut self.row[SIZE_OF_LENGTH_FIELD..])?;
                }
                addon_fields.unpack(thd, tables, &self.row);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Ends reading of the tables, and gives the memory back.
    pub fn end(&mut self, tables: &mut impl SortTables) {
        for i in 0..tables.table_count() {
            let _ = tables.table_mut(i).ha_index_or_rnd_end();
        }
        *self = SortedRows::default();
    }
}

/// Goes to a row by the positions in all tables; `false` if one of them is not there any more.
fn read_positions(
    thd: &mut Thd,
    tables: &mut impl SortTables,
    mut positions: &[u8],
    has_null_flags: bool,
    ignore_not_found_rows: bool,
) -> Result<bool, Reported> {
    for i in 0..tables.table_count() {
        let table = tables.table_mut(i);
        let mut is_null = false;
        if has_null_flags && table.nullable {
            is_null = positions[0] != 0;
            positions = &positions[1..];
        }
        let (position, rest) = positions.split_at(table.file.ref_length() as usize);
        positions = rest;
        if is_null {
            table.set_null_row();
            continue;
        }
        match table.ha_rnd_pos(thd, 0, position) {
            Ok(()) => {}
            Err(HaError::RECORD_DELETED) => return Ok(false),
            Err(HaError::KEY_NOT_FOUND) if ignore_not_found_rows => return Ok(false),
            Err(e) => {
                thd.check_killed()?;
                return Err(table.print_error(thd, e));
            }
        }
    }
    Ok(true)
}
