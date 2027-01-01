// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/key.h, sql/key.cc, include/my_base.h, sql/table.cc (KEY_PART_INFO::init_from_field).

//! Keys: what a table has them for, their values as a search takes them, and how they compare.
//!
//! A key value is the parts one after the other: a byte that is 1 for NULL if the column can be NULL, two bytes of length for text of variable
//! length and blobs, then `KeyPart::length` bytes.

use crate::field_str::varstring_at;
use crate::*;
use session::sql_time::ErrConvString;
use session::{SqlMode, Thd};
use std::cmp::Ordering;
use strings::*;

/// `MAX_KEY`: also the number that says "no key".
pub const MAX_KEY: u32 = 64;
pub const MAX_REF_PARTS: u32 = 16;
/// `MAX_KEY_LENGTH`
pub const MAX_KEY_LENGTH: u32 = 3072;

pub const HA_NOSAME: u32 = 1;
pub const HA_PACK_KEY: u32 = 2;
pub const HA_SPACE_PACK_USED: u32 = 4;
pub const HA_VAR_LENGTH_KEY: u32 = 8;
pub const HA_AUTO_KEY: u32 = 16;
pub const HA_BINARY_PACK_KEY: u32 = 32;
pub const HA_NULL_PART_KEY: u32 = 64;
pub const HA_FULLTEXT: u32 = 128;
pub const HA_UNIQUE_CHECK: u32 = 256;
pub const HA_SORT_ALLOWS_SAME: u32 = 512;
pub const HA_SPATIAL: u32 = 1024;
pub const HA_NULL_ARE_EQUAL: u32 = 2048;
pub const HA_GENERATED_KEY: u32 = 8192;
pub const HA_USES_COMMENT: u32 = 4096;
pub const HA_USES_PARSER: u32 = 16384;
pub const HA_USES_BLOCK_SIZE: u32 = 32768;
pub const HA_KEY_HAS_PART_KEY_SEG: u32 = 65536;
pub const HA_VIRTUAL_GEN_KEY: u32 = 1 << 18;
pub const HA_MULTI_VALUED_KEY: u32 = 1 << 19;
pub const HA_INDEX_USES_ENGINE_ATTRIBUTE: u32 = 1 << 20;
pub const HA_INDEX_USES_SECONDARY_ENGINE_ATTRIBUTE: u32 = 1 << 21;

/// `ha_key_alg`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum KeyAlgorithm {
    #[default]
    SeSpecific,
    Btree,
    Rtree,
    Hash,
    Fulltext,
}

/// `ha_rkey_function`: how `index_read` compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RkeyFunction {
    ReadKeyExact,
    ReadKeyOrNext,
    ReadKeyOrPrev,
    ReadAfterKey,
    ReadBeforeKey,
    ReadPrefix,
    ReadPrefixLast,
    ReadPrefixLastOrPrev,
    MbrContain,
    MbrIntersect,
    MbrWithin,
    MbrDisjoint,
    MbrEqual,
    NearestNeighbor,
}

/// `key_part_map`: which leading parts of a key a search gives.
pub type KeyPartMap = u64;

/// `KEY_PART_INFO`
#[derive(Clone, Debug)]
pub struct KeyPart {
    /// `field`, by its number in the table; `fieldnr` counts from 1.
    pub field_index: u16,
    /// The field as long as the part of it that the key has (`create_key_part_field_with_prefix_length`), if that is not all.
    pub prefix_field: Option<Box<Field>>,
    /// Where the field stands in the record.
    pub offset: u32,
    pub null_offset: u32,
    pub null_bit: u8,
    /// Bytes of the value without the NULL byte and the length bytes; a prefix is shorter than its field.
    pub length: u16,
    /// Bytes of this part in a key buffer: `length`, the NULL byte and the length bytes.
    pub store_length: u16,
    /// `HA_BLOB_PART`, `HA_VAR_LENGTH_PART`, `HA_PART_KEY_SEG`, `HA_REVERSE_SORT`, …
    pub key_part_flag: u16,
    /// `type`
    pub key_type: KeyType,
    /// Equal values have equal bytes.
    pub bin_cmp: bool,
}

