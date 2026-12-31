// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.h, sql/field.cc, include/field_types.h.

use crate::{Bitmap, Record};
use std::sync::Arc;
use strings::CharsetInfo;

/// `enum_field_types`, with the numbers of the protocol and of the data dictionary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FieldType {
    Decimal = 0,
    Tiny = 1,
    Short = 2,
    Long = 3,
    Float = 4,
    Double = 5,
    Null = 6,
    Timestamp = 7,
    Longlong = 8,
    Int24 = 9,
    Date = 10,
    Time = 11,
    Datetime = 12,
    Year = 13,
    Newdate = 14,
    Varchar = 15,
    Bit = 16,
    Timestamp2 = 17,
    Datetime2 = 18,
    Time2 = 19,
    TypedArray = 20,
    Vector = 242,
    Invalid = 243,
    Bool = 244,
    Json = 245,
    Newdecimal = 246,
    Enum = 247,
    Set = 248,
    TinyBlob = 249,
    MediumBlob = 250,
    LongBlob = 251,
    Blob = 252,
    VarString = 253,
    String = 254,
    Geometry = 255,
}

impl FieldType {
    /// `is_temporal_type`, for the types with fractions in their new format as well.
    pub fn is_temporal(self) -> bool {
        use FieldType::*;
        self.is_temporal_with_date() || matches!(self, Time | Time2 | Year)
    }

    /// `is_temporal_type_with_date`
    pub fn is_temporal_with_date(self) -> bool {
        use FieldType::*;
        matches!(self, Date | Newdate | Datetime | Datetime2 | Timestamp | Timestamp2)
    }
}

/// `Item_result`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemResult {
    String,
    Real,
    Int,
    Row,
    Decimal,
}

/// `type_conversion_status`: how well a value fitted into a field. The warning has been raised by then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[must_use]
pub enum TypeConversionStatus {
    Ok,
    NoteTimeTruncated,
    WarnOutOfRange,
    WarnTruncated,
    WarnInvalidString,
    ErrNullConstraintViolation,
    ErrBadValue,
    ErrOom,
}

/// `TYPELIB` of an ENUM or SET: its values, in the collation of the field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Typelib {
    pub names: Vec<Box<[u8]>>,
}

/// What MySQL has a subclass of `Field` for.
#[derive(Clone, Debug)]
pub enum FieldKind {
    Tiny,
    Short,
    Medium,
    Long,
    Longlong,
    Float {
        decimals: u8,
    },
    Double {
        decimals: u8,
    },
    NewDecimal {
        precision: u8,
        decimals: u8,
    },
    Null,
    Year,
    /// `Field_newdate`
    Date,
    /// `Field_timef`, `Field_datetimef`, `Field_timestampf`
    Time {
        decimals: u8,
    },
    Datetime {
        decimals: u8,
    },
    Timestamp {
        decimals: u8,
    },
    String {
        charset: &'static CharsetInfo,
    },
    Varstring {
        length_bytes: u8,
        charset: &'static CharsetInfo,
    },
    Blob {
        length_bytes: u8,
        charset: &'static CharsetInfo,
    },
    Json,
    Geometry {
        geometry_type: u8,
        srid: Option<u32>,
    },
    Vector {
        max_dimensions: u32,
    },
    Enum {
        pack_length: u8,
        typelib: Arc<Typelib>,
        charset: &'static CharsetInfo,
    },
    Set {
        pack_length: u8,
        typelib: Arc<Typelib>,
        charset: &'static CharsetInfo,
    },
    /// `bits` of the value beyond the whole bytes stand among the null bits.
    Bit {
        bits: u8,
        bit_offset: u32,
        bit_shift: u8,
    },
    /// `Field_bit_as_char`
    BitAsChar {
        bits: u8,
    },
    /// A multi-valued index part: JSON of elements of the inner type.
    TypedArray {
        element: Box<FieldKind>,
    },
}

