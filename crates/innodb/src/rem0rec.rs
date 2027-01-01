// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/rem/rem0rec.cc, storage/innobase/rem/rec.h, storage/innobase/rem/rec.cc,
// storage/innobase/include/rem0rec.ic, storage/innobase/include/rem0lrec.h, storage/innobase/rem/rem0wrec.cc.
//! Records. A record is a buffer (a page, or a copy) and the offset of its origin in it: the header with the field
//! lengths lies before the origin, the values after it.
//!
//! COMPACT, DYNAMIC (`comp`): lengths of variable-length fields, null bits, [row version or number of fields], 5 bytes
//! of header. REDUNDANT: end offsets of all fields in 1 or 2 bytes each, [row version], 6 bytes of header.

use crate::data0data::*;
use crate::data0type::*;
use crate::dict0mem::*;
use crate::mach0data::*;
use crate::page0page::page_get_free_space_of_empty;
use crate::univ::*;

pub const REC_MAX_N_FIELDS: usize = 1023;
pub const REC_MAX_HEAP_NO: usize = 2 * 8192 - 1;
pub const REC_MAX_N_OWNED: usize = 15;
pub const REC_MAX_DATA_SIZE: usize = 16384;

const REC_NEXT: usize = 2;
const REC_NEW_HEAP_NO: usize = 4;
const REC_OLD_HEAP_NO: usize = 5;
const REC_HEAP_NO_SHIFT: usize = 3;
const REC_OLD_SHORT: usize = 3;
const REC_OLD_N_FIELDS: usize = 4;
const REC_OLD_N_FIELDS_MASK: usize = 0x7FE;
const REC_NEW_STATUS: usize = 3;
pub const REC_NEW_STATUS_MASK: u8 = 7;
const REC_OLD_N_OWNED: usize = 6;
const REC_NEW_N_OWNED: usize = 5;
const REC_N_OWNED_MASK: u8 = 0xF;
const REC_OLD_INFO_BITS: usize = 6;
const REC_NEW_INFO_BITS: usize = 5;
const REC_TMP_INFO_BITS: usize = 1;
pub const REC_INFO_BITS_MASK: u8 = 0xF0;

/// The first record of the leftmost page of a level above the leaves: smaller than every key.
pub const REC_INFO_MIN_REC_FLAG: u8 = 0x10;
pub const REC_INFO_DELETED_FLAG: u8 = 0x20;
pub const REC_INFO_VERSION_FLAG: u8 = 0x40;
pub const REC_INFO_INSTANT_FLAG: u8 = 0x80;

pub const REC_N_OLD_EXTRA_BYTES: usize = 6;
pub const REC_N_NEW_EXTRA_BYTES: usize = 5;
pub const REC_N_TMP_EXTRA_BYTES: usize = 1;

pub const REC_STATUS_ORDINARY: u8 = 0;
pub const REC_STATUS_NODE_PTR: u8 = 1;
pub const REC_STATUS_INFIMUM: u8 = 2;
pub const REC_STATUS_SUPREMUM: u8 = 3;
pub const REC_NODE_PTR_SIZE: usize = 4;

const REC_1BYTE_SQL_NULL_MASK: usize = 0x80;
const REC_2BYTE_SQL_NULL_MASK: usize = 0x8000;
const REC_2BYTE_EXTERN_MASK: usize = 0x4000;
const REC_1BYTE_OFFS_LIMIT: usize = 0x7F;
const REC_N_FIELDS_TWO_BYTES_FLAG: u8 = 0x80;
const REC_N_FIELDS_ONE_BYTE_MAX: u8 = 0x7F;

const REC_OFFS_COMPACT: u32 = 1 << 31;
const REC_OFFS_SQL_NULL: u32 = 1 << 31;
const REC_OFFS_EXTERNAL: u32 = 1 << 30;
const REC_OFFS_DEFAULT: u32 = 1 << 29;
const REC_OFFS_DROP: u32 = 1 << 28;
const REC_OFFS_MASK: u32 = REC_OFFS_DROP - 1;

const N_INLINE: usize = 100;

/// Where the fields of one record end: `offsets` of `rec_get_offsets()`. Kept by a cursor and filled again for each
/// record, so that only records of very many fields ever allocate.
///
/// `base()[0]` is the size of the header with flags, `base()[1 + n]` the end of field `n` with flags.
#[derive(Clone)]
pub struct Offsets {
    n_fields: usize,
    inline: [u32; N_INLINE],
    heap: Vec<u32>,
}

impl Default for Offsets {
    fn default() -> Self {
        Offsets {
            n_fields: 0,
            inline: [0; N_INLINE],
            heap: Vec::new(),
        }
    }
}

impl Offsets {
    pub fn new() -> Self {
        Self::default()
    }

    fn init(&mut self, n_fields: usize) -> &mut [u32] {
        self.n_fields = n_fields;
        if n_fields < N_INLINE {
            &mut self.inline[..=n_fields]
        } else {
            self.heap.resize(n_fields + 1, 0);
            &mut self.heap[..=n_fields]
        }
    }

    #[inline]
    fn base(&self) -> &[u32] {
        if self.n_fields < N_INLINE {
            &self.inline[..=self.n_fields]
        } else {
            &self.heap[..=self.n_fields]
        }
    }

    #[inline]
    pub fn n_fields(&self) -> usize {
        self.n_fields
    }

    pub fn comp(&self) -> bool {
        self.base()[0] & REC_OFFS_COMPACT != 0
    }

    pub fn any_extern(&self) -> bool {
        self.base()[0] & REC_OFFS_EXTERNAL != 0
    }

    #[inline]
    pub fn extra_size(&self) -> usize {
        (self.base()[0] & !(REC_OFFS_COMPACT | REC_OFFS_EXTERNAL)) as usize
    }

    #[inline]
    pub fn data_size(&self) -> usize {
        (self.base()[self.n_fields] & REC_OFFS_MASK) as usize
    }

