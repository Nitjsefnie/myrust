// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/data0data.h, storage/innobase/include/data0data.ic,
// storage/innobase/data/data0data.cc.
//! A row or a key outside a page: typed fields. The values lie one after the other in one buffer that belongs to the
//! tuple, so that a tuple used again for the next row allocates nothing.

use crate::data0type::*;
use crate::dict0mem::*;
use crate::page0zip::page_zip_rec_needs_ext;
use crate::rem0rec::*;
use crate::univ::*;

pub const BTR_EXTERN_FIELD_REF_SIZE: usize = 20;
pub const field_ref_zero: [u8; BTR_EXTERN_FIELD_REF_SIZE] = [0; BTR_EXTERN_FIELD_REF_SIZE];

#[derive(Clone, Copy, Debug, Default)]
pub struct dfield_t {
    off: u32,
    /// `UNIV_SQL_NULL` for NULL
    len: u32,
    /// The value is a local prefix followed by a reference to the rest in LOB pages.
    pub ext: bool,
    pub typ: dtype_t,
}

impl dfield_t {
    #[inline]
    pub fn is_null(&self) -> bool {
        self.len == UNIV_SQL_NULL
    }

    #[inline]
    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Debug, Default)]
pub struct dtuple_t {
    /// Info bits of the record this is to become: `REC_INFO_…` and `REC_STATUS_…`.
    pub info_bits: u8,
    /// How many of the fields a search compares.
    pub n_fields_cmp: usize,
    pub fields: Vec<dfield_t>,
    /// Values of virtual columns.
    pub v_fields: Vec<dfield_t>,
    buf: Vec<u8>,
}

impl dtuple_t {
    /// `dtuple_create`: every field NULL and without a type.
    pub fn new(n_fields: usize) -> Self {
        let mut t = dtuple_t::default();
        t.reset(n_fields);
        t
    }

    pub fn reset(&mut self, n_fields: usize) {
        self.info_bits = 0;
        self.n_fields_cmp = n_fields;
        self.fields.clear();
        self.fields.resize(
            n_fields,
            dfield_t {
                len: UNIV_SQL_NULL,
                ..Default::default()
            },
        );
        self.v_fields.clear();
        self.buf.clear();
    }

    #[inline]
    pub fn n_fields(&self) -> usize {
        self.fields.len()
    }

    /// `None` for NULL
    #[inline]
    pub fn field(&self, i: usize) -> Option<&[u8]> {
        self.value(&self.fields[i])
    }

    #[inline]
    pub fn value(&self, f: &dfield_t) -> Option<&[u8]> {
        (!f.is_null()).then(|| &self.buf[f.off as usize..(f.off + f.len) as usize])
    }

    pub fn field_mut(&mut self, i: usize) -> Option<&mut [u8]> {
        let f = self.fields[i];
        (!f.is_null()).then(|| &mut self.buf[f.off as usize..(f.off + f.len) as usize])
    }

    /// `dfield_set_data`, `dfield_set_null`. A value no longer than the one it replaces takes its place.
    pub fn set_field(&mut self, i: usize, data: Option<&[u8]>) {
        let f = &mut self.fields[i];
        f.ext = false;
        Self::store(&mut self.buf, f, data);
    }

    /// A value with its reference to LOB pages at the end.
    pub fn set_ext_field(&mut self, i: usize, data: &[u8]) {
        self.set_field(i, Some(data));
        self.fields[i].ext = true;
    }

    fn store(buf: &mut Vec<u8>, f: &mut dfield_t, data: Option<&[u8]>) {
        let Some(data) = data else {
            f.len = UNIV_SQL_NULL;
            return;
        };
        if f.is_null() || (f.len as usize) < data.len() {
            f.off = buf.len() as u32;
            buf.extend_from_slice(data);
        } else {
            buf[f.off as usize..f.off as usize + data.len()].copy_from_slice(data);
        }
        f.len = data.len() as u32;
    }

    /// Adds a field; returns its number.
    pub fn push(&mut self, typ: dtype_t, data: Option<&[u8]>) -> usize {
        let mut f = dfield_t {
            len: UNIV_SQL_NULL,
            typ,
            ..Default::default()
        };
        Self::store(&mut self.buf, &mut f, data);
        self.fields.push(f);
        self.n_fields_cmp = self.fields.len();
        self.fields.len() - 1
    }

    /// `dtuple_init_v_fld`: `n` virtual columns without a value (`DATA_MISSING`)
    pub fn init_v(&mut self, n: usize) {
        let mut missing = dfield_t {
            len: UNIV_SQL_NULL,
            ..Default::default()
        };
        missing.typ.mtype = DATA_MISSING;
        self.v_fields.clear();
        self.v_fields.resize(n, missing);
    }

    pub fn push_v(&mut self, typ: dtype_t, data: Option<&[u8]>) {
        self.init_v(self.v_fields.len() + 1);
        self.set_v_field(self.v_fields.len() - 1, typ, data);
    }

    pub fn v_field(&self, i: usize) -> Option<&[u8]> {
        self.value(&self.v_fields[i])
    }

    pub fn set_v_field(&mut self, i: usize, typ: dtype_t, data: Option<&[u8]>) {
        let f = &mut self.v_fields[i];
        f.typ = typ;
        Self::store(&mut self.buf, f, data);
    }

