// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0upd.cc, storage/innobase/include/row0upd.h,
// storage/innobase/include/row0upd.ic.
//! Changes of a row: the fields of an index record that get new values.

use crate::data0data::*;
use crate::data0type::*;
use crate::dict0mem::*;
use crate::mach0data::*;
use crate::rem0rec::*;
use crate::univ::*;

#[derive(Clone, Copy, Debug, Default)]
pub struct upd_field_t {
    /// Position in the index: in the clustered one for an update of a row
    pub field_no: usize,
    /// The old value was stored externally.
    pub ext_in_old: bool,
    /// Length of the local part of the old value, if it was
    pub orig_len: u32,
}

/// An update. The new value of `fields[i]` is field `i` of `vals`.
#[derive(Clone, Debug, Default)]
pub struct upd_t {
    pub info_bits: u8,
    pub fields: Vec<upd_field_t>,
    pub vals: dtuple_t,
}

impl upd_t {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.info_bits = 0;
        self.fields.clear();
        self.vals.reset(0);
    }

    /// `upd_field_set_field_no`, `dfield_set_data`
    pub fn push(&mut self, field_no: usize, typ: dtype_t, val: Option<&[u8]>) {
        self.fields.push(upd_field_t {
            field_no,
            ..Default::default()
        });
        self.vals.push(typ, val);
    }

    /// `upd_get_field_by_field_no`: which of the changes is of that field
    pub fn find(&self, field_no: usize) -> Option<usize> {
        self.fields.iter().position(|f| f.field_no == field_no)
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

/// `row_upd_write_sys_vals_to_log`
pub fn row_upd_write_sys_vals_to_log(b: &mut Vec<u8>, index: &dict_index_t, trx_id: trx_id_t, roll_ptr: roll_ptr_t) {
    let pos = index.get_sys_col_pos(DATA_TRX_ID).expect("a clustered index");
    mach_write_compressed(b, pos as u32);
    b.extend_from_slice(&roll_ptr.to_be_bytes()[1..]);
    mach_u64_write_compressed(b, trx_id);
}

/// `row_upd_parse_sys_vals`: position of `DB_TRX_ID`, transaction, roll pointer
pub fn row_upd_parse_sys_vals(r: &mut Reader<'_>) -> Option<(usize, trx_id_t, roll_ptr_t)> {
    let pos = r.compressed()? as usize;
    let roll_ptr = mach_read_from_7(r.bytes(DATA_ROLL_PTR_LEN)?, 0);
    Some((pos, r.u64_compressed()?, roll_ptr))
}

/// `row_upd_index_write_log`
pub fn row_upd_index_write_log(b: &mut Vec<u8>, update: &upd_t) {
    b.push(update.info_bits);
    mach_write_compressed(b, update.fields.len() as u32);
    for (i, f) in update.fields.iter().enumerate() {
        mach_write_compressed(b, f.field_no as u32);
        match update.vals.field(i) {
            None => mach_write_compressed(b, UNIV_SQL_NULL),
            Some(v) => {
                mach_write_compressed(b, v.len() as u32);
                b.extend_from_slice(v);
            }
        }
    }
}

/// `row_upd_index_parse`
pub fn row_upd_index_parse(r: &mut Reader<'_>, index: &dict_index_t) -> Option<upd_t> {
    let mut u = upd_t::new();
    u.info_bits = r.u8()?;
    for _ in 0..r.compressed()? {
        let mut field_no = r.compressed()? as usize;
        if field_no >= REC_MAX_N_FIELDS {
            field_no = index.get_col_pos(field_no - REC_MAX_N_FIELDS, true, true)?;
        }
        let len = r.compressed()?;
        let v = if len == UNIV_SQL_NULL {
            None
        } else {
            Some(r.bytes(len as usize)?)
        };
        u.push(field_no, dtype_t::default(), v);
    }
    Some(u)
}

/// `row_upd_rec_in_place`: the new values are as long as the old ones.
pub fn row_upd_rec_in_place(p: &mut [u8], rec: usize, index: &dict_index_t, offsets: &Offsets, update: &upd_t) {
    let comp = offsets.comp();
    let mut keep = REC_INFO_VERSION_FLAG;
    if comp {
        keep |= REC_INFO_INSTANT_FLAG;
    }
    let old = rec_get_info_bits(p, rec, comp) & keep;
    rec_set_info_bits(p, rec, comp, update.info_bits & REC_INFO_BITS_MASK & !keep | old);
    for (i, f) in update.fields.iter().enumerate() {
        rec_set_nth_field(p, rec, offsets, index, f.field_no, update.vals.field(i));
    }
}

/// `row_upd_rec_sys_fields_in_recovery`: `pos` is a position as the record has its fields.
pub fn row_upd_rec_sys_fields_in_recovery(
    p: &mut [u8],
    rec: usize,
    offsets: &Offsets,
    pos: usize,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
) {
    let (o, _) = offsets.nth_low(pos);
    mach_write_to_6(p, rec + o, trx_id);
    mach_write_to_7(p, rec + o + DATA_TRX_ID_LEN, roll_ptr);
}

/// `row_upd_changes_field_size_or_external`: whether the record cannot be changed where it is
pub fn row_upd_changes_field_size_or_external(index: &dict_index_t, offsets: &Offsets, update: &upd_t) -> bool {
    let comp = offsets.comp();
    update.fields.iter().enumerate().any(|(i, f)| {
        let new = &update.vals.fields[i];
        let n = f.field_no;
        let new_len = if new.is_null() && !comp {
            index.get_col(n).typ.get_fixed_size(false) as u32
        } else {
            new.len()
        };
        let old_len = if offsets.nth_default(index, n) {
            UNIV_SQL_ADD_COL_DEFAULT
        } else if comp && offsets.nth_sql_null(index, n) {
            UNIV_SQL_NULL
        } else {
            offsets.nth_size(index, n) as u32
        };
        new.ext || old_len != new_len || offsets.nth_extern(index, n)
    })
}

/// `row_upd_index_replace_new_col_vals_index_pos`: the new values of an update of this very index. The update learns
/// which old values were stored externally. With `order_only` only the fields that are the key.
pub fn row_upd_index_replace_new_col_vals_index_pos(
    entry: &mut dtuple_t,
    index: &dict_index_t,
    update: &mut upd_t,
    order_only: bool,
) {
    entry.info_bits = update.info_bits;
    let n = if order_only { index.n_uniq } else { index.n_fields };
    for i in 0..update.fields.len() {
        let f = &mut update.fields[i];
        if f.field_no < n.min(entry.n_fields()) {
            f.ext_in_old = entry.fields[f.field_no].ext;
            entry.copy_field(f.field_no, &update.vals, i);
        }
    }
}

/// Where a record of the clustered index has `DB_TRX_ID`: `row_get_trx_id_offset`
pub fn row_get_trx_id_offset(index: &dict_index_t, offsets: &Offsets) -> usize {
    if index.trx_id_offset != 0 {
        return index.trx_id_offset;
    }
    let pos = index.get_sys_col_pos(DATA_TRX_ID).expect("a clustered index");
    offsets.nth(index, pos).0
}

/// `row_upd_rec_sys_fields`
pub fn row_upd_rec_sys_fields(
    p: &mut [u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
) {
    let o = rec + row_get_trx_id_offset(index, offsets);
    mach_write_to_6(p, o, trx_id);
    mach_write_to_7(p, o + DATA_TRX_ID_LEN, roll_ptr);
}

/// `row_upd_index_entry_sys_field`
pub fn row_upd_index_entry_sys_field(entry: &mut dtuple_t, index: &dict_index_t, typ: u32, val: u64) {
    let pos = index.get_sys_col_pos(typ).expect("a clustered index");
    let len = if typ == DATA_TRX_ID { 6 } else { DATA_ROLL_PTR_LEN };
    entry.set_field(pos, Some(&val.to_be_bytes()[8 - len..]));
}
