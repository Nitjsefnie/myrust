// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sort_param.h, sql/cmp_varlen_keys.h, sql/filesort.cc.

//! The records that are sorted. A record is a key and what it brings along: the columns of the row (addon fields), or the positions of the rows.
//!
//! ```text
//! |<key a><key b>...|                 (<null row flag>|<position>) * tables
//! |<key a><key b>...|                 |<null bits>|<field a><field b>...|
//! |<key a><key b>...|                 |<length>|<null bits>|<field a><field b>...|      packed
//! |<keylen>|<key a><key b>...<hash>|  the same three
//! ```
//!
//! Keys of a fixed length are compared as bytes. A key with a part of variable length has its length in front (4 bytes) and is compared part
//! by part; such a part is `|<null byte>|<length>|<sort key>|`. A null byte is 0 for NULL, 0xff for NULL where the order descends, else 1. All
//! lengths count themselves, but for that of the packed fields.

use errors::Arg;
use handler::*;
use mysys::MyDecimal;
use mysys::decimal::E_DEC_FATAL_ERROR;
use mysys::my_decimal::{my_decimal_get_binary_size, my_decimal2binary};
use session::{Reported, Thd};
use std::cmp::Ordering;
use strings::{CharsetInfo, MY_STRXFRM_PAD_TO_MAXLEN, Pad, SqlString, my_charset_bin};

/// `VARLEN_PREFIX`: bytes of the length of a part of a key.
pub const VARLEN_PREFIX: usize = 4;
/// `Sort_param::size_of_varlength_field`: bytes of the length of a whole key.
const SIZE_OF_VARLENGTH_FIELD: usize = 4;
/// `Addon_fields::size_of_length_field`
pub const SIZE_OF_LENGTH_FIELD: usize = 4;
/// A length without a limit.
pub const INFINITE: u32 = u32::MAX;

pub(crate) fn length_at(p: &[u8]) -> usize {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]]) as usize
}

/// `Addon_fields_status`: why the columns are not sorted with the keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AddonFieldsStatus {
    #[default]
    UnknownStatus,
    UsingAddonFields,
    FulltextSearched,
    KeepRowid,
    RowNotPackable,
    RowContainsBlob,
    SkipHeuristic,
    UsingPriorityQueue,
}

impl AddonFieldsStatus {
    /// `addon_fields_text`: for the optimizer trace.
    pub fn text(self) -> &'static str {
        match self {
            AddonFieldsStatus::UnknownStatus => "unknown",
            AddonFieldsStatus::UsingAddonFields => "using_addon_fields",
            AddonFieldsStatus::FulltextSearched => "fulltext_searched",
            AddonFieldsStatus::KeepRowid => "keep_rowid",
            AddonFieldsStatus::RowNotPackable => "row_not_packable",
            AddonFieldsStatus::RowContainsBlob => "row_contains_blob",
            AddonFieldsStatus::SkipHeuristic => "skip_heuristic",
            AddonFieldsStatus::UsingPriorityQueue => "using_priority_queue",
        }
    }
}

/// `st_sort_field`: one item of ORDER BY. The first members say what the item is, `set_length` makes the others.
#[derive(Clone, Debug)]
pub struct SortField {
    /// `item->result_type()`; Int for a column of ENUM or SET and for everything temporal.
    pub result_type: ItemResult,
    /// `item->data_type()`
    pub field_type: FieldType,
    pub max_length: u32,
    pub decimals: u8,
    pub is_unsigned: bool,
    pub charset: &'static CharsetInfo,
    /// `item->max_char_length()`
    pub max_char_length: u32,
    pub maybe_null: bool,
    pub reverse: bool,
    /// Of the key; may be `INFINITE`.
    pub length: u32,
    /// The key has as many bytes as the value needs.
    pub is_varlen: bool,
}