    /// `rec_offs_size`: bytes of the whole record
    #[inline]
    pub fn size(&self) -> usize {
        self.data_size() + self.extra_size()
    }

    /// `rec_get_nth_field_offs`: offset from the origin and length, which may be one of the `UNIV_SQL_…` values.
    /// `n` is a position as the record has the fields.
    #[inline]
    pub fn nth_low(&self, n: usize) -> (usize, u32) {
        let b = self.base();
        let offs = if n == 0 { 0 } else { b[n] & REC_OFFS_MASK };
        let end = b[1 + n];
        let len = if end & REC_OFFS_SQL_NULL != 0 {
            UNIV_SQL_NULL
        } else if end & REC_OFFS_DEFAULT != 0 {
            UNIV_SQL_ADD_COL_DEFAULT
        } else if end & REC_OFFS_DROP != 0 {
            UNIV_SQL_INSTANT_DROP_COL
        } else {
            (end & REC_OFFS_MASK) - offs
        };
        (offs as usize, len)
    }

    /// The same for field `n` of the index.
    #[inline]
    pub fn nth(&self, index: &dict_index_t, n: usize) -> (usize, u32) {
        self.nth_low(index.get_field_off_pos(n))
    }

    #[inline]
    pub fn nth_extern(&self, index: &dict_index_t, n: usize) -> bool {
        self.base()[1 + index.get_field_off_pos(n)] & REC_OFFS_EXTERNAL != 0
    }

    pub fn nth_sql_null(&self, index: &dict_index_t, n: usize) -> bool {
        self.base()[1 + index.get_field_off_pos(n)] & REC_OFFS_SQL_NULL != 0
    }

    pub fn nth_default(&self, index: &dict_index_t, n: usize) -> bool {
        self.base()[1 + index.get_field_off_pos(n)] & REC_OFFS_DEFAULT != 0
    }

    /// `rec_offs_nth_size`: bytes the field takes, also when it is NULL
    pub fn nth_size(&self, index: &dict_index_t, n: usize) -> usize {
        let n = index.get_field_off_pos(n);
        let b = self.base();
        let start = if n == 0 { 0 } else { b[n] };
        (b[1 + n].wrapping_sub(start) & REC_OFFS_MASK) as usize
    }

    pub fn make_nth_extern(&mut self, index: &dict_index_t, n: usize) {
        let n = index.get_field_off_pos(n);
        let count = self.n_fields;
        let b = if count < N_INLINE {
            &mut self.inline[..]
        } else {
            &mut self.heap[..]
        };
        b[1 + n] |= REC_OFFS_EXTERNAL;
        b[0] |= REC_OFFS_EXTERNAL;
    }

    /// `rec_offs_n_extern`
    pub fn n_extern(&self) -> usize {
        self.base()[1..].iter().filter(|&&e| e & REC_OFFS_EXTERNAL != 0).count()
    }
}

/// Bytes of field `n` of the index, `None` for NULL. A column added after the record was written has its default, one
/// dropped before it the empty value.
#[inline]
pub fn rec_get_nth_field<'a>(
    p: &'a [u8],
    rec: usize,
    offsets: &Offsets,
    index: &'a dict_index_t,
    n: usize,
) -> Option<&'a [u8]> {
    let n = index.get_field_off_pos(n);
    let (offs, len) = offsets.nth_low(n);
    match len {
        UNIV_SQL_NULL => None,
        UNIV_SQL_ADD_COL_DEFAULT => index.get_nth_default(n),
        UNIV_SQL_INSTANT_DROP_COL => Some(&[]),
        _ => Some(&p[rec + offs..rec + offs + len as usize]),
    }
}

#[inline]
pub fn rec_get_next_offs(p: &[u8], rec: usize, comp: bool) -> usize {
    let v = mach_read_from_2(p, rec - REC_NEXT);
    if comp && v != 0 { (rec + v) & (p.len() - 1) } else { v }
}

#[inline]
pub fn rec_set_next_offs(p: &mut [u8], rec: usize, comp: bool, next: usize) {
    let v = if comp && next != 0 {
        next.wrapping_sub(rec) & 0xFFFF
    } else {
        next
    };
    mach_write_to_2(p, rec - REC_NEXT, v);
}

pub fn rec_get_n_fields_old_raw(p: &[u8], rec: usize) -> usize {
    (mach_read_from_2(p, rec - REC_OLD_N_FIELDS) & REC_OLD_N_FIELDS_MASK) >> 1
}

fn rec_set_n_fields_old(p: &mut [u8], rec: usize, n: usize) {
    let v = mach_read_from_2(p, rec - REC_OLD_N_FIELDS) & !REC_OLD_N_FIELDS_MASK;
    mach_write_to_2(p, rec - REC_OLD_N_FIELDS, v | n << 1);
}

#[inline]
pub fn rec_get_status(p: &[u8], rec: usize) -> u8 {
    p[rec - REC_NEW_STATUS] & REC_NEW_STATUS_MASK
}

pub fn rec_set_status(p: &mut [u8], rec: usize, bits: u8) {
    let b = &mut p[rec - REC_NEW_STATUS];
    *b = *b & !REC_NEW_STATUS_MASK | bits;
}

const fn n_owned_offs(comp: bool) -> usize {
    if comp { REC_NEW_N_OWNED } else { REC_OLD_N_OWNED }
}

const fn info_bits_offs(comp: bool) -> usize {
    if comp { REC_NEW_INFO_BITS } else { REC_OLD_INFO_BITS }
}

const fn heap_no_offs(comp: bool) -> usize {
    if comp { REC_NEW_HEAP_NO } else { REC_OLD_HEAP_NO }
}

#[inline]
pub fn rec_get_n_owned(p: &[u8], rec: usize, comp: bool) -> usize {
    (p[rec - n_owned_offs(comp)] & REC_N_OWNED_MASK) as usize
}

