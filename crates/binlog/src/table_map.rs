// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/log_event.cc (Table_map_log_event), sql/field.cc (save_field_metadata), sql/rpl_record.cc (pack_row),
// sql/binlog.cc (binlog_prepare_row_images).

//! What the log says of a table, and its rows as they stand there.

use binlog_event::put_packed;
use binlog_event::rows_event::{TM_BIT_LEN_EXACT_F, TM_GENERATED_INVISIBLE_PK_F, TableMapEvent};
use handler::*;
use session::GLOBAL;
use std::collections::BTreeMap;

/// The columns that the log has: all but the hidden ones of functional indexes
fn columns(share: &TableShare) -> impl Iterator<Item = &Field> {
    share.fields.iter().filter(|f| !f.is_field_for_functional_index())
}

/// `save_field_metadata`
fn save_field_metadata(field: &Field, out: &mut Vec<u8>) {
    match &field.kind {
        FieldKind::NewDecimal { precision, .. } => out.extend([*precision, field.dec]),
        FieldKind::Float { .. } | FieldKind::Double { .. } => out.push(field.pack_length() as u8),
        FieldKind::String => {
            let length = field.field_length;
            out.push(FieldType::String as u8 ^ ((length & 0x300) >> 4) as u8);
            out.push(length as u8);
        }
        FieldKind::Varstring { .. } => out.extend((field.field_length as u16).to_le_bytes()),
        FieldKind::Blob { .. } | FieldKind::Json | FieldKind::Geometry { .. } | FieldKind::Vector => {
            out.push(field.blob_packlength() as u8);
        }
        FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => {
            out.extend([field.real_type() as u8, *packlength]);
        }
        FieldKind::Bit { bit_len, .. } => out.extend([*bit_len, (field.field_length / 8) as u8]),
        // A BIT of an engine that keeps none has whole bytes, and says here how many bits it has.
        FieldKind::BitAsChar => out.extend([(field.field_length % 8) as u8, (field.field_length / 8) as u8]),
        FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => out.push(field.dec),
        _ => {}
    }
}

/// Bits, the first column at the highest of a byte
fn bits(flags: impl Iterator<Item = bool>) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, flag) in flags.enumerate() {
        if i % 8 == 0 {
            out.push(0);
        }
        *out.last_mut().expect("just pushed") |= u8::from(flag) << (7 - i % 8);
    }
    out
}

/// `write_tlv_field`
fn tlv(out: &mut Vec<u8>, type_: u8, value: &[u8]) {
    if !value.is_empty() {
        out.push(type_);
        put_packed(out, value.len() as u64);
        out.extend_from_slice(value);
    }
}

// `Optional_metadata_field_type`
const SIGNEDNESS: u8 = 1;
const DEFAULT_CHARSET: u8 = 2;
const COLUMN_NAME: u8 = 4;
const SET_STR_VALUE: u8 = 5;
const ENUM_STR_VALUE: u8 = 6;
const GEOMETRY_TYPE: u8 = 7;
const SIMPLE_PRIMARY_KEY: u8 = 8;
const PRIMARY_KEY_WITH_PREFIX: u8 = 9;
const ENUM_AND_SET_DEFAULT_CHARSET: u8 = 10;
const COLUMN_VISIBILITY: u8 = 12;
const VECTOR_DIMENSIONALITY: u8 = 13;

/// `init_charset_field`: one collation with its exceptions, or those of all columns, whichever is shorter.
fn charsets(out: &mut Vec<u8>, default_type: u8, numbers: &[u32]) {
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    numbers.iter().for_each(|n| *counts.entry(*n).or_default() += 1);
    let mut most = (0, 0);
    for (number, count) in counts {
        if count > most.1 {
            most = (number, count);
        }
    }
    let (default, count) = most;
    let mut value = Vec::new();
    if numbers.len() < 1 + (numbers.len() - count) * 2 {
        numbers.iter().for_each(|n| put_packed(&mut value, (*n).into()));
        return tlv(out, default_type + 1, &value);
    }
    if count > 0 {
        put_packed(&mut value, default.into());
    }
    for (i, n) in numbers.iter().enumerate().filter(|(_, n)| **n != default) {
        put_packed(&mut value, i as u64);
        put_packed(&mut value, (*n).into());
    }
    tlv(out, default_type, &value);
}