impl Default for SortField {
    fn default() -> SortField {
        SortField {
            result_type: ItemResult::Int,
            field_type: FieldType::Longlong,
            max_length: 0,
            decimals: 0,
            is_unsigned: false,
            charset: my_charset_bin,
            max_char_length: 0,
            maybe_null: false,
            reverse: false,
            length: 0,
            is_varlen: false,
        }
    }
}

impl SortField {
    fn set_length(&mut self, max_sort_length: u32) {
        self.is_varlen = self.field_type == FieldType::Json;
        self.length = match self.result_type {
            ItemResult::String => {
                let cs = self.charset;
                self.is_varlen |= cs.pad_attribute == Pad::NoPad;
                // Of more than 10 MiB the length would overflow.
                let length = match self.max_length {
                    n if n < 10 << 20 => cs.strnxfrmlen(n as usize) as u32,
                    _ => INFINITE,
                };
                // Padded text of any length would need a key of any length: only its start counts.
                if self.is_varlen {
                    length
                } else {
                    length.min(max_sort_length)
                }
            }
            ItemResult::Decimal => {
                let precision = self.max_length - u32::from(self.decimals > 0);
                my_decimal_get_binary_size(precision, self.decimals.into()) as u32
            }
            _ => 8,
        };
        if self.is_varlen {
            self.length = self.length.saturating_add(VARLEN_PREFIX as u32);
        }
    }
}

/// `sortlength`: the length of each part of the key, and of all together. `max_sort_length` is the variable.
pub fn sortlength(sortorder: &mut [SortField], max_sort_length: u64) -> u32 {
    // `strnxfrm` wants an even number.
    let max_sort_length = (max_sort_length as u32 + 1) & !1;
    let mut total = 0_u32;
    for field in sortorder {
        field.set_length(max_sort_length);
        total = total
            .saturating_add(u32::from(field.maybe_null))
            .saturating_add(field.length);
    }
    total
}

/// What an item of ORDER BY is in the current row; a text stands in the buffer that was given for it.
#[derive(Clone, Copy, Debug)]
pub enum SortValue {
    Null,
    /// `int_sort_key()`: a number, or a date or time as `val_date_temporal` and the like pack it.
    Int(i64),
    Real(f64),
    Decimal(MyDecimal),
    Str,
}

/// The tables whose rows are sorted, by their number in `Filesort::tables`.
pub trait SortTables {
    fn table_count(&self) -> usize;
    fn table(&self, number: usize) -> &Table;
    fn table_mut(&mut self, number: usize) -> &mut Table;
}

/// Where the rows come from that are sorted: the tables with their current row, and the items of ORDER BY.
pub trait SortSource: SortTables {
    fn thd(&mut self) -> &mut Thd;
    /// `source_iterator->Read()`: `false` after the last row. Where `Filesort::using_addon_fields` is false it also calls `position` of the tables that
    /// it is to do that for.
    fn read(&mut self) -> Result<bool, Reported>;
    /// The value of item `number` of ORDER BY in the type that its `SortField` says.
    fn value(&mut self, number: usize, field: &SortField, text: &mut SqlString) -> Result<SortValue, Reported>;
    /// `make_json_sort_key`: writes the key of a JSON value into `to` and mixes it into the hash number; `None` is NULL.
    fn json_sort_key(&mut self, _number: usize, _to: &mut [u8], _hash: &mut u64) -> Result<Option<usize>, Reported> {
        todo!("sql/filesort.cc: make_json_sort_key")
    }
}

/// `Sort_addon_field`: a column that is sorted with the key.
#[derive(Clone, Copy, Debug)]
pub struct SortAddonField {
    pub table: usize,
    pub field: u16,
    /// Its NULL bit, counted from the null bytes; `null_bit` is 0 if it has none.
    pub null_offset: u32,
    pub null_bit: u8,
    pub max_length: u32,
}

/// `Addon_fields`
#[derive(Clone, Debug, Default)]
pub struct AddonFields {
    pub fields: Vec<SortAddonField>,
    /// Each takes as many bytes as it needs, and the length of all is in front.
    pub using_packed_addons: bool,
    null_bytes: usize,
}

