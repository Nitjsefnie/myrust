// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.h (TABLE::record), sql/field.h (Field_blob).

use session::CheckFields;

/// What a blob takes in the record behind its length: a pointer in MySQL. The bytes stay zero here and the value lies in
/// `Record::blobs`; they are kept because record lengths and offsets are visible.
pub const BLOB_REF_LENGTH: usize = 8;

/// What MySQL keeps in the `Field`s of an opened table, and what most rows are without.
#[derive(Clone, Copy, Debug, Default)]
pub struct FieldState {
    /// A NOT NULL column takes NULL for a while, since a trigger may change it.
    pub is_tmp_nullable: bool,
    pub is_tmp_null: bool,
    /// The check that was asked for when NULL was stored.
    pub check_for_truncated_fields: CheckFields,
    /// The warnings that a statement gives once: 1 is `ER_BAD_NULL_ERROR`, 2 `ER_NO_DEFAULT_FOR_FIELD`.
    pub warnings_pushed: u8,
}

/// `TABLE::record[n]`: one row in the server's format. Null bits first, then every field at its offset.
#[derive(Clone, Debug, Default)]
pub struct Record {
    pub buf: Box<[u8]>,
    /// The values of the blob fields, by `Field::blob_index`. A cleared one keeps its memory for the next row.
    pub blobs: Box<[Vec<u8>]>,
    /// By the number of the field; empty unless a statement needs it.
    states: Vec<FieldState>,
}

impl Record {
    pub fn new(length: usize, blobs: usize) -> Record {
        Record {
            buf: vec![0; length].into(),
            blobs: vec![Vec::new(); blobs].into(),
            states: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn state(&self, field: u16) -> Option<&FieldState> {
        self.states.get(field as usize)
    }

    pub(crate) fn state_mut(&mut self, field: u16) -> &mut FieldState {
        let field = field as usize;
        if self.states.len() <= field {
            self.states.resize(field + 1, FieldState::default());
        }
        &mut self.states[field]
    }

    /// `reset_warnings` of all fields: a statement begins.
    pub fn reset_states(&mut self) {
        self.states.clear();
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