pub const HA_PART_KEY_SEG: u16 = 4;
pub const HA_VAR_LENGTH_PART: u16 = 8;
pub const HA_BLOB_PART: u16 = 32;
pub const HA_REVERSE_SORT: u16 = 128;
pub const HA_END_SPACE_ARE_EQUAL: u16 = 512;
pub const HA_BIT_PART: u16 = 1024;
/// `HA_KEY_BLOB_LENGTH`: the length bytes of a variable part of a key.
pub const HA_KEY_BLOB_LENGTH: u16 = 2;
pub const HA_KEY_NULL_LENGTH: u16 = 1;

/// Whether the part has length bytes.
pub(crate) fn has_length_bytes(field: &Field) -> bool {
    matches!(field.field_type(), FieldType::Blob | FieldType::Geometry) || field.real_type() == FieldType::Varchar
}

impl KeyPart {
    /// `init_from_field`: all of a field.
    pub fn init_from_field(field: &Field) -> KeyPart {
        let length = field.key_length() as u16;
        let null = if field.is_nullable() { HA_KEY_NULL_LENGTH } else { 0 };
        let bytes = if has_length_bytes(field) { HA_KEY_BLOB_LENGTH } else { 0 };
        let key_type = field.key_type();
        let mut part = KeyPart {
            field_index: field.field_index,
            prefix_field: None,
            offset: field.offset,
            null_offset: field.null_offset,
            null_bit: field.null_bit,
            length,
            store_length: length + null + bytes,
            key_part_flag: 0,
            key_type,
            bin_cmp: !matches!(key_type, KeyType::Text | KeyType::Vartext1 | KeyType::Vartext2),
        };
        part.init_flags(field);
        part
    }

    pub(crate) fn init_flags(&mut self, field: &Field) {
        self.key_part_flag |= match field.field_type() {
            FieldType::Blob | FieldType::Geometry => HA_BLOB_PART,
            _ if field.real_type() == FieldType::Varchar => HA_VAR_LENGTH_PART,
            FieldType::Bit => HA_BIT_PART,
            _ => 0,
        };
    }

    /// `KEY_PART_INFO::field` of an opened table; `fields` are those of the table.
    #[inline]
    pub fn field<'a>(&'a self, fields: &'a [Field]) -> &'a Field {
        match &self.prefix_field {
            Some(field) => field,
            None => &fields[self.field_index as usize],
        }
    }

    pub fn is_reverse(&self) -> bool {
        self.key_part_flag & HA_REVERSE_SORT != 0
    }

    fn is_var_len(&self) -> bool {
        self.key_part_flag & (HA_BLOB_PART | HA_VAR_LENGTH_PART) != 0
    }

    /// Whether the column is NULL in a row; `false` for a column that cannot be.
    #[inline]
    pub fn is_null_in(&self, row: &Record) -> bool {
        self.null_bit != 0 && row.buf[self.null_offset as usize] & self.null_bit != 0
    }
}

/// `KEY`. How many rows have one value is a number of the engine: `HaStatistics::rec_per_key`.
#[derive(Clone, Debug, Default)]
pub struct Key {
    pub name: String,
    pub flags: u32,
    /// `flags`, and `HA_NOSAME` too if the primary key behind it makes it unique.
    pub actual_flags: u32,
    /// The parts the user named, then those of the primary key that the engine adds: `actual_key_parts` of them.
    pub key_part: Vec<KeyPart>,
    pub user_defined_key_parts: u16,
    /// How many of the first parts give rows in order.
    pub usable_key_parts: u16,
    /// Of the parts the user named.
    pub key_length: u32,
    pub algorithm: KeyAlgorithm,
    pub is_algorithm_explicit: bool,
    pub is_visible: bool,
    pub block_size: u32,
    pub parser_name: Option<String>,
    pub comment: Vec<u8>,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
}

impl Key {
    pub fn is_unique(&self) -> bool {
        self.flags & HA_NOSAME != 0
    }

    pub fn actual_key_parts(&self) -> usize {
        self.key_part.len()
    }

    pub fn user_parts(&self) -> &[KeyPart] {
        &self.key_part[..self.user_defined_key_parts as usize]
    }

    /// `is_functional_index`
    pub fn is_functional_index(&self, fields: &[Field]) -> bool {
        self.key_part
            .iter()
            .any(|p| p.field(fields).is_field_for_functional_index())
    }