impl AddonFields {
    fn skip_bytes(&self) -> usize {
        if self.using_packed_addons {
            SIZE_OF_LENGTH_FIELD
        } else {
            0
        }
    }

    fn first_addon_offset(&self) -> usize {
        self.skip_bytes() + self.null_bytes
    }

    /// `Filesort_info::unpack_addon_fields`: brings a row back into the records of the tables.
    pub fn unpack(&self, thd: &mut Thd, tables: &mut impl SortTables, buff: &[u8]) {
        let nulls = &buff[self.skip_bytes()..];
        let mut table_idx = 0;
        for i in 0..tables.table_count() {
            let table = tables.table_mut(i);
            if table.nullable {
                if nulls[table_idx / 8] & 1 << (table_idx & 7) != 0 {
                    table.set_null_row();
                } else {
                    table.reset_null_row();
                }
                table_idx += 1;
            }
        }
        let mut next = self.first_addon_offset();
        for addon in &self.fields {
            let table = tables.table_mut(addon.table);
            let share = table.share.clone();
            let field = &share.fields[addon.field as usize];
            let mut length = 0;
            if addon.null_bit != 0 && nulls[addon.null_offset as usize] & addon.null_bit != 0 {
                field.set_null(thd, &mut table.record[0]);
            } else if !table.null_row {
                field.set_notnull(&mut table.record[0]);
                length = field.unpack(thd, &mut table.record[0], &buff[next..], 0);
            }
            next += if self.using_packed_addons {
                length
            } else {
                addon.max_length as usize
            };
        }
    }
}

/// `SortWillBeOnRowId`, but for tables with a full text search: a column that is read may be very long.
pub fn sort_will_be_on_row_id(table: &Table) -> bool {
    let read = table.read_set_internal.iter().map(|i| &table.share.fields[i as usize]);
    // Small are TINYBLOB and BLOB by their type, and most JSON and geometries by what they hold.
    read.into_iter()
        .any(|field| field.field_type() == FieldType::Blob && field.max_packed_col_length() > 70000)
}

/// `Sort_param`
#[derive(Debug, Default)]
pub struct SortParam {
    /// `m_fixed_rec_length`, `m_fixed_sort_length`: the longest record, and the longest key in it.
    max_record_length: u32,
    max_compare_length: u32,
    /// Bytes of all positions.
    pub sum_ref_length: u32,
    addon_length: u32,
    /// The longest part behind the key.
    pub fixed_res_length: u32,
    pub max_rows_per_buffer: u32,
    /// LIMIT; `HA_POS_ERROR` if there is none.
    pub max_rows: u64,
    /// JSON values that are cut are told apart by a hash number.
    use_hash: bool,
    pub remove_duplicates: bool,
    pub sortorder: Vec<SortField>,
    pub addon_fields: Option<AddonFields>,
    pub using_pq: bool,
    pub addon_fields_status: AddonFieldsStatus,
    /// How many bytes at most packing can save.
    packable_length: u32,
    using_varlen_keys: bool,
    tmp_buffer: SqlString,
}

/// The key of a part might not fit.
struct Overflow;

impl SortParam {
    /// `decide_addon_fields`: whether the columns go with the key. `fulltext_searched`: one of the tables is read by MATCH, which works on its current
    /// row; `force_sort_rowids`: the caller needs the row itself.
    pub fn decide_addon_fields(&mut self, tables: &impl SortTables, fulltext_searched: bool, force_sort_rowids: bool) {
        if self.addon_fields_status != AddonFieldsStatus::UnknownStatus {
            return;
        }
        if fulltext_searched {
            self.addon_fields_status = AddonFieldsStatus::FulltextSearched;
        } else if force_sort_rowids {
            self.addon_fields_status = AddonFieldsStatus::KeepRowid;
        } else {
            self.make_addon_fields(tables);
        }
    }