pub fn rec_set_n_owned(p: &mut [u8], rec: usize, comp: bool, n: usize) {
    let b = &mut p[rec - n_owned_offs(comp)];
    *b = *b & !REC_N_OWNED_MASK | n as u8;
}

#[inline]
pub fn rec_get_info_bits(p: &[u8], rec: usize, comp: bool) -> u8 {
    p[rec - info_bits_offs(comp)] & REC_INFO_BITS_MASK
}

pub fn rec_set_info_bits(p: &mut [u8], rec: usize, comp: bool, bits: u8) {
    let b = &mut p[rec - info_bits_offs(comp)];
    *b = *b & !REC_INFO_BITS_MASK | bits;
}

/// `rec_get_info_and_status_bits`
pub fn rec_get_info_and_status_bits(p: &[u8], rec: usize, comp: bool) -> u8 {
    rec_get_info_bits(p, rec, comp) | if comp { rec_get_status(p, rec) } else { 0 }
}

pub fn rec_set_info_and_status_bits(p: &mut [u8], rec: usize, bits: u8) {
    rec_set_status(p, rec, bits & REC_NEW_STATUS_MASK);
    rec_set_info_bits(p, rec, true, bits & REC_INFO_BITS_MASK);
}

#[inline]
pub fn rec_get_deleted_flag(p: &[u8], rec: usize, comp: bool) -> bool {
    p[rec - info_bits_offs(comp)] & REC_INFO_DELETED_FLAG != 0
}

fn set_info_flag(p: &mut [u8], rec: usize, comp: bool, flag: u8, on: bool) {
    let b = &mut p[rec - info_bits_offs(comp)];
    *b = if on { *b | flag } else { *b & !flag };
}

pub fn rec_set_deleted_flag(p: &mut [u8], rec: usize, comp: bool, flag: bool) {
    set_info_flag(p, rec, comp, REC_INFO_DELETED_FLAG, flag);
}

pub fn rec_get_heap_no(p: &[u8], rec: usize, comp: bool) -> usize {
    mach_read_from_2(p, rec - heap_no_offs(comp)) >> REC_HEAP_NO_SHIFT
}

pub fn rec_set_heap_no(p: &mut [u8], rec: usize, comp: bool, heap_no: usize) {
    let o = rec - heap_no_offs(comp);
    let v = mach_read_from_2(p, o) & 7;
    mach_write_to_2(p, o, v | heap_no << REC_HEAP_NO_SHIFT);
}

fn rec_get_1byte_offs_flag(p: &[u8], rec: usize) -> bool {
    p[rec - REC_OLD_SHORT] & 1 != 0
}

fn is_versioned(p: &[u8], rec: usize, comp: bool) -> bool {
    rec_get_info_bits(p, rec, comp) & REC_INFO_VERSION_FLAG != 0
}

pub fn rec_old_is_versioned(p: &[u8], rec: usize) -> bool {
    is_versioned(p, rec, false)
}

pub fn rec_new_is_versioned(p: &[u8], rec: usize) -> bool {
    is_versioned(p, rec, true)
}

/// Fields of a REDUNDANT record. Records of a clustered leaf page may be older than the index: they count as whole.
fn rec_get_n_fields_old(p: &[u8], rec: usize, index: &dict_index_t) -> usize {
    let n = rec_get_n_fields_old_raw(p, rec);
    if index.has_instant_cols_or_row_versions() && n > index.n_unique_in_tree_nonleaf() + 1 {
        return index.n_total_fields();
    }
    n
}

fn end_info_1(p: &[u8], rec: usize, extra: usize, n: usize) -> usize {
    p[rec - (extra + n + 1)] as usize
}

fn end_info_2(p: &[u8], rec: usize, extra: usize, n: usize) -> usize {
    mach_read_from_2(p, rec - (extra + 2 * n + 2))
}

fn old_extra(p: &[u8], rec: usize) -> usize {
    REC_N_OLD_EXTRA_BYTES + rec_old_is_versioned(p, rec) as usize
}

/// `rec_get_nth_field_offs_old_low`: offset and length of field `n` as a REDUNDANT record has it, and whether it is
/// stored externally.
pub fn rec_get_nth_field_offs_old_low(p: &[u8], rec: usize, n: usize) -> (usize, u32, bool) {
    let extra = old_extra(p, rec);
    let (short, start, end);
    if rec_get_1byte_offs_flag(p, rec) {
        short = true;
        start = if n == 0 {
            0
        } else {
            end_info_1(p, rec, extra, n - 1) & !REC_1BYTE_SQL_NULL_MASK
        };
        end = end_info_1(p, rec, extra, n);
    } else {
        short = false;
        let mask = REC_2BYTE_SQL_NULL_MASK | REC_2BYTE_EXTERN_MASK;
        start = if n == 0 {
            0
        } else {
            end_info_2(p, rec, extra, n - 1) & !mask
        };
        end = end_info_2(p, rec, extra, n);
    }
    let (null, ext) = if short {
        (REC_1BYTE_SQL_NULL_MASK, 0)
    } else {
        (REC_2BYTE_SQL_NULL_MASK, REC_2BYTE_EXTERN_MASK)
    };
    if end & null != 0 {
        return (start, UNIV_SQL_NULL, false);
    }
    (start, ((end & !ext) - start) as u32, end & ext != 0)
}

/// Sets the NULL bit of a field of a REDUNDANT record.
fn rec_set_nth_field_null_bit_low(p: &mut [u8], rec: usize, i: usize, val: bool) {
    let extra = old_extra(p, rec);
    let (o, mask) = if rec_get_1byte_offs_flag(p, rec) {
        (rec - (extra + i + 1), REC_1BYTE_SQL_NULL_MASK as u8)
    } else {
        (rec - (extra + 2 * i + 2), (REC_2BYTE_SQL_NULL_MASK >> 8) as u8)
    };
    p[o] = if val { p[o] | mask } else { p[o] & !mask };
}