/// `init_metadata_fields`
fn optional_metadata(share: &TableShare, full: bool) -> Vec<u8> {
    let mut out = Vec::new();
    use FieldType::*;
    let numeric = columns(share).filter(|f| {
        matches!(
            f.binlog_type(),
            Tiny | Short | Int24 | Long | Longlong | Newdecimal | Float | Double | Year
        )
    });
    tlv(
        &mut out,
        SIGNEDNESS,
        &bits(numeric.map(|f| f.flags & UNSIGNED_FLAG != 0)),
    );
    let is_text = |f: &&Field| matches!(f.real_type(), String | VarString | Varchar | Vector | Blob);
    let number = |f: &Field| f.charset.number;
    charsets(
        &mut out,
        DEFAULT_CHARSET,
        &columns(share).filter(is_text).map(number).collect::<Vec<_>>(),
    );
    let (mut geometry, mut vector) = (Vec::new(), Vec::new());
    for field in columns(share) {
        match &field.kind {
            FieldKind::Geometry { geometry_type, .. } => put_packed(&mut geometry, *geometry_type as u64),
            FieldKind::Vector => put_packed(&mut vector, field.get_max_dimensions().into()),
            _ => {}
        }
    }
    tlv(&mut out, GEOMETRY_TYPE, &geometry);
    tlv(&mut out, VECTOR_DIMENSIONALITY, &vector);
    if !full {
        return out;
    }
    let text = |out: &mut Vec<u8>, text: &[u8]| {
        put_packed(out, text.len() as u64);
        out.extend_from_slice(text);
    };
    let mut names = Vec::new();
    columns(share).for_each(|f| text(&mut names, f.field_name.as_bytes()));
    tlv(&mut out, COLUMN_NAME, &names);
    let listed = columns(share).filter(|f| f.typelib().is_some()).map(number);
    charsets(&mut out, ENUM_AND_SET_DEFAULT_CHARSET, &listed.collect::<Vec<_>>());
    let (mut sets, mut enums) = (Vec::new(), Vec::new());
    for field in columns(share) {
        let (to, typelib) = match &field.kind {
            FieldKind::Set { typelib, .. } => (&mut sets, typelib),
            FieldKind::Enum { typelib, .. } => (&mut enums, typelib),
            _ => continue,
        };
        put_packed(to, typelib.names.len() as u64);
        typelib.names.iter().for_each(|name| text(to, name));
    }
    tlv(&mut out, SET_STR_VALUE, &sets);
    tlv(&mut out, ENUM_STR_VALUE, &enums);
    if share.has_primary_key() {
        let key = &share.keys[share.primary_key as usize];
        let parts = || {
            key.key_part
                .iter()
                .map(|p| (p, &share.fields[usize::from(p.field_index)]))
        };
        let prefix = parts().any(|(p, f)| u32::from(p.length) != f.key_length());
        let mut value = Vec::new();
        for (part, field) in parts() {
            put_packed(&mut value, part.field_index.into());
            if prefix {
                let whole = u32::from(part.length) == field.key_length();
                let chars = if whole {
                    0
                } else {
                    u32::from(part.length) / field.charset.mbmaxlen
                };
                put_packed(&mut value, chars.into());
            }
        }
        let type_ = if prefix {
            PRIMARY_KEY_WITH_PREFIX
        } else {
            SIMPLE_PRIMARY_KEY
        };
        tlv(&mut out, type_, &value);
    }
    let visible = columns(share).map(|f| f.hidden != HiddenType::HiddenUser);
    tlv(&mut out, COLUMN_VISIBILITY, &bits(visible));
    out
}

/// `table_has_generated_invisible_primary_key`
fn has_generated_invisible_primary_key(share: &TableShare) -> bool {
    share.has_primary_key()
        && share
            .fields
            .first()
            .is_some_and(|f| f.field_name.eq_ignore_ascii_case("my_row_id") && f.hidden == HiddenType::HiddenUser)
}

/// `Table_map_log_event::Table_map_log_event`
pub fn table_map_event(share: &TableShare, full: bool) -> TableMapEvent {
    let mut field_metadata = Vec::new();
    columns(share).for_each(|f| save_field_metadata(f, &mut field_metadata));
    let mut null_bits = Vec::new();
    for (i, field) in columns(share).enumerate() {
        if i % 8 == 0 {
            null_bits.push(0);
        }
        null_bits[i / 8] |= u8::from(field.is_nullable()) << (i % 8);
    }
    TableMapEvent {
        table_id: share.table_map_id,
        flags: match has_generated_invisible_primary_key(share) {
            true => TM_BIT_LEN_EXACT_F | TM_GENERATED_INVISIBLE_PK_F,
            false => TM_BIT_LEN_EXACT_F,
        },
        db: share.db.as_bytes().to_vec(),
        table: share.table_name.as_bytes().to_vec(),
        column_types: columns(share).map(|f| f.binlog_type() as u8).collect(),
        field_metadata,
        null_bits,
        optional_metadata: optional_metadata(share, full),
    }
}

