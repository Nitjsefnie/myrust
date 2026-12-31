// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0row.cc.
//! Between rows, index entries and records.

use crate::data0data::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::rem0rec::*;

/// `row_rec_to_index_entry`: the record as a tuple of all fields of the index, whose values are copies.
pub fn row_rec_to_index_entry(tuple: &mut dtuple_t, p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) {
    let n = offsets.n_fields().min(index.n_fields);
    tuple.reset(n);
    dict_index_copy_types(tuple, index, n);
    for i in 0..n {
        match rec_get_nth_field(p, rec, offsets, index, i) {
            Some(v) if offsets.nth_extern(index, i) => tuple.set_ext_field(i, v),
            v => tuple.set_field(i, v),
        }
    }
    tuple.info_bits = rec_get_info_bits(p, rec, index.table.is_comp());
}
