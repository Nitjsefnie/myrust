// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.h (TABLE::record), sql/field.h (Field_blob).

/// What a blob takes in the record behind its length: a pointer in MySQL. The bytes stay zero here and the value lies in
/// `Record::blobs`; they are kept because record lengths and offsets are visible.
pub const BLOB_REF_LENGTH: usize = 8;

/// `TABLE::record[n]`: one row in the server's format. Null bits first, then every field at its offset.
#[derive(Clone, Debug, Default)]
pub struct Record {
    pub buf: Box<[u8]>,
    /// The values of the blob fields, by `Field::blob_index`. A cleared one keeps its memory for the next row.
    pub blobs: Box<[Vec<u8>]>,
}

impl Record {
    pub fn new(length: usize, blobs: usize) -> Record {
        Record {
            buf: vec![0; length].into(),
            blobs: vec![Vec::new(); blobs].into(),
        }
    }

    /// Takes over another row of the same table without giving up memory.
    pub fn copy_from(&mut self, other: &Record) {
        self.buf.copy_from_slice(&other.buf);
        self.blobs
            .iter_mut()
            .zip(&other.blobs)
            .for_each(|(a, b)| a.clone_from(b));
    }
}