pub const NOT_NULL_FLAG: u32 = 1;
pub const PRI_KEY_FLAG: u32 = 2;
pub const UNIQUE_KEY_FLAG: u32 = 4;
pub const MULTIPLE_KEY_FLAG: u32 = 8;
pub const BLOB_FLAG: u32 = 16;
pub const UNSIGNED_FLAG: u32 = 32;
pub const ZEROFILL_FLAG: u32 = 64;
pub const BINARY_FLAG: u32 = 128;
pub const ENUM_FLAG: u32 = 256;
pub const AUTO_INCREMENT_FLAG: u32 = 512;
pub const TIMESTAMP_FLAG: u32 = 1024;
pub const SET_FLAG: u32 = 2048;
pub const NO_DEFAULT_VALUE_FLAG: u32 = 4096;
pub const ON_UPDATE_NOW_FLAG: u32 = 8192;
pub const NUM_FLAG: u32 = 32768;
pub const PART_KEY_FLAG: u32 = 16384;
pub const UNIQUE_FLAG: u32 = 65536;
pub const EXPLICIT_NULL_FLAG: u32 = 1 << 27;
pub const NOT_SECONDARY_FLAG: u32 = 1 << 29;
pub const FIELD_IS_INVISIBLE: u32 = 1 << 30;

/// `Value_generator`, for a generated column, a default given as an expression, or a check: its text, and what it reads.
/// The items made from it belong to a `Table`, not to the share.
#[derive(Clone, Debug)]
pub struct ValueGenerator {
    pub expr: Vec<u8>,
    pub stored: bool,
    pub base_columns: Bitmap,
}

/// `Field`: how one column lies in a record.
#[derive(Clone, Debug)]
pub struct Field {
    pub kind: FieldKind,
    pub field_name: String,
    pub field_index: u16,
    /// Where the value stands in the record.
    pub offset: u32,
    pub null_offset: u32,
    /// 0: the column is NOT NULL.
    pub null_bit: u8,
    /// Which of `Record::blobs` is this field's, for the kinds that have one.
    pub blob_index: u16,
    /// Display width, or the longest value in bytes, as `Field::field_length`.
    pub field_length: u32,
    pub flags: u32,
    pub comment: Vec<u8>,
    /// `Field::auto_flags`: DEFAULT_NOW, ON_UPDATE_NOW, NEXT_NUMBER, GENERATED_FROM_EXPRESSION.
    pub auto_flags: u8,
    pub gcol_info: Option<Box<ValueGenerator>>,
    pub default_val_expr: Option<Box<ValueGenerator>>,
    pub masking_policy: Option<Box<str>>,
    /// The keys it is in, bit by key number: `key_start`, `part_of_key`, `part_of_sortkey`, `part_of_prefixkey`.
    pub key_start: u64,
    pub part_of_key: u64,
    pub part_of_sortkey: u64,
    pub part_of_prefixkey: u64,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
}

impl Field {
    #[inline]
    pub fn is_nullable(&self) -> bool {
        self.null_bit != 0
    }

    /// `Field::is_null`, without `TABLE::null_row`, which the caller knows.
    #[inline]
    pub fn is_null(&self, row: &Record) -> bool {
        self.null_bit != 0 && row.buf[self.null_offset as usize] & self.null_bit != 0
    }

    #[inline]
    pub fn set_null(&self, row: &mut Record) {
        if self.null_bit != 0 {
            row.buf[self.null_offset as usize] |= self.null_bit;
        }
    }

    #[inline]
    pub fn set_notnull(&self, row: &mut Record) {
        if self.null_bit != 0 {
            row.buf[self.null_offset as usize] &= !self.null_bit;
        }
    }

    pub fn is_unsigned(&self) -> bool {
        self.flags & UNSIGNED_FLAG != 0
    }

    pub fn is_virtual_gcol(&self) -> bool {
        self.gcol_info.as_ref().is_some_and(|g| !g.stored)
    }
}