/// Overwrites field `n` with a value of the same size. NULL is possible in REDUNDANT records only, whose NULL takes as
/// much room as a value.
pub fn rec_set_nth_field(
    p: &mut [u8],
    rec: usize,
    offsets: &Offsets,
    index: &dict_index_t,
    n: usize,
    data: Option<&[u8]>,
) {
    let pos = index.get_field_off_pos(n);
    let n_drop = |p: &[u8]| {
        if !offsets.comp() && rec_old_is_versioned(p, rec) {
            offsets.base()[1..=pos]
                .iter()
                .filter(|&&e| e & REC_OFFS_DROP != 0)
                .count()
        } else {
            0
        }
    };
    let (offs, len) = offsets.nth_low(pos);
    let Some(data) = data else {
        if len != UNIV_SQL_NULL {
            assert!(!offsets.comp());
            p[rec + offs..rec + offs + len as usize].fill(0);
            let d = n_drop(p);
            rec_set_nth_field_null_bit_low(p, rec, pos - d, true);
        }
        return;
    };
    if len == UNIV_SQL_NULL {
        let d = n_drop(p);
        rec_set_nth_field_null_bit_low(p, rec, pos - d, false);
    } else {
        debug_assert_eq!(len as usize, data.len());
    }
    p[rec + offs..rec + offs + data.len()].copy_from_slice(data);
}

/// By which rules the header of a COMPACT record is read; see `get_rec_insert_state()`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum REC_INSERT_STATE {
    BEFORE_INSTANT_ADD_OLD,
    AFTER_INSTANT_ADD_OLD,
    BEFORE_INSTANT_ADD_NEW,
    /// Row version 0 (after an upgrade) or later
    VERSIONED,
    NO_INSTANT_NO_VERSION,
}
use REC_INSERT_STATE::*;

fn get_rec_insert_state(p: &[u8], rec: usize, index: &dict_index_t, temp: bool) -> REC_INSERT_STATE {
    if !index.has_instant_cols_or_row_versions() {
        return NO_INSTANT_NO_VERSION;
    }
    let bits = p[rec - if temp { REC_TMP_INFO_BITS } else { REC_NEW_INFO_BITS }];
    if bits & REC_INFO_VERSION_FLAG != 0 {
        VERSIONED
    } else if bits & REC_INFO_INSTANT_FLAG != 0 {
        AFTER_INSTANT_ADD_OLD
    } else if index.table.has_instant_cols() {
        BEFORE_INSTANT_ADD_OLD
    } else {
        BEFORE_INSTANT_ADD_NEW
    }
}

/// `rec_get_n_fields_instant`: number of fields written before the null bits, and how many bytes it takes.
fn rec_get_n_fields_instant(p: &[u8], ptr: usize) -> (usize, usize) {
    if p[ptr] & REC_N_FIELDS_TWO_BYTES_FLAG == 0 {
        return (p[ptr] as usize, 1);
    }
    (
        ((p[ptr] & REC_N_FIELDS_ONE_BYTE_MAX) as usize) << 8 | p[ptr - 1] as usize,
        2,
    )
}

/// Null bits and field lengths of a COMPACT record, read backwards from its header. Positions are one past the next
/// byte: a record in a buffer of its own may have nothing before its header.
struct NullsLens {
    nulls: usize,
    null_mask: u8,
    lens: usize,
}

impl NullsLens {
    fn new(nulls: usize, n_null: usize) -> Self {
        NullsLens {
            nulls,
            null_mask: 1,
            lens: nulls - UT_BITS_IN_BYTES(n_null),
        }
    }

    #[inline]
    fn is_null(&mut self, p: &[u8]) -> bool {
        if self.null_mask == 0 {
            self.nulls -= 1;
            self.null_mask = 1;
        }
        let r = p[self.nulls - 1] & self.null_mask != 0;
        self.null_mask <<= 1;
        r
    }

    /// Length, and whether the field is stored externally
    #[inline]
    fn len(&mut self, p: &[u8], big: bool) -> (u32, bool) {
        let len = p[self.lens - 1] as u32;
        self.lens -= 1;
        if big && len & 0x80 != 0 {
            let len = len << 8 | p[self.lens - 1] as u32;
            self.lens -= 1;
            return (len & 0x3FFF, len & 0x4000 != 0);
        }
        (len, false)
    }
}

fn rec_init_offsets_comp_ordinary(p: &[u8], rec: usize, temp: bool, index: &dict_index_t, base: &mut [u32]) {
    let comp = index.table.is_comp();
    let mut state = get_rec_insert_state(p, rec, index, temp);
    let mut nulls = rec - if temp { 0 } else { REC_N_NEW_EXTRA_BYTES };
    if temp && state != NO_INSTANT_NO_VERSION {
        nulls -= REC_N_TMP_EXTRA_BYTES;
    }
    let mut row_version = 0;
    let mut non_default_fields = index.n_total_fields();
    let n_null = match state {
        NO_INSTANT_NO_VERSION => index.n_nullable,
        VERSIONED => {
            row_version = p[nulls - 1] as row_version_t;
            nulls -= 1;
            index.get_nullable_in_version(row_version)
        }
        // A REDUNDANT table's log of an online ALTER TABLE has the columns of version 0.
        _ if temp && !comp => index.get_nullable_in_version(0),
        AFTER_INSTANT_ADD_OLD => {
            let (n, length) = rec_get_n_fields_instant(p, nulls - 1);
            non_default_fields = n;
            nulls -= length;
            index.calculate_n_instant_nullable(n)
        }
        BEFORE_INSTANT_ADD_OLD => {
            non_default_fields = index.get_instant_fields();
            index.get_nullable_before_instant_add_drop()
        }
        BEFORE_INSTANT_ADD_NEW => index.get_nullable_before_instant_add_drop(),
    };
    let var_fixed = temp && !comp;
    if var_fixed && matches!(state, BEFORE_INSTANT_ADD_OLD | AFTER_INSTANT_ADD_OLD) {
        state = BEFORE_INSTANT_ADD_NEW;
    }
    let mut h = NullsLens::new(nulls, n_null);
    let mut offs = 0u32;
    let mut any_ext = 0;
    for (i, end) in base[1..].iter_mut().enumerate() {
        let field = index.get_physical_field(i);
        let typ = &field.col.typ;
        *end = match state {
            VERSIONED | BEFORE_INSTANT_ADD_NEW if field.col.is_dropped_in_or_before(row_version) => {
                offs | REC_OFFS_DROP
            }
            VERSIONED | BEFORE_INSTANT_ADD_NEW if field.col.is_added_after(row_version) => {
                instant_offset(index, i, offs)
            }
            BEFORE_INSTANT_ADD_OLD | AFTER_INSTANT_ADD_OLD if i >= non_default_fields => instant_offset(index, i, offs),
            _ if typ.is_nullable() && h.is_null(p) => offs | REC_OFFS_SQL_NULL,
            _ if field.fixed_len == 0 || var_fixed && typ.get_fixed_size(true) == 0 => {
                let (len, ext) = h.len(p, typ.is_big());
                offs += len;
                if ext {
                    any_ext = REC_OFFS_EXTERNAL;
                    offs | REC_OFFS_EXTERNAL
                } else {
                    offs
                }
            }
            _ => {
                offs += field.fixed_len;
                offs
            }
        };
    }
    base[0] = (rec - h.lens) as u32 | REC_OFFS_COMPACT | any_ext;
}