    /// `dtuple_copy_v_fields`
    pub fn copy_v_fields(&mut self, from: &dtuple_t) {
        self.init_v(from.v_fields.len());
        for (i, f) in from.v_fields.iter().enumerate() {
            self.set_v_field(i, f.typ, from.value(f));
        }
    }

    /// `dfield_copy` from another tuple
    pub fn copy_field(&mut self, i: usize, from: &dtuple_t, j: usize) {
        self.fields[i].typ = from.fields[j].typ;
        self.set_field(i, from.field(j));
        self.fields[i].ext = from.fields[j].ext;
    }

    /// `dfield_set_len` to a shorter value: a column prefix.
    pub fn truncate_field(&mut self, i: usize, len: usize) {
        debug_assert!(!self.fields[i].is_null() && len <= self.fields[i].len as usize);
        self.fields[i].len = len as u32;
        self.fields[i].ext = false;
    }

    /// `dtuple_t::ignore_trailing_default`: a record of a table with columns added the old instant way ends before the
    /// first of them if they all have their defaults.
    pub fn ignore_trailing_default(&mut self, index: &dict_index_t) {
        let min = index.get_instant_fields();
        let mut n = self.fields.len();
        while n > min {
            match &index.get_col(n - 1).instant_default {
                Some(d) if d.as_deref() == self.field(n - 1) => n -= 1,
                _ => break,
            }
        }
        self.fields.truncate(n);
        self.n_fields_cmp = self.n_fields_cmp.min(n);
    }

    pub fn has_ext(&self) -> bool {
        self.fields.iter().any(|f| f.ext)
    }

    /// `dtuple_get_n_ext`
    pub fn n_ext(&self) -> usize {
        self.fields.iter().filter(|f| f.ext).count()
    }

    /// `dtuple_get_data_size`
    pub fn data_size(&self, comp: bool) -> usize {
        self.fields
            .iter()
            .map(|f| {
                if f.is_null() {
                    f.typ.get_fixed_size(comp)
                } else {
                    f.len as usize
                }
            })
            .sum()
    }

    pub fn contains_null(&self, n: usize) -> bool {
        self.fields[..n].iter().any(|f| f.is_null())
    }
}

/// One value moved out of a record into LOB pages.
pub struct big_rec_field_t {
    pub field_no: usize,
    pub data: Vec<u8>,
    pub ext_in_old: bool,
    pub ext_in_new: bool,
}

#[derive(Default)]
pub struct big_rec_t {
    pub fields: Vec<big_rec_field_t>,
}

/// Longest value that is never moved to LOB pages.
pub const BTR_EXTERN_LOCAL_STORED_MAX_SIZE: usize = BTR_EXTERN_FIELD_REF_SIZE * 2;

/// Moves the longest fields of `entry` out until its record fits a page. `None` if it cannot be made to fit; `entry`
/// is then to be thrown away. For an update, `old_ext` tells for a field number the reference its old value has, which
/// the new value goes on using.
pub fn dtuple_convert_big_rec(
    index: &dict_index_t,
    entry: &mut dtuple_t,
    mut old_ext: impl FnMut(usize) -> Option<[u8; BTR_EXTERN_FIELD_REF_SIZE]>,
) -> Option<big_rec_t> {
    if !index.is_clustered() {
        return None;
    }
    let local_prefix_len = if index.table.has_atomic_blobs() {
        0
    } else {
        DICT_ANTELOPE_MAX_INDEX_COL_LEN
    };
    let local_len = local_prefix_len + BTR_EXTERN_FIELD_REF_SIZE;
    let mut vector = big_rec_t::default();
    let (comp, zip_size) = (index.table.is_comp(), index.table.zip_size());
    while page_zip_rec_needs_ext(rec_get_converted_size(index, entry), comp, entry.fields.len(), zip_size) {
        let mut longest = None;
        for i in index.n_unique_in_tree()..entry.n_fields() {
            let f = &entry.fields[i];
            let ifield = index.get_field(i);
            if ifield.fixed_len != 0
                || f.is_null()
                || f.ext
                || f.len as usize <= local_len
                || f.len as usize <= BTR_EXTERN_LOCAL_STORED_MAX_SIZE
                || !ifield.col.typ.is_big()
            {
                continue;
            }
            let savings = f.len as usize - local_len;
            if longest.is_none_or(|(_, s)| s < savings) {
                longest = Some((i, savings));
            }
        }
        let (i, _) = longest?;
        let value = entry.field(i).unwrap();
        let data = value[local_prefix_len..].to_vec();
        let mut local = value[..local_prefix_len].to_vec();
        let old = old_ext(i);
        local.extend_from_slice(&old.unwrap_or(field_ref_zero));
        entry.set_ext_field(i, &local);
        vector.fields.push(big_rec_field_t {
            field_no: i,
            data,
            ext_in_old: old.is_some(),
            ext_in_new: true,
        });
    }
    Some(vector)
}

/// Undoes [`dtuple_convert_big_rec`].
pub fn dtuple_convert_back_big_rec(entry: &mut dtuple_t, vector: big_rec_t) {
    for b in vector.fields {
        let local = entry.field(b.field_no).unwrap();
        let mut v = local[..local.len() - BTR_EXTERN_FIELD_REF_SIZE].to_vec();
        v.extend_from_slice(&b.data);
        entry.set_field(b.field_no, Some(&v));
    }
}