    /// `calculate_key_len`: the bytes of the parts in `keypart_map`.
    pub fn calculate_key_len(&self, keypart_map: KeyPartMap) -> usize {
        let parts = (KeyPartMap::BITS - keypart_map.leading_zeros()) as usize;
        self.key_part.iter().take(parts).map(|p| p.store_length as usize).sum()
    }

    /// A search with the parts in `keypart_map`, whose values are at the start of `key`.
    pub fn range<'a>(&self, key: &'a [u8], keypart_map: KeyPartMap, flag: RkeyFunction) -> KeyRange<'a> {
        KeyRange {
            key: &key[..self.calculate_key_len(keypart_map)],
            keypart_map,
            flag,
        }
    }
}

/// `make_keypart_map`: the parts from the first to number `n`, from 0.
pub fn make_keypart_map(n: u32) -> KeyPartMap {
    make_prev_keypart_map(n + 1)
}

/// `make_prev_keypart_map`: the first `n` parts.
pub fn make_prev_keypart_map(n: u32) -> KeyPartMap {
    1_u64.checked_shl(n).map_or(!0, |bit| bit - 1)
}

/// `key_range`: a search key in the format of `key_copy`, no longer than the parts it gives.
#[derive(Clone, Copy, Debug)]
pub struct KeyRange<'a> {
    pub key: &'a [u8],
    pub keypart_map: KeyPartMap,
    pub flag: RkeyFunction,
}

/// `find_ref_key`: the first key that begins with the field, or else has it: its number, the length of the parts before it and their number.
pub fn find_ref_key(keys: &[Key], field: &Field) -> Option<(u32, u32, u32)> {
    if let Some(i) = keys.iter().position(|key| key.key_part[0].offset == field.offset) {
        return Some((i as u32, 0, 0));
    }
    keys.iter().enumerate().find_map(|(i, key)| {
        let part = key.user_parts().iter().position(|p| p.offset == field.offset)?;
        let length = key.key_part[..part].iter().map(|p| p.store_length as u32).sum();
        Some((i as u32, length, part as u32))
    })
}

/// `key_copy`: the value of a key in a row, `key_length` bytes of it, or all with 0.
pub fn key_copy(to: &mut [u8], row: &Record, fields: &[Field], key: &Key, key_length: u32) {
    let mut left = if key_length == 0 { key.key_length } else { key_length } as usize;
    let mut at = 0;
    for part in &key.key_part {
        if left == 0 {
            break;
        }
        if part.null_bit != 0 {
            to[at] = part.is_null_in(row).into();
            at += 1;
            left -= 1;
        }
        let field = part.field(fields);
        if part.is_var_len() {
            left -= HA_KEY_BLOB_LENGTH as usize;
            let length = left.min(part.length.into());
            field.get_key_image(row, &mut to[at..], length);
            at += HA_KEY_BLOB_LENGTH as usize + length;
            left -= length;
        } else {
            let length = left.min(part.length.into());
            let bytes = field.get_key_image(row, &mut to[at..], length);
            if bytes < length {
                field.charset.fill(&mut to[at + bytes..at + length], b' '.into());
            }
            at += length;
            left -= length;
        }
    }
}

/// `is_any_key_fld_value_null`
pub fn is_any_key_fld_value_null(row: &Record, key: &Key) -> bool {
    key.user_parts().iter().any(|part| part.is_null_in(row))
}