fn instant_offset(index: &dict_index_t, phy: usize, offs: u32) -> u32 {
    offs | REC_OFFS_DEFAULT
        | if index.get_nth_default(phy).is_none() {
            REC_OFFS_SQL_NULL
        } else {
            0
        }
}

fn rec_init_offsets_new(p: &[u8], rec: usize, index: &dict_index_t, base: &mut [u32]) {
    match rec_get_status(p, rec) {
        REC_STATUS_ORDINARY => return rec_init_offsets_comp_ordinary(p, rec, false, index, base),
        REC_STATUS_NODE_PTR => (),
        _ => {
            base[0] = REC_N_NEW_EXTRA_BYTES as u32 | REC_OFFS_COMPACT;
            base[1] = 8;
            return;
        }
    }
    let n_node_ptr_field = index.n_unique_in_tree_nonleaf();
    let mut h = NullsLens::new(
        rec - REC_N_NEW_EXTRA_BYTES,
        index.get_nullable_before_instant_add_drop(),
    );
    let mut offs = 0u32;
    for (i, end) in base[1..].iter_mut().enumerate() {
        if i == n_node_ptr_field {
            offs += REC_NODE_PTR_SIZE as u32;
            *end = offs;
            continue;
        }
        let field = index.get_field(i);
        if field.col.is_nullable() && h.is_null(p) {
            *end = offs | REC_OFFS_SQL_NULL;
            continue;
        }
        offs += if field.fixed_len != 0 {
            field.fixed_len
        } else {
            h.len(p, field.col.typ.is_big()).0
        };
        *end = offs;
    }
    base[0] = (rec - h.lens) as u32 | REC_OFFS_COMPACT;
}

fn rec_init_offsets_old(p: &[u8], rec: usize, index: &dict_index_t, base: &mut [u32]) {
    let versioned = rec_old_is_versioned(p, rec);
    let extra = REC_N_OLD_EXTRA_BYTES + versioned as usize;
    let row_version = if versioned { p[rec - extra] as row_version_t } else { 0 };
    let n_raw = rec_get_n_fields_old_raw(p, rec);
    let short = rec_get_1byte_offs_flag(p, rec);
    let instant = index.has_instant_cols_or_row_versions();
    let mut any_ext = 0;
    let mut offs = 0u32;
    let mut n_dropped = 0;
    for (i, end) in base[1..].iter_mut().enumerate() {
        if instant {
            let col = &index.get_physical_field(i).col;
            if versioned && col.is_added_after(row_version) || !versioned && i >= n_raw {
                *end = instant_offset(index, i, offs);
                continue;
            }
            if versioned && col.is_dropped_in_or_before(row_version) {
                *end = offs | REC_OFFS_DROP;
                n_dropped += 1;
                continue;
            }
        }
        let n = i - n_dropped;
        let info;
        let mut flags = 0;
        if short {
            info = end_info_1(p, rec, extra, n);
            offs = (info & !REC_1BYTE_SQL_NULL_MASK) as u32;
            if info & REC_1BYTE_SQL_NULL_MASK != 0 {
                flags = REC_OFFS_SQL_NULL;
            }
        } else {
            info = end_info_2(p, rec, extra, n);
            offs = (info & !(REC_2BYTE_SQL_NULL_MASK | REC_2BYTE_EXTERN_MASK)) as u32;
            if info & REC_2BYTE_SQL_NULL_MASK != 0 {
                flags = REC_OFFS_SQL_NULL;
            }
            if info & REC_2BYTE_EXTERN_MASK != 0 {
                flags |= REC_OFFS_EXTERNAL;
                any_ext = REC_OFFS_EXTERNAL;
            }
        }
        *end = offs | flags;
    }
    base[0] = (extra + if short { n_raw } else { 2 * n_raw }) as u32 | any_ext;
}

/// Fills `offsets` for the first `n_fields` fields of the record, as far as it has them.
pub fn rec_get_offsets(p: &[u8], rec: usize, index: &dict_index_t, offsets: &mut Offsets, n_fields: usize) {
    let comp = index.table.is_comp();
    let n = if !comp {
        rec_get_n_fields_old(p, rec, index)
    } else {
        match rec_get_status(p, rec) {
            REC_STATUS_ORDINARY => index.n_total_fields(),
            REC_STATUS_NODE_PTR => index.n_unique_in_tree_nonleaf() + 1,
            _ => 1,
        }
    };
    let base = offsets.init(n.min(n_fields).max(1));
    if comp {
        rec_init_offsets_new(p, rec, index, base)
    } else {
        rec_init_offsets_old(p, rec, index, base)
    }
}