    /// `clear_addon_fields`: the decision is made again.
    pub fn clear_addon_fields(&mut self) {
        self.addon_fields_status = AddonFieldsStatus::UnknownStatus;
        self.addon_fields = None;
    }

    pub fn using_addon_fields(&self) -> bool {
        self.addon_fields.is_some()
    }

    pub fn using_packed_addons(&self) -> bool {
        self.addon_fields.as_ref().is_some_and(|a| a.using_packed_addons)
    }

    pub fn using_varlen_keys(&self) -> bool {
        self.using_varlen_keys
    }

    pub fn max_record_length(&self) -> u32 {
        self.max_record_length
    }

    pub fn max_compare_length(&self) -> u32 {
        self.max_compare_length
    }

    /// `Filesort::get_addon_fields`: the columns that are read, one behind the other.
    fn make_addon_fields(&mut self, tables: &impl SortTables) {
        let all = || (0..tables.table_count()).map(|i| (i, tables.table(i)));
        if all().any(|(_, table)| sort_will_be_on_row_id(table)) {
            self.addon_fields_status = AddonFieldsStatus::RowContainsBlob;
            return;
        }
        let (mut fields, mut total, mut packable) = (Vec::new(), 0_u32, 0_u32);
        // The bits of the tables come first.
        let mut null_bits = all().filter(|(_, table)| table.nullable).count() as u32;
        for (table_number, table) in all() {
            for i in table.read_set_internal.iter() {
                let field = &table.share.fields[i as usize];
                let max_length = field.max_packed_col_length();
                total = total.saturating_add(max_length);
                let text = matches!(
                    field.field_type(),
                    FieldType::String | FieldType::Varchar | FieldType::VarString
                );
                if field.is_nullable() || text || field.is_blob() {
                    packable = packable.saturating_add(max_length);
                }
                let nullable = field.is_nullable();
                fields.push(SortAddonField {
                    table: table_number,
                    field: i as u16,
                    null_offset: if nullable { null_bits / 8 } else { 0 },
                    null_bit: if nullable { 1 << (null_bits & 7) } else { 0 },
                    max_length,
                });
                null_bits += u32::from(nullable);
            }
        }
        if fields.is_empty() && null_bits == 0 {
            return;
        }
        let null_bytes = null_bits.div_ceil(8);
        (self.addon_length, self.packable_length) = (total.saturating_add(null_bytes), packable);
        self.addon_fields = Some(AddonFields {
            fields,
            using_packed_addons: false,
            null_bytes: null_bytes as usize,
        });
        self.addon_fields_status = AddonFieldsStatus::UsingAddonFields;
    }

    /// `init_for_filesort`, after `decide_addon_fields`. The tables are open by now, so that the length of their positions is known.
    pub fn init_for_filesort(
        &mut self,
        tables: &impl SortTables,
        max_sort_length: u64,
        max_rows: u64,
        remove_duplicates: bool,
    ) {
        self.remove_duplicates = remove_duplicates;
        self.max_rows = max_rows;
        self.max_compare_length = sortlength(&mut self.sortorder, max_sort_length);
        let ref_length = |i| {
            let table = tables.table(i);
            table.file.ref_length() + u32::from(table.nullable)
        };
        self.sum_ref_length = (0..tables.table_count()).map(ref_length).sum();
        if self.using_addon_fields() {
            self.fixed_res_length = self.addon_length;
        } else {
            self.fixed_res_length = self.sum_ref_length;
            // The position counts as one more part of the key.
            self.lengthen_key(self.sum_ref_length);
        }
        self.using_varlen_keys = self.sortorder.iter().any(|f| f.is_varlen);
        if self.using_varlen_keys {
            self.lengthen_key(SIZE_OF_VARLENGTH_FIELD as u32);
        }
        self.use_hash = self.sortorder.iter().any(|f| f.field_type == FieldType::Json);
        if self.use_hash {
            self.lengthen_key(8);
        }
        self.max_record_length = self.max_compare_length.saturating_add(self.addon_length);
    }