/// `key_restore`: puts the value of a key into a row.
pub fn key_restore(thd: &mut Thd, to: &mut Record, from_key: &[u8], fields: &[Field], key: &Key, key_length: u32) {
    let mut left = if key_length == 0 { key.key_length } else { key_length } as usize;
    let mut from = from_key;
    for part in &key.key_part {
        if left == 0 {
            break;
        }
        if part.null_bit != 0 {
            let null = &mut to.buf[part.null_offset as usize];
            if from[0] != 0 {
                *null |= part.null_bit;
            } else {
                *null &= !part.null_bit;
            }
            from = &from[1..];
            left -= 1;
        }
        let field = part.field(fields);
        let mut odd_bits = 0;
        if let FieldKind::Bit { bit_len: 1.., .. } = field.kind {
            field.bit_set_odd_bits(to, from[part.length as usize - field.pack_length_in_rec() as usize - 1]);
            odd_bits = 1;
        }
        let length;
        if part.key_part_flag & HA_BLOB_PART != 0 {
            field.set_blob_data(to, varstring_at(from, 2));
            left -= HA_KEY_BLOB_LENGTH as usize;
            from = &from[HA_KEY_BLOB_LENGTH as usize..];
            length = part.length as usize;
        } else if part.key_part_flag & HA_VAR_LENGTH_PART != 0 {
            left -= HA_KEY_BLOB_LENGTH as usize;
            length = left.min(part.length.into());
            field.set_key_image(thd, to, from, length);
            from = &from[HA_KEY_BLOB_LENGTH as usize..];
        } else {
            length = left.min(part.length.into());
            let at = part.offset as usize;
            to.buf[at..at + length - odd_bits].copy_from_slice(&from[odd_bits..length]);
        }
        from = &from[length.min(from.len())..];
        left -= length;
    }
}

/// `key_cmp_if_same`: whether the row has another value than `key`.
pub fn key_cmp_if_same(sql_mode: SqlMode, row: &Record, fields: &[Field], index: &Key, mut key: &[u8]) -> bool {
    let multi_valued = index.flags & HA_MULTI_VALUED_KEY != 0;
    for part in &index.key_part {
        if key.is_empty() {
            break;
        }
        let mut value = &key[..key.len().min(part.store_length.into())];
        key = &key[value.len()..];
        if part.null_bit != 0 {
            let is_null = part.is_null_in(row);
            if value[0] != is_null as u8 {
                return true;
            }
            if is_null {
                continue;
            }
            value = &value[1..];
        }
        let bytes = part.bin_cmp && !multi_valued && !part.is_var_len() && part.key_part_flag & HA_BIT_PART == 0;
        let at = part.offset as usize;
        if if bytes {
            *value != row.buf[at..at + value.len()]
        } else {
            let field = part.field(fields);
            field.key_cmp(sql_mode, row, value, part.length.into()) != Ordering::Equal
        } {
            return true;
        }
    }
    false
}

/// `field_unpack`: the value of a field for a message, `max_length` bytes of it, or all with 0.
pub fn field_unpack(
    thd: &mut Thd,
    to: &mut Vec<u8>,
    field: &Field,
    row: &Record,
    mut max_length: usize,
    prefix_key: bool,
) {
    let pack_length = field.pack_length() as usize;
    if max_length == 0 {
        max_length = pack_length;
    }
    if field.is_null(row) {
        return to.extend(b"NULL");
    }
    let mut buf = SqlString::default();
    let mut value = field.val_str(thd, row, &mut buf).unwrap_or_default();
    let cs = field.charset;
    if field.is_binary() && field.field_type() == FieldType::String && !value.is_empty() {
        // The zeros at the end of a BINARY, but for the first byte.
        let end = value.iter().rposition(|&c| c != 0).unwrap_or(0);
        value = &value[..=end];
    }
    if cs.mbmaxlen > 1 && prefix_key {
        value = &value[..cs.charpos(value, max_length / cs.mbmaxlen as usize).min(value.len())];
    }
    if max_length < pack_length {
        value = &value[..value.len().min(max_length)];
    }
    to.extend(ErrConvString::from_bytes(value, cs).as_bytes());
}

/// `key_unpack`: the value of a key in a row for a message, in `system_charset_info`.
pub fn key_unpack(thd: &mut Thd, row: &Record, fields: &[Field], key: &Key) -> Vec<u8> {
    let mut to = Vec::new();
    for part in key.user_parts() {
        if !to.is_empty() {
            to.push(b'-');
        }
        if part.is_null_in(row) {
            to.extend(b"NULL");
            continue;
        }
        let prefix = part.key_part_flag & HA_PART_KEY_SEG != 0;
        field_unpack(thd, &mut to, part.field(fields), row, part.length.into(), prefix);
    }
    to
}

/// `is_key_used`: whether one of the fields is in the key, or in the primary key that the engine adds to it.
pub fn is_key_used(share: &TableShare, table_flags: TableFlags, idx: u32, fields: &Bitmap) -> bool {
    let used = |idx: u32| {
        let mut parts = share.keys[idx as usize].user_parts().iter();
        parts.any(|p| fields.is_set(p.field_index.into()))
    };
    used(idx)
        || (idx != share.primary_key
            && share.has_primary_key()
            && table_flags & HA_PRIMARY_KEY_IN_READ_INDEX != 0
            && used(share.primary_key))
}