/// `rec_get_offsets_reverse`: the header stands forwards at `extra`, as redo records of an insert have it.
pub fn rec_get_offsets_reverse(extra: &[u8], index: &dict_index_t, node_ptr: bool, offsets: &mut Offsets) {
    // The header is read through the usual reader after turning it round.
    let n_node_ptr_field = if node_ptr {
        index.n_unique_in_tree_nonleaf()
    } else {
        ULINT_UNDEFINED
    };
    let n = if node_ptr { n_node_ptr_field + 1 } else { index.n_fields };
    let mut nulls = 0;
    let mut null_mask = 1u8;
    let mut lens = UT_BITS_IN_BYTES(index.n_nullable);
    let mut offs = 0u32;
    let mut any_ext = 0;
    let base = offsets.init(n);
    for (i, end) in base[1..].iter_mut().enumerate() {
        if i == n_node_ptr_field {
            offs += REC_NODE_PTR_SIZE as u32;
            *end = offs;
            continue;
        }
        let field = index.get_field(i);
        if field.col.is_nullable() {
            if null_mask == 0 {
                nulls += 1;
                null_mask = 1;
            }
            let null = extra[nulls] & null_mask != 0;
            null_mask <<= 1;
            if null {
                *end = offs | REC_OFFS_SQL_NULL;
                continue;
            }
        }
        let mut flags = 0;
        if field.fixed_len != 0 {
            offs += field.fixed_len;
        } else {
            let mut len = extra[lens] as u32;
            lens += 1;
            if field.col.typ.is_big() && len & 0x80 != 0 {
                len = len << 8 | extra[lens] as u32;
                lens += 1;
                if len & 0x4000 != 0 {
                    any_ext = REC_OFFS_EXTERNAL;
                    flags = REC_OFFS_EXTERNAL;
                }
                len &= 0x3FFF;
            }
            offs += len;
        }
        *end = offs | flags;
    }
    base[0] = (lens + REC_N_NEW_EXTRA_BYTES) as u32 | REC_OFFS_COMPACT | any_ext;
}

/// Whether a record of the index is written with its row version. A tuple of fewer fields comes from a rollback or a
/// recovery of a record older than the first instant ADD COLUMN.
pub fn is_store_version(index: &dict_index_t, n_tuple_fields: usize) -> bool {
    index.has_instant_cols_or_row_versions() && n_tuple_fields >= index.n_fields
}

fn get_nullable_fields_for_rec(index: &dict_index_t, n_fields: usize, version: row_version_t) -> usize {
    if !is_valid_row_version(version) {
        index.get_nullable_in_version(0)
    } else if index.row_versions {
        index.get_nullable_in_version(version)
    } else if index.instant_cols {
        index.get_n_nullable_before(n_fields)
    } else {
        index.n_nullable
    }
}

/// Bytes of header and of values of the COMPACT record for the first `n_fields` fields, without a node pointer.
fn rec_get_converted_size_comp_prefix_low(
    index: &dict_index_t,
    tuple: &dtuple_t,
    n_fields: usize,
    status: Option<u8>,
    temp: bool,
    version: row_version_t,
) -> (usize, usize) {
    let mut n_null = if n_fields > 0 {
        get_nullable_fields_for_rec(index, n_fields, version)
    } else {
        0
    };
    let mut extra = 0;
    if index.is_tuple_instant_format(n_fields) {
        match status {
            Some(REC_STATUS_ORDINARY) => {
                extra += if is_store_version(index, n_fields) || n_fields <= REC_N_FIELDS_ONE_BYTE_MAX as usize {
                    1
                } else {
                    2
                };
            }
            Some(REC_STATUS_NODE_PTR) => n_null = index.get_nullable_before_instant_add_drop(),
            _ => (),
        }
    }
    extra += if temp { 0 } else { REC_N_NEW_EXTRA_BYTES } + UT_BITS_IN_BYTES(n_null);
    let var_fixed = temp && !index.table.is_comp();
    let mut data = 0;
    for (f, field) in tuple.fields[..n_fields].iter().zip(&index.fields) {
        if f.is_null() || !field.col.is_visible_in_version(version) {
            continue;
        }
        if field.fixed_len == 0 || var_fixed && field.col.typ.get_fixed_size(true) == 0 {
            extra += if f.ext || f.len() >= 128 && field.col.typ.is_big() {
                2
            } else {
                1
            };
        }
        data += f.len() as usize;
    }
    (extra, data)
}

/// `rec_get_converted_size_comp_prefix`
pub fn rec_get_converted_size_comp_prefix(index: &dict_index_t, tuple: &dtuple_t, n_fields: usize) -> usize {
    let version = index.table.current_row_version;
    let (extra, data) = rec_get_converted_size_comp_prefix_low(index, tuple, n_fields, None, false, version);
    extra + data
}

fn rec_get_converted_size_comp(index: &dict_index_t, tuple: &dtuple_t) -> (usize, usize) {
    let status = tuple.info_bits & REC_NEW_STATUS_MASK;
    let (n, add) = match status {
        REC_STATUS_ORDINARY => (tuple.n_fields(), 0),
        REC_STATUS_NODE_PTR => (tuple.n_fields() - 1, REC_NODE_PTR_SIZE),
        _ => return (REC_N_NEW_EXTRA_BYTES, 8),
    };
    let version = index.table.current_row_version;
    let (extra, data) = rec_get_converted_size_comp_prefix_low(index, tuple, n, Some(status), false, version);
    (extra, data + add)
}

