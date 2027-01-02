// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/pack_rows.h, sql/pack_rows.cc.

//! The rows of several tables as one string of bytes, for the buffers of joins and groups: of each table only the columns that are read.

use handler::{BLOB_FLAG, Field, FieldKind, NOT_NULL_FLAG, Table};
use item::{OpenTables, TableId, TableMap};
use session::Thd;

/// `pack_rows::Table`
#[derive(Clone, Debug)]
struct PackedTable {
    table: TableId,
    /// The numbers of the fields that are read.
    columns: Vec<u16>,
    copy_null_flags: bool,
    /// Whether it takes part in weedout, by its position.
    wants_rowid: bool,
    is_const: bool,
}

/// `TableCollection`
#[derive(Clone, Debug, Default)]
pub struct TableCollection {
    tables: Vec<PackedTable>,
    pub tables_bitmap: TableMap,
    ref_and_null_bytes_size: usize,
    pub has_blob_column: bool,
    pub store_rowids: bool,
}

fn has_blob(field: &Field) -> bool {
    field.flags & BLOB_FLAG != 0 || field.is_array() || field.is_blob()
}

impl TableCollection {
    /// `tables`: each with its bit, and whether it is a const table.
    pub fn new(
        open: &OpenTables,
        tables: &[(TableId, TableMap, bool)],
        store_rowids: bool,
        tables_to_get_rowid_for: TableMap,
    ) -> TableCollection {
        let mut all = TableCollection {
            store_rowids,
            ..Default::default()
        };
        for &(id, map, is_const) in tables {
            let table = &open[id];
            all.tables_bitmap |= map;
            all.ref_and_null_bytes_size += table.file.ref_length() as usize + usize::from(table.nullable);
            let columns: Vec<u16> = table.read_set_internal.iter().map(|i| i as u16).collect();
            let fields = || columns.iter().map(|&i| &table.share.fields[i as usize]);
            all.has_blob_column |= fields().any(has_blob);
            let copy_null_flags =
                fields().any(|f| f.flags & NOT_NULL_FLAG == 0 || matches!(f.kind, FieldKind::Bit { bit_len: 1.., .. }));
            if copy_null_flags {
                all.ref_and_null_bytes_size += table.share.null_bytes as usize;
            }
            all.tables.push(PackedTable {
                table: id,
                columns,
                copy_null_flags,
                wants_rowid: tables_to_get_rowid_for & map != 0,
                is_const,
            });
        }
        all
    }

    /// `ComputeRowSizeUpperBound`: with blobs, of the rows that stand in the records now.
    pub fn row_size_upper_bound(&self, open: &OpenTables) -> usize {
        let mut size = self.ref_and_null_bytes_size;
        for packed in &self.tables {
            let table = &open[packed.table];
            for &i in &packed.columns {
                let field = &table.share.fields[i as usize];
                size += if !has_blob(field) {
                    field.max_packed_col_length() as usize
                } else if field.is_null(&table.record[0]) {
                    0
                } else {
                    let length = table.record[0].blobs[field.blob_index as usize].len();
                    length + field.pack_length() as usize - handler::BLOB_REF_LENGTH
                };
            }
        }
        size
    }

    /// `StoreFromTableBuffers`: the rows in the records now.
    pub fn store(&self, open: &OpenTables, out: &mut Vec<u8>) {
        out.clear();
        for packed in &self.tables {
            let table = &open[packed.table];
            if table.nullable {
                out.push(table.null_row.into());
            }
            if packed.copy_null_flags {
                out.extend(table.null_flags());
            }
            for &i in &packed.columns {
                let field = &table.share.fields[i as usize];
                if !table.null_row && !field.is_null(&table.record[0]) {
                    field.pack(&table.record[0], out, usize::MAX);
                }
            }
            if self.store_rowids && packed.has_rowid(table) {
                out.extend(&table.position);
                let length = table.file.ref_length() as usize;
                out.resize(out.len() + length - table.position.len(), 0);
            }
        }
    }

    /// `LoadIntoTableBuffers`: puts them back; gives what is left behind them.
    pub fn load<'a>(&self, thd: &mut Thd, open: &mut OpenTables, mut from: &'a [u8]) -> &'a [u8] {
        for packed in &self.tables {
            let table = &mut open[packed.table];
            let mut null_row = false;
            if table.nullable {
                null_row = from[0] != 0;
                from = &from[1..];
            }
            if packed.copy_null_flags {
                let (flags, rest) = from.split_at(table.share.null_bytes as usize);
                table.restore_null_flags(flags);
                from = rest;
            }
            if null_row {
                table.set_null_row();
            } else {
                table.reset_null_row();
                let row = &mut table.record[0];
                for &i in &packed.columns {
                    let field = &table.share.fields[i as usize];
                    if !field.is_null(row) {
                        let used = field.unpack(thd, row, from, 0);
                        from = &from[used..];
                    }
                }
            }
            if self.store_rowids && packed.has_rowid(table) {
                let (position, rest) = from.split_at(table.file.ref_length() as usize);
                table.position.clear();
                table.position.extend(position);
                from = rest;
            }
        }
        from
    }

    /// These tables have the position of their row out of a join buffer further in.
    pub fn except_buffered(mut self, buffered: &[TableId]) -> TableCollection {
        for packed in self.tables.iter_mut().filter(|t| buffered.contains(&t.table)) {
            packed.wants_rowid = false;
        }
        self
    }

    /// `RequestRowId`: every table that weedout knows tells the position of its row.
    pub fn request_row_id(&self, open: &mut OpenTables) {
        for packed in self.tables.iter().filter(|t| t.wants_rowid) {
            let table = &mut open[packed.table];
            if packed.has_rowid(table) {
                table.position();
            }
        }
    }

    pub fn prepare_for_request_row_id(&self, open: &mut OpenTables) {
        for packed in self.tables.iter().filter(|t| t.wants_rowid) {
            open[packed.table].prepare_for_position();
        }
    }
}

impl PackedTable {
    /// `ShouldCopyRowId`, `can_call_position`
    fn has_rowid(&self, table: &Table) -> bool {
        !self.is_const && !(table.nullable && table.null_row)
    }
}
