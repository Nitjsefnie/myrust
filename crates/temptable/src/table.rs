// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/src/table.cc, storage/temptable/include/temptable/{table,storage}.h.

//! The rows of a table, in the order in which they came, and its indexes. A row is named by its number, which it keeps; a deleted one leaves a
//! gap. If all columns are of fixed size a row is the server's record, else a `Row`.

use crate::allocator::{Allocator, BlockNumber};
use crate::index::{Cells, Cursor, Index, SearchKey};
use crate::row::*;
use errors::HaError;
use handler::*;
use session::Thd;
use std::sync::Arc;

/// `STORAGE_PAGE_SIZE`
const PAGE_SIZE: usize = 64 << 10;
/// `Storage::META_BYTES_PER_PAGE`
const PAGE_META: usize = 16;
/// `sizeof(Row)`, `sizeof(Column)`, `sizeof(Table::Index_entry)`, `sizeof(Cursor)`
const SIZEOF_ROW: usize = 24;
const SIZEOF_COLUMN: usize = 16;
const SIZEOF_INDEX_ENTRY: usize = 16;
const SIZEOF_CURSOR: usize = 24;

/// How many rows a page has, and its size.
fn page_layout(element_size: usize) -> (usize, usize) {
    let used = (element_size + 1).next_multiple_of(8);
    let per_page = (PAGE_SIZE - PAGE_META) / used;
    (per_page, used * per_page + PAGE_META)
}

/// `Storage`: only one of the two is used.
#[derive(Debug, Default)]
struct Storage {
    /// Records, as many as fit in 64 KiB.
    pages: Vec<Box<[u8]>>,
    rows: Vec<(Row, BlockNumber)>,
    /// A bit for each row that is gone.
    deleted: Vec<u64>,
    /// The numbers go up to here.
    end: u32,
    count: u32,
    page_blocks: Vec<BlockNumber>,
}

/// `Table`
#[derive(Debug)]
pub struct TempTable {
    share: Arc<TableShare>,
    allocator: Allocator,
    storage: Storage,
    all_columns_are_fixed_size: bool,
    indexes_are_enabled: bool,
    record_length: usize,
    rows_per_page: usize,
    page_size: usize,
    pub indexes: Vec<Index>,
}

/// The cells of a row in an index.
struct RowCells<'a> {
    table: &'a RowReader<'a>,
    row: u32,
}

/// What reading a value needs, apart from the indexes.
struct RowReader<'a> {
    share: &'a TableShare,
    storage: &'a Storage,
    is_fixed: bool,
    record_length: usize,
    rows_per_page: usize,
}

impl Cells for RowCells<'_> {
    fn cell(&self, part: &KeyPart, _: usize) -> Cell<'_> {
        let t = self.table;
        let cell = if t.is_fixed {
            let record = t.record(self.row);
            let field = &t.share.fields[part.field_index as usize];
            let is_null = field.null_bit != 0 && record[field.null_offset as usize] & field.null_bit != 0;
            (!is_null).then(|| &record[field.offset as usize..][..field.pack_length_in_rec() as usize])
        } else {
            let row = &t.storage.rows[self.row as usize].0;
            cell_of_row(row, t.share.fields.len(), part.field_index.into())
        };
        cell.map(|data| &data[..data.len().min(part.length.into())])
    }
}

/// A record of the server that is not in the table.
struct RecordCells<'a> {
    share: &'a TableShare,
    record: &'a Record,
}

impl Cells for RecordCells<'_> {
    fn cell(&self, part: &KeyPart, _: usize) -> Cell<'_> {
        let field = &self.share.fields[part.field_index as usize];
        let data = user_data(field, self.record);
        (!field.is_null(self.record)).then(|| &data[..data.len().min(part.length.into())])
    }
}

impl RowReader<'_> {
    #[inline]
    fn record(&self, row: u32) -> &[u8] {
        let row = row as usize;
        let at = row % self.rows_per_page * self.record_length;
        &self.storage.pages[row / self.rows_per_page][at..at + self.record_length]
    }
}