/// Header and values of the REDUNDANT record a tuple becomes, and whether its offsets take one byte.
fn rec_get_converted_size_old(index: &dict_index_t, tuple: &dtuple_t) -> (usize, usize, bool) {
    let data = tuple.data_size(false);
    let short = !tuple.has_ext() && data <= REC_1BYTE_OFFS_LIMIT;
    let version = tuple.info_bits & 3 == REC_STATUS_ORDINARY && is_store_version(index, tuple.n_fields());
    let n = tuple.n_fields();
    (
        REC_N_OLD_EXTRA_BYTES + if short { n } else { 2 * n } + version as usize,
        data,
        short,
    )
}

/// Size of the record that `tuple` becomes.
pub fn rec_get_converted_size(index: &dict_index_t, tuple: &dtuple_t) -> usize {
    if index.table.is_comp() {
        let (extra, data) = rec_get_converted_size_comp(index, tuple);
        return extra + data;
    }
    let (extra, data, _) = rec_get_converted_size_old(index, tuple);
    extra + data
}

/// `page_zip_rec_needs_ext` for an uncompressed page: the record is too long for a B-tree page.
pub fn page_rec_needs_ext(rec_size: usize, comp: bool) -> bool {
    rec_size >= REC_MAX_DATA_SIZE || rec_size >= page_get_free_space_of_empty(srv_page_size(), comp) / 2
}

/// Writes the record at the start of `buf`; returns its origin.
pub fn rec_convert_dtuple_to_rec(buf: &mut [u8], index: &dict_index_t, tuple: &dtuple_t) -> usize {
    if index.table.is_comp() {
        rec_convert_dtuple_to_rec_new(buf, index, tuple)
    } else {
        rec_convert_dtuple_to_rec_old(buf, index, tuple)
    }
}

/// The tuple's fields in the order in which a record has them. A dropped column is not in the tuple.
fn stored_order(index: &dict_index_t, n_fields: usize) -> impl Iterator<Item = usize> + '_ {
    let n = if index.row_versions {
        index.n_total_fields()
    } else {
        n_fields
    };
    (0..n).map(|i| index.get_logical_pos(i)).filter(move |&i| i < n_fields)
}

fn rec_convert_dtuple_to_rec_old(buf: &mut [u8], index: &dict_index_t, tuple: &dtuple_t) -> usize {
    let n_fields = tuple.n_fields();
    let (rec, _, short) = rec_get_converted_size_old(index, tuple);
    let version = tuple.info_bits & 3 == REC_STATUS_ORDINARY && is_store_version(index, n_fields);
    let extra = REC_N_OLD_EXTRA_BYTES + version as usize;
    buf[rec - REC_N_OLD_EXTRA_BYTES..rec].fill(0);
    rec_set_n_fields_old(buf, rec, n_fields);
    rec_set_info_bits(buf, rec, false, tuple.info_bits & REC_INFO_BITS_MASK);
    if version {
        buf[rec - extra] = index.table.current_row_version as u8;
    }
    set_info_flag(buf, rec, false, REC_INFO_VERSION_FLAG, version);
    buf[rec - REC_OLD_SHORT] |= short as u8;
    let is_leaf = tuple.info_bits & 3 == REC_STATUS_ORDINARY;
    let mut end = 0;
    let mut store = |k: usize, i: usize| {
        let f = &tuple.fields[i];
        let mut flags = 0;
        match tuple.value(f) {
            None => {
                let len = f.typ.get_fixed_size(false);
                buf[rec + end..rec + end + len].fill(0);
                end += len;
                flags = if short {
                    REC_1BYTE_SQL_NULL_MASK
                } else {
                    REC_2BYTE_SQL_NULL_MASK
                };
            }
            Some(v) => {
                buf[rec + end..rec + end + v.len()].copy_from_slice(v);
                end += v.len();
                if f.ext {
                    flags = REC_2BYTE_EXTERN_MASK;
                }
            }
        }
        if short {
            buf[rec - (extra + k + 1)] = (end | flags) as u8;
        } else {
            mach_write_to_2(buf, rec - (extra + 2 * k + 2), end | flags);
        }
    };
    if is_leaf {
        stored_order(index, n_fields).enumerate().for_each(|(k, i)| store(k, i));
    } else {
        (0..n_fields).for_each(|i| store(i, i));
    }
    rec
}

fn rec_convert_dtuple_to_rec_new(buf: &mut [u8], index: &dict_index_t, tuple: &dtuple_t) -> usize {
    let status = tuple.info_bits & REC_NEW_STATUS_MASK;
    let n_fields = tuple.n_fields();
    let (rec, _) = rec_get_converted_size_comp(index, tuple);
    let version = index.table.current_row_version;
    let mut nulls = rec - REC_N_NEW_EXTRA_BYTES;
    let mut flag = 0;
    let mut n_null = get_nullable_fields_for_rec(index, n_fields, version);
    let mut n_node_ptr_field = ULINT_UNDEFINED;
    // The page's own fields of the header are set when the record gets its place.
    buf[rec - REC_N_NEW_EXTRA_BYTES..rec].fill(0);
    if status == REC_STATUS_NODE_PTR {
        n_node_ptr_field = n_fields - 1;
        n_null = index.get_nullable_before_instant_add_drop();
    } else if status == REC_STATUS_ORDINARY && index.has_instant_cols_or_row_versions() {
        if is_store_version(index, n_fields) {
            nulls -= 1;
            buf[nulls] = version as u8;
            flag = REC_INFO_VERSION_FLAG;
        } else if index.is_tuple_instant_format(n_fields) {
            if n_fields <= REC_N_FIELDS_ONE_BYTE_MAX as usize {
                nulls -= 1;
                buf[nulls] = n_fields as u8;
            } else {
                buf[nulls - 1] = (n_fields >> 8) as u8 | REC_N_FIELDS_TWO_BYTES_FLAG;
                buf[nulls - 2] = n_fields as u8;
                nulls -= 2;
            }
            flag = REC_INFO_INSTANT_FLAG;
        }
    }
    if matches!(status, REC_STATUS_INFIMUM | REC_STATUS_SUPREMUM) {
        buf[rec..rec + 8].copy_from_slice(tuple.field(0).unwrap());
    } else {
        convert_fields_comp(buf, rec, nulls, n_null, index, tuple, n_node_ptr_field, false, version);
    }
    rec_set_info_and_status_bits(buf, rec, tuple.info_bits & (REC_INFO_BITS_MASK | REC_NEW_STATUS_MASK));
    set_info_flag(buf, rec, true, REC_INFO_INSTANT_FLAG | REC_INFO_VERSION_FLAG, false);
    set_info_flag(buf, rec, true, flag, true);
    rec
}