    fn lengthen_key(&mut self, n: u32) {
        self.max_compare_length = self.max_compare_length.saturating_add(n);
    }

    /// `try_to_pack_addons`: unless it can save less than ten bytes. They stay packed when a subquery sorts again.
    pub fn try_to_pack_addons(&mut self) {
        let Some(addon_fields) = self.addon_fields.as_mut().filter(|a| !a.using_packed_addons) else {
            return;
        };
        let size = SIZE_OF_LENGTH_FIELD as u32;
        if self.packable_length < 10 + size {
            self.addon_fields_status = AddonFieldsStatus::SkipHeuristic;
            return;
        }
        addon_fields.using_packed_addons = true;
        for length in [
            &mut self.addon_length,
            &mut self.fixed_res_length,
            &mut self.max_record_length,
        ] {
            *length = length.saturating_add(size);
        }
    }

    /// Bytes of a key without a length that are compared: the position, which is no part of the order, is left out.
    pub(crate) fn fixed_key_length(&self) -> usize {
        let positions = if self.using_addon_fields() {
            0
        } else {
            self.sum_ref_length
        };
        (self.max_compare_length - positions) as usize
    }

    /// `get_start_of_payload`
    #[inline]
    pub(crate) fn key_length(&self, record: &[u8]) -> usize {
        if self.using_varlen_keys {
            length_at(record)
        } else {
            self.fixed_key_length()
        }
    }

    /// `get_rec_and_res_len`: the length of a record, and of what is behind its key.
    #[inline]
    pub(crate) fn record_lengths(&self, record: &[u8]) -> (usize, usize) {
        let key = self.key_length(record);
        let rest = if self.using_packed_addons() {
            SIZE_OF_LENGTH_FIELD + length_at(&record[key..])
        } else {
            self.fixed_res_length as usize
        };
        (key + rest, rest)
    }

    /// Whether the key of `a` is less than that of `b`.
    #[inline]
    pub(crate) fn is_less(&self, a: &[u8], b: &[u8]) -> bool {
        if self.using_varlen_keys {
            return self.cmp_varlen_keys(a, b);
        }
        let length = self.fixed_key_length();
        a[..length] < b[..length]
    }

    /// `cmp_varlen_keys`: whether the key of `a` is less than that of `b`.
    fn cmp_varlen_keys(&self, a: &[u8], b: &[u8]) -> bool {
        let (mut a, mut b) = (&a[SIZE_OF_VARLENGTH_FIELD..], &b[SIZE_OF_VARLENGTH_FIELD..]);
        for field in &self.sortorder {
            let mut lengths = [field.length as usize; 2];
            if field.maybe_null {
                let (x, y) = (a[0], b[0]);
                (a, b) = (&a[1..], &b[1..]);
                if x != y {
                    return x < y;
                }
                if x == 0 || x == 0xff {
                    if !field.is_varlen {
                        (a, b) = (&a[lengths[0]..], &b[lengths[0]..]);
                    }
                    continue;
                }
            }
            if field.is_varlen {
                lengths = [length_at(a) - VARLEN_PREFIX, length_at(b) - VARLEN_PREFIX];
                (a, b) = (&a[VARLEN_PREFIX..], &b[VARLEN_PREFIX..]);
            }
            let common = lengths[0].min(lengths[1]);
            match a[..common].cmp(&b[..common]) {
                Ordering::Equal if lengths[0] == lengths[1] => {}
                Ordering::Equal if field.reverse => return lengths[1] < lengths[0],
                Ordering::Equal => return lengths[0] < lengths[1],
                order => return order == Ordering::Less,
            }
            (a, b) = (&a[lengths[0]..], &b[lengths[1]..]);
        }
        self.use_hash && a[..8] < b[..8]
    }