impl TempTable {
    pub fn new(thd: &Thd, share: &Arc<TableShare>) -> HaResult<TempTable> {
        let all_columns_are_fixed_size = share.fields.iter().all(is_fixed_size);
        let element_size = if all_columns_are_fixed_size {
            share.rec_buff_length as usize
        } else {
            SIZEOF_ROW
        };
        let (rows_per_page, page_size) = page_layout(element_size);
        if rows_per_page == 0 {
            return Err(HaError::TOO_BIG_ROW);
        }
        let mut allocator = Allocator::new(thd.shared.thread_id, thd.variables.tmp_table_size);
        allocator.allocate(share.fields.len() * SIZEOF_COLUMN)?;
        allocator.allocate(share.keys.len() * SIZEOF_INDEX_ENTRY)?;
        let indexes = share
            .keys
            .iter()
            .map(|key| Index::new(key, &share.fields, &mut allocator));
        let indexes = indexes.collect::<HaResult<_>>()?;
        allocator.allocate(share.keys.len() * SIZEOF_CURSOR)?;
        Ok(TempTable {
            allocator,
            storage: Storage::default(),
            all_columns_are_fixed_size,
            indexes_are_enabled: true,
            record_length: share.reclength as usize,
            rows_per_page,
            page_size,
            indexes,
            share: share.clone(),
        })
    }

    pub fn number_of_rows(&self) -> u64 {
        self.storage.count.into()
    }

    /// The last failure was that of `tmp_table_size`.
    pub fn hit_table_limit(&self) -> bool {
        self.allocator.hit_table_limit
    }