/// The maps of the last tables of a session, as bytes: the same table comes in statement after statement.
#[derive(Default)]
pub struct TableMapCache {
    maps: Vec<(u64, bool, usize, Vec<u8>)>,
}

impl TableMapCache {
    fn find(&mut self, share: &TableShare) -> &(u64, bool, usize, Vec<u8>) {
        const MOST: usize = 8;
        // BINLOG_ROW_METADATA_FULL
        let full = GLOBAL.binlog_row_metadata.get() == 1;
        let same = |m: &(u64, bool, usize, Vec<u8>)| m.0 == share.table_map_id && m.1 == full;
        if let Some(i) = self.maps.iter().position(same) {
            return &self.maps[i];
        }
        let mut body = Vec::new();
        table_map_event(share, full).write_body(&mut body);
        if self.maps.len() == MOST {
            self.maps.remove(0);
        }
        self.maps.push((share.table_map_id, full, columns(share).count(), body));
        self.maps.last().expect("just pushed")
    }

    pub fn write(&mut self, share: &TableShare, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.find(share).3);
    }

    /// How many columns the log has of the table
    pub fn width(&mut self, share: &TableShare) -> usize {
        self.find(share).2
    }
}

/// `binlog_row_image`
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FieldImage {
    Minimal,
    Noblob,
    Full,
}

impl FieldImage {
    pub fn of(variable: u64) -> FieldImage {
        [FieldImage::Minimal, FieldImage::Noblob, FieldImage::Full][variable.min(2) as usize]
    }

    /// `binlog_prepare_row_images`: the columns of the image before and of the one after, as bits; the first column is the lowest.
    pub fn columns(self, table: &Table, before: bool, after: bool) -> (Vec<u8>, Vec<u8>) {
        let share = &*table.share;
        let image = if share.has_primary_key() {
            self
        } else {
            FieldImage::Full
        };
        let key = |f: &Field| f.flags & PRI_KEY_FLAG != 0;
        let blob = |f: &Field| f.field_type() == FieldType::Blob;
        let written = |f: &Field| table.write_set.is_set(f.field_index.into());
        let old = |f: &Field| match image {
            FieldImage::Full => true,
            FieldImage::Noblob => !blob(f) || key(f),
            FieldImage::Minimal => key(f),
        };
        let new = |f: &Field| match self {
            FieldImage::Full => true,
            FieldImage::Noblob => !blob(f) || written(f),
            FieldImage::Minimal => written(f),
        };
        let set = |wanted: bool, all: bool, has: &dyn Fn(&Field) -> bool| {
            let mut bits = Vec::new();
            if !wanted {
                return bits;
            }
            for (i, field) in columns(share).enumerate() {
                if i % 8 == 0 {
                    bits.push(0);
                }
                bits[i / 8] |= u8::from(has(field)) << (i % 8);
            }
            // The bits beyond the last column are set where all are.
            if all {
                bits.fill(0xFF);
            }
            bits
        };
        (
            set(before, image == FieldImage::Full, &old),
            set(after, self == FieldImage::Full, &new),
        )
    }
}

/// `pack_row`: which of the columns are NULL, then the values of the others
pub fn pack_row(share: &TableShare, record: &Record, present: &[u8], out: &mut Vec<u8>) {
    let count: u32 = present.iter().map(|b| b.count_ones()).sum();
    let mut nulls = out.len();
    out.resize(nulls + (count as usize).div_ceil(8), 0);
    let (mut place, mut bit) = (0, 1u8);
    for (i, field) in columns(share).enumerate() {
        if present[i / 8] >> (i % 8) & 1 == 0 {
            continue;
        }
        if field.is_null(record) {
            place |= bit;
        } else {
            field.pack(record, out, usize::MAX);
        }
        bit = bit.rotate_left(1);
        if bit == 1 {
            out[nulls] = std::mem::take(&mut place);
            nulls += 1;
        }
    }
    if bit != 1 {
        out[nulls] = place;
    }
}