/// The order of two values in a part that may be sorted the other way.
#[inline]
fn directed(part: &KeyPart, order: Ordering) -> Ordering {
    if part.is_reverse() { order.reverse() } else { order }
}

/// `key_cmp`: the row with a key, in the order of the index. `is_reverse_multi_valued_index_scan`: an array that comes later is told as
/// one that comes before.
pub fn key_cmp(
    sql_mode: SqlMode,
    row: &Record,
    fields: &[Field],
    parts: &[KeyPart],
    mut key: &[u8],
    is_reverse_multi_valued_index_scan: bool,
) -> Ordering {
    for part in parts {
        if key.is_empty() {
            break;
        }
        let mut value = key;
        key = &key[key.len().min(part.store_length.into())..];
        let field = part.field(fields);
        if part.null_bit != 0 {
            let field_is_null = field.is_null(row);
            if value[0] != 0 {
                if !field_is_null {
                    return directed(part, Ordering::Greater);
                }
                continue;
            }
            if field_is_null {
                return directed(part, Ordering::Less);
            }
            value = &value[1..];
        }
        match field.key_cmp(sql_mode, row, value, part.length.into()) {
            Ordering::Equal => {}
            Ordering::Greater if is_reverse_multi_valued_index_scan && field.is_array() => {
                return directed(part, Ordering::Less);
            }
            order => return directed(part, order),
        }
    }
    Ordering::Equal
}

/// `key_cmp2`: two keys with the same parts.
pub fn key_cmp2(sql_mode: SqlMode, fields: &[Field], parts: &[KeyPart], mut key1: &[u8], mut key2: &[u8]) -> Ordering {
    for part in parts {
        if key1.is_empty() {
            break;
        }
        let length = part.store_length as usize;
        let (mut a, mut b) = (key1, key2);
        (key1, key2) = (&key1[key1.len().min(length)..], &key2[key2.len().min(length)..]);
        if part.null_bit != 0 {
            if a[0] != b[0] {
                return directed(part, b[0].cmp(&a[0]));
            }
            if a[0] != 0 {
                continue;
            }
            (a, b) = (&a[1..], &b[1..]);
        }
        let order = part.field(fields).key_cmp_keys(sql_mode, a, b);
        if order != Ordering::Equal {
            return directed(part, order);
        }
    }
    Ordering::Equal
}

/// `key_rec_cmp`: two rows by several keys, the second being asked where the first finds them equal. A column that has not been read
/// ends it.
pub fn key_rec_cmp(
    sql_mode: SqlMode,
    fields: &[Field],
    read_set: &Bitmap,
    keys: &[&Key],
    a: &Record,
    b: &Record,
) -> Ordering {
    for part in keys.iter().flat_map(|key| key.user_parts()) {
        if !read_set.is_set(part.field_index.into()) {
            return Ordering::Equal;
        }
        let order = match (part.is_null_in(a), part.is_null_in(b)) {
            (false, false) => part.field(fields).cmp_max(sql_mode, a, b, part.length.into()),
            (a, b) => b.cmp(&a),
        };
        if order != Ordering::Equal {
            return directed(part, order);
        }
    }
    Ordering::Equal
}

/// `process_index_hints` of CACHE INDEX and LOAD INDEX: the keys of these names, or all.
pub fn keys_by_name(cx: &mut HaContext, names: Option<&[Vec<u8>]>) -> Result<u64, session::Reported> {
    let mut map = 0;
    for name in names.unwrap_or_default() {
        let same = |key: &Key| strings::my_charset_utf8mb3_general_ci.strcasecmp(key.name.as_bytes(), name) == 0;
        let Some(i) = cx.share.keys.iter().position(same) else {
            let args = [(&name[..]).into(), (&cx.share.table_name).into()];
            return Err(cx.thd.my_error(errors::ER_KEY_DOES_NOT_EXITS, &args));
        };
        map |= 1 << i;
    }
    Ok(if map == 0 { u64::MAX } else { map })
}