    /// `make_sortkey`: writes the record of the current row to `dst` and returns its length; `None` if it might not fit. `longest_addons` grows with
    /// the length of the addon fields.
    pub fn make_sortkey(
        &mut self,
        dst: &mut [u8],
        source: &mut impl SortSource,
        longest_addons: &mut usize,
    ) -> Result<Option<usize>, Reported> {
        let mut to = 0;
        if self.using_varlen_keys {
            to = SIZE_OF_VARLENGTH_FIELD;
        }
        let mut hash = 0;
        let mut text = std::mem::take(&mut self.tmp_buffer);
        for (i, field) in self.sortorder.iter().enumerate() {
            let rest = dst.get_mut(to..).unwrap_or_default();
            match make_part(rest, i, field, source, &mut text, &mut hash)? {
                Ok(length) => to += length,
                Err(Overflow) => {
                    self.tmp_buffer = text;
                    return Ok(None);
                }
            }
        }
        self.tmp_buffer = text;
        if self.use_hash {
            let Some(place) = dst.get_mut(to..to + 8) else {
                return Ok(None);
            };
            place.copy_from_slice(&hash.to_le_bytes());
            to += 8;
        }
        if self.using_varlen_keys {
            dst[..SIZE_OF_VARLENGTH_FIELD].copy_from_slice(&(to as u32).to_le_bytes());
        }
        let Some(rest) = dst.get_mut(to..) else {
            return Ok(None);
        };
        let length = match &self.addon_fields {
            Some(addon_fields) => {
                let length = addon_fields.pack(rest, source);
                *longest_addons = (*longest_addons).max(length.unwrap_or(0));
                length
            }
            None => pack_positions(rest, source, self.sum_ref_length as usize),
        };
        Ok(length.map(|length| to + length))
    }
}

impl AddonFields {
    /// Writes the columns of the current row, packed or each with its greatest length.
    fn pack(&self, to: &mut [u8], tables: &impl SortTables) -> Option<usize> {
        let mut at = self.first_addon_offset();
        let skip = self.skip_bytes();
        to.get_mut(..at)?.fill(0);
        let mut table_idx = 0;
        for i in 0..tables.table_count() {
            let table = tables.table(i);
            if table.nullable {
                if table.null_row {
                    to[skip + table_idx / 8] |= 1 << (table_idx & 7);
                }
                table_idx += 1;
            }
        }
        for addon in &self.fields {
            let table = tables.table(addon.table);
            let field = &table.share.fields[addon.field as usize];
            let max_length = addon.max_length as usize;
            if !self.using_packed_addons && to.len() - at < max_length {
                return None;
            }
            let mut length = 0;
            if table.null_row {
            } else if addon.null_bit != 0 && field.is_null(&table.record[0]) {
                to[skip + addon.null_offset as usize] |= addon.null_bit;
            } else {
                length = field.pack_into(&table.record[0], &mut to[at..]);
                // A field that fills the place to its end may have been cut.
                if self.using_packed_addons && at + length >= to.len() {
                    return None;
                }
            }
            at += if self.using_packed_addons { length } else { max_length };
        }
        if self.using_packed_addons {
            let length = (at - SIZE_OF_LENGTH_FIELD) as u32;
            to[..SIZE_OF_LENGTH_FIELD].copy_from_slice(&length.to_le_bytes());
        }
        Some(at)
    }
}

/// The positions of the rows, for tables that an outer join may leave without one with a byte that tells so.
fn pack_positions(to: &mut [u8], tables: &impl SortTables, sum_ref_length: usize) -> Option<usize> {
    let mut to = to.get_mut(..sum_ref_length)?;
    for i in 0..tables.table_count() {
        let table = tables.table(i);
        if table.nullable {
            to[0] = table.null_row.into();
            to = &mut to[1..];
        }
        let (place, rest) = to.split_at_mut(table.file.ref_length() as usize);
        if table.nullable && table.null_row {
            place.fill(0);
        } else {
            place.copy_from_slice(&table.position);
        }
        to = rest;
    }
    Some(sum_ref_length)
}