#[allow(clippy::too_many_arguments)]
fn convert_fields_comp(
    buf: &mut [u8],
    rec: usize,
    mut nulls: usize,
    n_null: usize,
    index: &dict_index_t,
    tuple: &dtuple_t,
    n_node_ptr_field: usize,
    var_fixed: bool,
    version: row_version_t,
) {
    let mut lens = nulls - UT_BITS_IN_BYTES(n_null);
    buf[lens..nulls].fill(0);
    let mut null_mask = 1u8;
    let mut end = rec;
    let mut store = |i: usize| {
        let f = &tuple.fields[i];
        let v = tuple.value(f);
        if i == n_node_ptr_field {
            buf[end..end + REC_NODE_PTR_SIZE].copy_from_slice(v.unwrap());
            return;
        }
        let field = index.get_field(i);
        if !field.col.is_visible_in_version(version) {
            return;
        }
        if f.typ.is_nullable() {
            if null_mask == 0 {
                nulls -= 1;
                null_mask = 1;
            }
            if v.is_none() {
                buf[nulls - 1] |= null_mask;
            }
            null_mask <<= 1;
        }
        let Some(v) = v else { return };
        let len = v.len();
        if field.fixed_len == 0 || var_fixed && field.col.typ.get_fixed_size(true) == 0 {
            if f.ext || len >= 128 && f.typ.is_big() {
                buf[lens - 1] = (len >> 8) as u8 | if f.ext { 0xC0 } else { 0x80 };
                buf[lens - 2] = len as u8;
                lens -= 2;
            } else {
                lens -= 1;
                buf[lens] = len as u8;
            }
        } else {
            debug_assert_eq!(len, field.fixed_len as usize);
        }
        buf[end..end + len].copy_from_slice(v);
        end += len;
    };
    if n_node_ptr_field == ULINT_UNDEFINED {
        stored_order(index, tuple.n_fields()).for_each(&mut store);
    } else {
        (0..tuple.n_fields()).for_each(&mut store);
    }
}

/// `rec_get_serialize_size`, `rec_serialize_dtuple`: the form of rows in sort files and in the log of an online ALTER
/// TABLE. Appends the record; returns its origin in `buf`.
pub fn rec_serialize_dtuple(
    buf: &mut Vec<u8>,
    index: &dict_index_t,
    tuple: &dtuple_t,
    version: row_version_t,
) -> usize {
    let n = tuple.n_fields();
    let comp = index.table.is_comp();
    let (extra, data) = rec_get_converted_size_comp_prefix_low(index, tuple, n, None, true, version);
    let instant = if comp || !index.has_instant_cols_or_row_versions() {
        0
    } else {
        1 + is_valid_row_version(version) as usize
    };
    let start = buf.len();
    let rec = start + extra + instant;
    buf.resize(rec + data, 0);
    if instant > 0 && is_valid_row_version(version) {
        buf[rec - 1] |= REC_INFO_VERSION_FLAG;
        buf[rec - 2] = version as u8;
    }
    let n_null = get_nullable_fields_for_rec(index, n, version);
    let v = if is_valid_row_version(version) { version } else { 0 };
    convert_fields_comp(buf, rec, rec - instant, n_null, index, tuple, ULINT_UNDEFINED, !comp, v);
    rec
}

/// `rec_deserialize_init_offsets`
pub fn rec_deserialize_init_offsets(p: &[u8], rec: usize, index: &dict_index_t, offsets: &mut Offsets) {
    let base = offsets.init(index.n_total_fields());
    rec_init_offsets_comp_ordinary(p, rec, true, index, base);
}

/// Copies the first `n_fields` fields into the tuple.
pub fn rec_copy_prefix_to_dtuple(tuple: &mut dtuple_t, p: &[u8], rec: usize, index: &dict_index_t, n_fields: usize) {
    let mut offsets = Offsets::new();
    // With row versions the first fields of the index need not be the first ones of the record.
    let n = if index.row_versions { ULINT_UNDEFINED } else { n_fields };
    rec_get_offsets(p, rec, index, &mut offsets, n);
    tuple.info_bits = rec_get_info_bits(p, rec, index.table.is_comp());
    for i in 0..n_fields {
        tuple.set_field(i, rec_get_nth_field(p, rec, &offsets, index, i));
    }
}

/// `rec_copy`: header and values as one piece; the origin is at `offsets.extra_size()`.
pub fn rec_copy(p: &[u8], rec: usize, offsets: &Offsets) -> Vec<u8> {
    p[rec - offsets.extra_size()..rec + offsets.data_size()].to_vec()
}

/// `rec_validate`: whether the lengths add up. For damaged pages, so it must not run past the page.
pub fn rec_validate(rec: usize, offsets: &Offsets, page_len: usize) -> bool {
    let mut last = 0;
    for &e in &offsets.base()[1..] {
        let end = e & REC_OFFS_MASK;
        if end < last || end as usize >= page_len {
            return false;
        }
        last = end;
    }
    rec >= offsets.extra_size() && rec + offsets.data_size() <= page_len
}

pub fn rec_get_trx_id(p: &[u8], rec: usize, index: &dict_index_t) -> trx_id_t {
    let mut offsets = Offsets::new();
    rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
    let n = index.get_sys_col_pos(DATA_TRX_ID).unwrap();
    mach_read_from_6(rec_get_nth_field(p, rec, &offsets, index, n).unwrap(), 0)
}