    fn reader(&self) -> RowReader<'_> {
        RowReader {
            share: &self.share,
            storage: &self.storage,
            is_fixed: self.all_columns_are_fixed_size,
            record_length: self.record_length,
            rows_per_page: self.rows_per_page,
        }
    }

    fn is_deleted(&self, row: u32) -> bool {
        let deleted = self.storage.deleted.get(row as usize / 64);
        deleted.is_some_and(|bits| bits >> (row % 64) & 1 != 0)
    }

    /// The first row from number `row` on.
    #[inline]
    pub fn next_row(&self, row: u32) -> Option<u32> {
        let mut rows = row..self.storage.end;
        if self.storage.deleted.is_empty() {
            return rows.next();
        }
        rows.find(|&row| !self.is_deleted(row))
    }

    /// `row`: writes it into a record of the server.
    #[inline]
    pub fn copy_to(&self, row: u32, record: &mut Record) {
        if self.all_columns_are_fixed_size {
            record.buf.copy_from_slice(self.reader().record(row));
        } else {
            row_to_record(&self.storage.rows[row as usize].0, &self.share.fields, record);
        }
    }

    fn write_row(&mut self, row: u32, record: &Record) {
        let (page, at) = (row as usize / self.rows_per_page, row as usize % self.rows_per_page);
        let at = at * self.record_length;
        self.storage.pages[page][at..at + self.record_length].copy_from_slice(&record.buf);
    }

    /// `Storage::allocate_back`
    fn allocate_back(&mut self) -> HaResult<u32> {
        let row = self.storage.end;
        if (row as usize).is_multiple_of(self.rows_per_page) {
            self.storage.page_blocks.push(self.allocator.allocate(self.page_size)?);
            if self.all_columns_are_fixed_size {
                let page = vec![0; self.rows_per_page * self.record_length];
                self.storage.pages.push(page.into());
            }
        }
        self.storage.end += 1;
        self.storage.count += 1;
        Ok(row)
    }

    /// `Storage::deallocate_back`: the last row, and those before it that are gone already.
    fn deallocate_back(&mut self) {
        self.storage.count -= 1;
        loop {
            self.storage.end -= 1;
            let end = self.storage.end;
            self.storage.rows.truncate(end as usize);
            if let Some(bits) = self.storage.deleted.get_mut(end as usize / 64) {
                *bits &= !(1 << (end % 64));
            }
            if (end as usize).is_multiple_of(self.rows_per_page) {
                let block = self.storage.page_blocks.pop().expect("the page of the row");
                self.allocator.deallocate(block, self.page_size);
                self.storage.pages.pop();
            }
            if end == 0 || !self.is_deleted(end - 1) {
                return;
            }
        }
    }

    fn free_row(&mut self, row: u32) {
        if let Some((data, block)) = self.storage.rows.get_mut(row as usize) {
            let bytes = stored_row_bytes(data, self.share.fields.len());
            self.allocator.deallocate(*block, bytes);
            *data = Row::default();
        }
    }

    /// `insert`
    pub fn insert(&mut self, record: &Record) -> HaResult<()> {
        let row = self.allocate_back()?;
        if self.all_columns_are_fixed_size {
            self.write_row(row, record);
        } else {
            let fields = &self.share.fields;
            let block = self.allocator.allocate(row_bytes(fields, record));
            let block = block.inspect_err(|_| self.deallocate_back())?;
            self.storage.rows.push((make_row(&self.share.fields, record), block));
        }
        if !self.indexes_are_enabled {
            return Ok(());
        }
        let inserted = self.indexes_insert(row);
        if inserted.is_err() {
            self.free_row(row);
            self.deallocate_back();
        }
        inserted
    }

    /// Calls `f` with the indexes and what reads the rows.
    fn with_indexes<T>(&mut self, f: impl FnOnce(&mut [Index], &mut Allocator, &RowReader) -> T) -> T {
        let reader = RowReader {
            share: &self.share,
            storage: &self.storage,
            is_fixed: self.all_columns_are_fixed_size,
            record_length: self.record_length,
            rows_per_page: self.rows_per_page,
        };
        f(&mut self.indexes, &mut self.allocator, &reader)
    }

    /// `indexes_insert`: into all indexes or none.
    fn indexes_insert(&mut self, row: u32) -> HaResult<()> {
        self.with_indexes(|indexes, allocator, table| {
            let rows = |row| RowCells { table, row };
            for i in 0..indexes.len() {
                if let Err(e) = indexes[i].insert(allocator, row, rows) {
                    for index in &mut indexes[..i] {
                        index.erase(allocator, row, rows);
                    }
                    return Err(e);
                }
            }
            Ok(())
        })
    }

    /// `update` of row number `row`. The columns of an index cannot change.
    pub fn update(&mut self, thd: &mut Thd, old: &Record, new: &Record, row: u32) -> HaResult<()> {
        if self.indexes_are_enabled {
            let cells = |record| RecordCells {
                share: &self.share,
                record,
            };
            let is_changed = |index: &Index| {
                index
                    .columns
                    .compare(&cells(old), &cells(new), index.columns.0.len())
                    .is_ne()
            };
            if self.indexes.iter().any(is_changed) {
                let _ = thd.my_error(errors::ER_CHECK_NOT_IMPLEMENTED, &["update of indexes".into()]);
                return Err(HaError::UNSUPPORTED);
            }
        }
        if self.all_columns_are_fixed_size {
            self.write_row(row, new);
        } else {
            let block = self.allocator.allocate(row_bytes(&self.share.fields, new))?;
            self.free_row(row);
            self.storage.rows[row as usize] = (make_row(&self.share.fields, new), block);
        }
        Ok(())
    }

    /// `remove`
    pub fn remove(&mut self, row: u32) -> HaResult<()> {
        if self.indexes_are_enabled {
            let erased = self.with_indexes(|indexes, allocator, table| {
                let mut indexes = indexes.iter_mut();
                indexes.all(|index| index.erase(allocator, row, |row| RowCells { table, row }))
            });
            if !erased {
                return Err(HaError::TABLE_CORRUPT);
            }
        }
        self.free_row(row);
        if row + 1 == self.storage.end {
            self.deallocate_back();
        } else {
            self.storage.count -= 1;
            let word = row as usize / 64;
            if self.storage.deleted.len() <= word {
                self.storage.deleted.resize(word + 1, 0);
            }
            self.storage.deleted[word] |= 1 << (row % 64);
        }
        Ok(())
    }

    /// `truncate`
    pub fn truncate(&mut self) {
        for row in 0..self.storage.rows.len() as u32 {
            if !self.is_deleted(row) {
                self.free_row(row);
            }
        }
        for block in std::mem::take(&mut self.storage.page_blocks) {
            self.allocator.deallocate(block, self.page_size);
        }
        self.storage = Storage::default();
        for index in &mut self.indexes {
            index.truncate(&mut self.allocator);
        }
    }

    pub fn disable_indexes(&mut self) {
        self.indexes_are_enabled = false;
    }

    /// `enable_indexes`: only while the table is empty.
    pub fn enable_indexes(&mut self) -> HaResult<()> {
        if self.storage.count != 0 && !self.indexes_are_enabled {
            return Err(HaError::WRONG_COMMAND);
        }
        self.indexes_are_enabled = true;
        Ok(())
    }

    pub fn indexes_are_enabled(&self) -> bool {
        self.indexes_are_enabled
    }

    /// `index_read`: the number of the row, if there is one.
    pub fn index_read(&self, idx: usize, cursor: &mut Cursor, key: &[u8], flag: RkeyFunction) -> HaResult<Option<u32>> {
        let (index, table) = (&self.indexes[idx], &self.reader());
        let key = SearchKey::new(index, key);
        index.read(cursor, &key, flag, |row| RowCells { table, row })
    }

    /// `index_next_conditional`
    pub fn index_next(&self, idx: usize, cursor: &mut Cursor, only_if_same: bool) -> HaResult<u32> {
        let table = &self.reader();
        self.indexes[idx].next(cursor, only_if_same, |row| RowCells { table, row })
    }
}