/// `make_sortkey_from_item` and what `make_sortkey` does around it: the bytes of one item of ORDER BY.
fn make_part(
    to: &mut [u8],
    number: usize,
    field: &SortField,
    source: &mut impl SortSource,
    text: &mut SqlString,
    hash: &mut u64,
) -> Result<Result<usize, Overflow>, Reported> {
    let null_byte = usize::from(field.maybe_null);
    let prefix = if field.is_varlen { VARLEN_PREFIX } else { 0 };
    let least = null_byte + prefix + if field.is_varlen { 0 } else { field.length as usize };
    if to.len() < least.max(1) {
        return Ok(Err(Overflow));
    }
    let (head, body) = to.split_at_mut(null_byte + prefix);
    let written = if field.field_type == FieldType::Json {
        source.json_sort_key(number, body, hash)?
    } else {
        let value = source.value(number, field, text)?;
        match write_value(source.thd(), value, body, field, text) {
            Ok(written) => written,
            Err(overflow) => return Ok(Err(overflow)),
        }
    };
    if null_byte > 0 {
        head[0] = match written {
            Some(_) => 1,
            None if field.reverse => 0xff,
            None => 0,
        };
    }
    let Some(length) = written else {
        if field.is_varlen {
            return Ok(Ok(null_byte));
        }
        let fill = if field.reverse { 0xff } else { 0 };
        body[..field.length as usize].fill(fill);
        return Ok(Ok(null_byte + field.length as usize));
    };
    if field.is_varlen {
        head[null_byte..].copy_from_slice(&((length + VARLEN_PREFIX) as u32).to_le_bytes());
    }
    if field.reverse {
        body[..length].iter_mut().for_each(|b| *b = !*b);
    }
    Ok(Ok(null_byte + prefix + length))
}

/// The bytes that compare as the value does; `None` is NULL.
fn write_value(
    thd: &mut Thd,
    value: SortValue,
    to: &mut [u8],
    field: &SortField,
    text: &SqlString,
) -> Result<Option<usize>, Overflow> {
    let length = field.length as usize;
    match value {
        SortValue::Null => return Ok(None),
        SortValue::Int(nr) => {
            let sign = if field.is_unsigned { 0 } else { 1 << 63 };
            to[..8].copy_from_slice(&(nr as u64 ^ sign).to_be_bytes());
        }
        SortValue::Real(nr) => to[..8].copy_from_slice(&change_double_for_sort(nr)),
        SortValue::Decimal(nr) => {
            let precision = field.max_length as i32 - i32::from(field.decimals > 0);
            my_decimal2binary(
                thd,
                E_DEC_FATAL_ERROR,
                &nr,
                &mut to[..length],
                precision,
                field.decimals.into(),
            );
        }
        SortValue::Str if field.is_varlen => {
            let most = to.len() & !1;
            let cs = field.charset;
            let n = cs.strnxfrm(&mut to[..most], field.max_char_length, text.as_bytes(), 0);
            // It fitted exactly, or was cut.
            return if n == most { Err(Overflow) } else { Ok(Some(n)) };
        }
        SortValue::Str => {
            let (cs, flags) = (field.charset, MY_STRXFRM_PAD_TO_MAXLEN);
            cs.strnxfrm(&mut to[..length], field.max_char_length, text.as_bytes(), flags);
        }
    }
    Ok(Some(length))
}

/// `ER_OUT_OF_SORTMEMORY`, also to the error log.
pub(crate) fn out_of_sort_memory(thd: &mut Thd) -> Reported {
    error_log::log_err!(error_log::ERROR_LEVEL, errors::ER_SERVER_OUT_OF_SORTMEMORY);
    let none: [Arg; 0] = [];
    thd.my_error(errors::ER_OUT_OF_SORTMEMORY, &none)
}
