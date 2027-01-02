// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.h, sql/field.cc, include/field_types.h.

use crate::{BLOB_REF_LENGTH, Bitmap, CreateField, FieldState, HA_READ_RANGE, Handler, Record, TableShare};
use mysys::dtoa;
use mysys::my_decimal::*;
use mysys::my_time::{DATETIME_MAX_DECIMALS, fraction_bytes};
use session::sql_time::ErrConvString;
use session::{CheckFields, Reported, Severity, Thd};
use std::sync::Arc;
use strings::*;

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
    pub fn from_number(n: u8) -> Option<FieldType> {
        use FieldType::*;
        const ALL: [FieldType; 35] = [
            Decimal, Tiny, Short, Long, Float, Double, Null, Timestamp, Longlong, Int24, Date, Time, Datetime, Year,
            Newdate, Varchar, Bit, Timestamp2, Datetime2, Time2, TypedArray, Vector, Invalid, Bool, Json, Newdecimal,
            Enum, Set, TinyBlob, MediumBlob, LongBlob, Blob, VarString, String, Geometry,
        ];
        ALL.into_iter().find(|&t| t as u8 == n)
    }

    /// `real_type_to_type`: the type a client knows.
    pub fn real_type_to_type(self) -> FieldType {
        match self {
            FieldType::Time2 => FieldType::Time,
            FieldType::Datetime2 => FieldType::Datetime,
            FieldType::Timestamp2 => FieldType::Timestamp,
            FieldType::Newdate => FieldType::Date,
            t => t,
        }
    }

    pub fn is_integer(self) -> bool {
        use FieldType::*;
        matches!(self, Tiny | Short | Int24 | Long | Longlong)
    }

    pub fn is_numeric(self) -> bool {
        use FieldType::*;
        self.is_integer() || matches!(self, Float | Double | Decimal | Newdecimal)
    }

    /// `is_string_type`
    pub fn is_string(self) -> bool {
        use FieldType::*;
        self.is_simple_string() || matches!(self, Enum | Set | Json)
    }

    pub fn is_simple_string(self) -> bool {
        use FieldType::*;
        self.is_blob() || matches!(self, Varchar | VarString | String)
    }

    pub fn is_blob(self) -> bool {
        use FieldType::*;
        matches!(self, TinyBlob | MediumBlob | LongBlob | Blob)
    }

    /// `is_temporal_type_with_time`
    pub fn is_temporal_with_time(self) -> bool {
        use FieldType::*;
        self.is_temporal_with_date_and_time() || matches!(self, Time | Time2)
    }

    /// `is_temporal_type_with_date_and_time`; also `real_type_with_now_as_default` and `real_type_with_now_on_update`.
    pub fn is_temporal_with_date_and_time(self) -> bool {
        use FieldType::*;
        matches!(self, Datetime | Datetime2 | Timestamp | Timestamp2)
    }

    pub fn is_timestamp(self) -> bool {
        matches!(self, FieldType::Timestamp | FieldType::Timestamp2)
    }

    /// `has_signedess_information_type`
    pub fn has_signedness(self) -> bool {
        self.is_numeric() || self == FieldType::Year
    }

    /// `Field::type_can_have_key_part`: an index can take a prefix of the column.
    pub fn can_have_key_part(self) -> bool {
        self.is_simple_string() || self == FieldType::Geometry
    }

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

/// `Derivation`: how strongly an expression holds its collation; the lowest wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Derivation {
    Explicit = 0,
    Implicit = 2,
    Sysconst = 3,
    Coercible = 4,
    Numeric = 5,
    Null = 6,
    None = 7,
}

/// `type_conversion_status`: how well a value fitted into a field, from good to bad. The warning has been raised by then; whether
/// it became an error, or an error was raised beside `Err…`, the diagnostics area knows (`Thd::check_error`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[must_use]
pub enum TypeConversionStatus {
    Ok,
    NoteTimeTruncated,
    NoteTruncated,
    WarnOutOfRange,
    WarnTruncated,
    WarnInvalidString,
    ErrNullConstraintViolation,
    ErrBadValue,
    ErrOom,
}

/// `ha_base_keytype`: how the bytes of a key part compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyType {
    Text = 1,
    Binary = 2,
    ShortInt = 3,
    LongInt = 4,
    Float = 5,
    Double = 6,
    Num = 7,
    UshortInt = 8,
    UlongInt = 9,
    Longlong = 10,
    Ulonglong = 11,
    Int24 = 12,
    Uint24 = 13,
    Int8 = 14,
    Vartext1 = 15,
    Varbinary1 = 16,
    Vartext2 = 17,
    Varbinary2 = 18,
    Bit = 19,
}

/// `IS_EQUAL_…`: whether ALTER TABLE can leave the values as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsEqual {
    No,
    Yes,
    /// As they are, but the dictionary changes.
    PackLength,
}

/// `dd::Column::enum_hidden_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HiddenType {
    #[default]
    Visible = 1,
    /// By the engine.
    HiddenSe = 2,
    /// By the server: the column of an index on an expression.
    HiddenSql = 3,
    /// `INVISIBLE`
    HiddenUser = 4,
}

/// `TYPELIB` of an ENUM or SET: its values, in the collation of the field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Typelib {
    pub names: Vec<Box<[u8]>>,
}

impl Typelib {
    pub fn count(&self) -> u32 {
        self.names.len() as u32
    }

    /// `find_type2`: the number of a value, from 1; 0 if there is none.
    pub fn find_type2(&self, x: &[u8], cs: &CharsetInfo) -> u32 {
        (self.names.iter())
            .position(|name| cs.strnncoll(x, name, false) == 0)
            .map_or(0, |i| i as u32 + 1)
    }

    /// `find_set`: the bits of a list of values, and whether one of the list is none of them.
    pub fn find_set(&self, str: &[u8], cs: &CharsetInfo) -> (u64, bool) {
        let str = &str[..cs.lengthsp(str)];
        let (mut found, mut unknown) = (0, false);
        let mut add = |value| match self.find_type2(value, cs) {
            0 => unknown = true,
            n => found |= 1 << (n - 1),
        };
        if str.is_empty() {
        } else if cs.mbminlen == 1 {
            str.split(|&c| c == b',').for_each(add);
        } else {
            let (mut start, mut at) = (0, 0);
            while at < str.len() {
                let (length, character) = cs.mb_wc(&str[at..]);
                let end = at + length.max(1) as usize;
                if character == u32::from(b',') {
                    add(&str[start..at]);
                    start = end;
                }
                at = end;
            }
            add(&str[start..]);
        }
        (found, unknown)
    }
}

/// `Field::geometry_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GeometryType {
    #[default]
    Geometry,
    Point,
    Linestring,
    Polygon,
    Multipoint,
    Multilinestring,
    Multipolygon,
    Geometrycollection,
}

/// What MySQL has a subclass of `Field` for. `Field_decimal`, the DECIMAL of tables from before 5.0, is left out: MySQL 9 can neither
/// make such a column nor open its table.
#[derive(Clone, Debug)]
pub enum FieldKind {
    Tiny,
    Short,
    Medium,
    Long,
    Longlong,
    /// `not_fixed`: declared without a number of decimals.
    Float {
        not_fixed: bool,
    },
    Double {
        not_fixed: bool,
    },
    /// `Field_new_decimal`. `keep_precision`: the value keeps leading zeros of its type (the elements of a typed array).
    NewDecimal {
        precision: u8,
        keep_precision: bool,
    },
    Null,
    Year,
    /// `Field_date`: `Newdate` as real type.
    Date,
    Time,
    Datetime,
    Timestamp,
    String,
    Varstring {
        length_bytes: u8,
    },
    Blob {
        packlength: u8,
    },
    Json,
    Geometry {
        geometry_type: GeometryType,
        srid: Option<u32>,
    },
    Vector,
    Enum {
        packlength: u8,
        typelib: Arc<Typelib>,
    },
    Set {
        packlength: u8,
        typelib: Arc<Typelib>,
    },
    /// The bits beyond whole bytes, the highest ones, stand among the null bits: `bit_len` of them, from bit `bit_ofs` of the byte
    /// `bit_offset` on.
    Bit {
        bit_len: u8,
        bit_ofs: u8,
        bit_offset: u32,
    },
    BitAsChar,
    /// `Field_typed_array`: a multi-valued index part, JSON with elements of this type (a `real_type`). Length, decimals and collation
    /// of the field are those of the elements.
    TypedArray {
        elt_type: FieldType,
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
pub const FIELD_FLAGS_STORAGE_MEDIA: u32 = 22;
pub const FIELD_FLAGS_COLUMN_FORMAT: u32 = 24;
pub const EXPLICIT_NULL_FLAG: u32 = 1 << 27;
/// The column belongs to the GROUP BY of a temporary table.
pub const GROUP_FLAG: u32 = 1 << 28;
pub const NOT_SECONDARY_FLAG: u32 = 1 << 29;
pub const FIELD_IS_INVISIBLE: u32 = 1 << 30;

// Bits of `Field::auto_flags`.
pub const NEXT_NUMBER: u8 = 1;
pub const DEFAULT_NOW: u8 = 2;
pub const ON_UPDATE_NOW: u8 = 4;
pub const GENERATED_FROM_EXPRESSION: u8 = 8;

pub const DECIMAL_NOT_SPECIFIED: u8 = dtoa::DECIMAL_NOT_SPECIFIED as u8;
pub const MAX_FIELD_CHARLENGTH: u32 = 255;
pub const MAX_FIELD_VARCHARLENGTH: u32 = 65535;
pub const MAX_FIELD_WIDTH: u32 = MAX_FIELD_CHARLENGTH * 3 + 1;
pub const MAX_DATE_WIDTH: u32 = 10;
pub const MAX_TIME_WIDTH: u32 = 10;
pub const MAX_DATETIME_WIDTH: u32 = 19;
pub const MAX_FLOAT_STR_LENGTH: u32 = 12;
pub const MAX_DOUBLE_STR_LENGTH: u32 = 22;
/// `vector_constants::max_dimensions`
pub const VECTOR_MAX_DIMENSIONS: u32 = 16383;
/// Bytes of an element of a VECTOR.
pub const VECTOR_PRECISION: u32 = 4;

/// `my_charset_numeric`: numbers, dates and times as text.
#[allow(non_upper_case_globals)]
pub const my_charset_numeric: &CharsetInfo = my_charset_latin1;

/// `Value_generator`, for a generated column, a default given as an expression, or a check: its text, and what it reads.
/// The items made from it belong to a `Table`, not to the share.
#[derive(Clone, Debug)]
pub struct ValueGenerator {
    pub expr: Vec<u8>,
    pub stored: bool,
    pub base_columns: Bitmap,
    /// Those of them that stand in the expression itself.
    pub named_columns: Bitmap,
}

/// `Field`: how one column lies in a record.
///
/// The value stands in a `Record` that every operation is given. What MySQL finds through `Field::table` and changes there
/// (`is_tmp_null`, the warnings given once a statement) stands in `Record::state`.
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
    /// `charset()`: of the text of the value, whatever the type.
    pub charset: &'static CharsetInfo,
    pub derivation: Derivation,
    /// `decimals()`: `DECIMAL_NOT_SPECIFIED` for text, and for a number without a fixed point.
    pub dec: u8,
    pub flags: u32,
    /// The table the values come from: for a column of a temporary table the one it was made from (`orig_table_name`, `orig_db_name`).
    pub db_name: Arc<str>,
    pub table_name: Arc<str>,
    pub comment: Vec<u8>,
    /// `NEXT_NUMBER`, `DEFAULT_NOW`, `ON_UPDATE_NOW`, `GENERATED_FROM_EXPRESSION`
    pub auto_flags: u8,
    pub hidden: HiddenType,
    /// `TABLE::m_charset_conversion_is_strict`: in a temporary table of the server a letter that is lost is an error.
    pub conversion_is_strict: bool,
    pub gcol_info: Option<Box<ValueGenerator>>,
    pub default_val_expr: Option<Box<ValueGenerator>>,
    pub masking_policy: Option<Box<str>>,
    /// The keys it is in, bit by key number: `key_start`, `part_of_key`, `part_of_sortkey`, `part_of_prefixkey`. In
    /// `part_of_key_not_extended` those with the primary key behind them do not count.
    pub key_start: u64,
    pub part_of_key: u64,
    pub part_of_sortkey: u64,
    pub part_of_prefixkey: u64,
    pub part_of_key_not_extended: u64,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
}

/// Which is less, by the sign of a comparison.
pub(crate) fn order(n: i32) -> std::cmp::Ordering {
    n.cmp(&0)
}

/// `check_if_only_end_space`
pub(crate) fn only_end_space(cs: &CharsetInfo, s: &[u8]) -> bool {
    cs.scan(s, Sequence::Spaces) == s.len()
}

/// `my_timestamp_binary_length`, `my_time_binary_length`, `my_datetime_binary_length`
pub(crate) fn temporal_binary_length(whole: u32, dec: u32) -> u32 {
    whole + fraction_bytes(dec.min(DATETIME_MAX_DECIMALS)) as u32
}

/// The type.
impl Field {
    /// `type()`: as a client knows it.
    pub fn field_type(&self) -> FieldType {
        match self.kind {
            FieldKind::Enum { .. } | FieldKind::Set { .. } => FieldType::String,
            _ => self.real_type().real_type_to_type(),
        }
    }

    /// `real_type()`: as the dictionary has it, but for blobs, which are all `Blob`.
    pub fn real_type(&self) -> FieldType {
        match self.kind {
            FieldKind::Tiny => FieldType::Tiny,
            FieldKind::Short => FieldType::Short,
            FieldKind::Medium => FieldType::Int24,
            FieldKind::Long => FieldType::Long,
            FieldKind::Longlong => FieldType::Longlong,
            FieldKind::Float { .. } => FieldType::Float,
            FieldKind::Double { .. } => FieldType::Double,
            FieldKind::NewDecimal { .. } => FieldType::Newdecimal,
            FieldKind::Null => FieldType::Null,
            FieldKind::Year => FieldType::Year,
            FieldKind::Date => FieldType::Newdate,
            FieldKind::Time => FieldType::Time2,
            FieldKind::Datetime => FieldType::Datetime2,
            FieldKind::Timestamp => FieldType::Timestamp2,
            FieldKind::String => FieldType::String,
            FieldKind::Varstring { .. } => FieldType::Varchar,
            FieldKind::Blob { .. } => FieldType::Blob,
            FieldKind::Json => FieldType::Json,
            FieldKind::Geometry { .. } => FieldType::Geometry,
            FieldKind::Vector => FieldType::Vector,
            FieldKind::Enum { .. } => FieldType::Enum,
            FieldKind::Set { .. } => FieldType::Set,
            FieldKind::Bit { .. } | FieldKind::BitAsChar => FieldType::Bit,
            FieldKind::TypedArray { elt_type } => elt_type,
        }
    }

    /// `binlog_type`: as the binary log has it.
    pub fn binlog_type(&self) -> FieldType {
        match self.kind {
            FieldKind::TypedArray { .. } => FieldType::TypedArray,
            FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => self.real_type(),
            _ => self.field_type(),
        }
    }

    pub fn result_type(&self) -> ItemResult {
        match self.kind {
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                ItemResult::Int
            }
            FieldKind::Year | FieldKind::Bit { .. } | FieldKind::BitAsChar => ItemResult::Int,
            FieldKind::Float { .. } | FieldKind::Double { .. } => ItemResult::Real,
            FieldKind::NewDecimal { .. } => ItemResult::Decimal,
            FieldKind::TypedArray { elt_type } => crate::result_merge_type(elt_type),
            _ => ItemResult::String,
        }
    }

    /// The type the value has in arithmetic.
    pub fn numeric_context_result_type(&self) -> ItemResult {
        match self.kind {
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp if self.dec > 0 => {
                ItemResult::Decimal
            }
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => ItemResult::Int,
            _ if self.is_str() => ItemResult::Real,
            _ => self.result_type(),
        }
    }

    /// The type to compare it by.
    pub fn cmp_type(&self) -> ItemResult {
        match self.kind {
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => ItemResult::Int,
            FieldKind::Enum { .. } | FieldKind::Set { .. } => ItemResult::Int,
            _ => self.result_type(),
        }
    }

    pub fn cast_to_int_type(&self) -> ItemResult {
        match self.kind {
            FieldKind::Enum { .. } | FieldKind::Set { .. } => ItemResult::Int,
            FieldKind::Json | FieldKind::TypedArray { .. } => ItemResult::Int,
            _ => self.result_type(),
        }
    }

    /// `Field_num`
    pub fn is_num(&self) -> bool {
        matches!(
            self.kind,
            FieldKind::Tiny
                | FieldKind::Short
                | FieldKind::Medium
                | FieldKind::Long
                | FieldKind::Longlong
                | FieldKind::Float { .. }
                | FieldKind::Double { .. }
                | FieldKind::NewDecimal { .. }
                | FieldKind::Year
        )
    }

    /// `Field_temporal`
    pub fn is_temporal(&self) -> bool {
        matches!(
            self.kind,
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp
        )
    }

    /// `Field_blob`: the value lies in `Record::blobs`.
    pub fn is_blob(&self) -> bool {
        matches!(
            self.kind,
            FieldKind::Blob { .. }
                | FieldKind::Json
                | FieldKind::Geometry { .. }
                | FieldKind::Vector
                | FieldKind::TypedArray { .. }
        )
    }

    /// `Field_str`
    pub fn is_str(&self) -> bool {
        self.is_blob()
            || matches!(
                self.kind,
                FieldKind::String
                    | FieldKind::Varstring { .. }
                    | FieldKind::Null
                    | FieldKind::Enum { .. }
                    | FieldKind::Set { .. }
            )
    }

    pub fn is_array(&self) -> bool {
        matches!(self.kind, FieldKind::TypedArray { .. })
    }

    pub fn typelib(&self) -> Option<&Arc<Typelib>> {
        match &self.kind {
            FieldKind::Enum { typelib, .. } | FieldKind::Set { typelib, .. } => Some(typelib),
            _ => None,
        }
    }

    /// The size of the length before the value of a blob.
    pub fn blob_packlength(&self) -> usize {
        match self.kind {
            FieldKind::Blob { packlength } => packlength as usize,
            _ => 4,
        }
    }

    /// `get_length_bytes`: of the length before the value of a VARCHAR.
    pub fn length_bytes(&self) -> usize {
        match self.kind {
            FieldKind::Varstring { length_bytes } => length_bytes as usize,
            _ => 1 + (self.field_length > 255) as usize,
        }
    }

    pub(crate) fn enum_packlength(&self) -> usize {
        match self.kind {
            FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => packlength as usize,
            _ => unreachable!("an ENUM or SET"),
        }
    }

    pub fn str_needs_quotes(&self) -> bool {
        self.is_str() || self.is_temporal() || matches!(self.kind, FieldKind::Bit { .. } | FieldKind::BitAsChar)
    }

    pub fn is_unsigned(&self) -> bool {
        self.flags & UNSIGNED_FLAG != 0 && (self.is_num() || self.is_array())
    }

    pub fn is_zerofill(&self) -> bool {
        self.flags & ZEROFILL_FLAG != 0
    }

    /// `binary()`: the value has no character set that a client should know.
    pub fn is_binary(&self) -> bool {
        match self.kind {
            FieldKind::Json => true,
            FieldKind::TypedArray { elt_type } => elt_type != FieldType::Varchar || self.charset == my_charset_bin,
            _ => !self.is_str() || self.charset == my_charset_bin,
        }
    }

    pub fn has_charset(&self) -> bool {
        match self.kind {
            FieldKind::Enum { .. } | FieldKind::Set { .. } => true,
            FieldKind::Json | FieldKind::TypedArray { .. } | FieldKind::Null => false,
            _ => self.is_str() && self.charset != my_charset_bin,
        }
    }

    pub fn charset_for_protocol(&self) -> &'static CharsetInfo {
        if self.is_binary() { my_charset_bin } else { self.charset }
    }

    /// What sort keys and hashes of the value go by.
    pub fn sort_charset(&self) -> &'static CharsetInfo {
        match self.kind {
            FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => my_charset_bin,
            FieldKind::Enum { .. } | FieldKind::Set { .. } | FieldKind::Json | FieldKind::TypedArray { .. } => {
                my_charset_bin
            }
            _ => self.charset,
        }
    }

    pub fn repertoire(&self) -> u32 {
        if self.is_num() || self.is_temporal() {
            MY_REPERTOIRE_ASCII
        } else if self.is_str() {
            my_charset_repertoire(self.charset)
        } else {
            MY_REPERTOIRE_UNICODE30
        }
    }

    pub fn key_type(&self) -> KeyType {
        let sign = |unsigned, signed| if self.is_unsigned() { unsigned } else { signed };
        let text = |text, binary| if self.is_binary() { binary } else { text };
        match self.kind {
            FieldKind::Tiny => sign(KeyType::Binary, KeyType::Int8),
            FieldKind::Year => KeyType::Binary,
            FieldKind::Short => sign(KeyType::UshortInt, KeyType::ShortInt),
            FieldKind::Medium => sign(KeyType::Uint24, KeyType::Int24),
            FieldKind::Long => sign(KeyType::UlongInt, KeyType::LongInt),
            FieldKind::Longlong => sign(KeyType::Ulonglong, KeyType::Longlong),
            FieldKind::Float { .. } => KeyType::Float,
            FieldKind::Double { .. } => KeyType::Double,
            FieldKind::Date => KeyType::Uint24,
            FieldKind::String => text(KeyType::Text, KeyType::Binary),
            FieldKind::Varstring { length_bytes: 1 } => text(KeyType::Vartext1, KeyType::Varbinary1),
            FieldKind::Varstring { .. } => text(KeyType::Vartext2, KeyType::Varbinary2),
            FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => match packlength {
                2 => KeyType::UshortInt,
                3 => KeyType::Uint24,
                4 => KeyType::UlongInt,
                8 => KeyType::Ulonglong,
                _ => KeyType::Binary,
            },
            FieldKind::Bit { .. } => KeyType::Bit,
            _ if self.is_blob() => text(KeyType::Vartext2, KeyType::Varbinary2),
            _ => KeyType::Binary,
        }
    }

    /// Whether an index on it can be used only if the collation of the comparison is that of the field.
    pub fn match_collation_to_optimize_range(&self) -> bool {
        match self.kind {
            FieldKind::String | FieldKind::Varstring { .. } => true,
            FieldKind::Geometry { .. } | FieldKind::TypedArray { .. } => false,
            _ => self.is_blob(),
        }
    }

    pub fn can_be_compared_as_longlong(&self) -> bool {
        self.is_temporal() || matches!(self.kind, FieldKind::Longlong | FieldKind::Year)
    }

    pub fn is_text_key_type(&self) -> bool {
        self.is_str() && !matches!(self.kind, FieldKind::Enum { .. } | FieldKind::Set { .. }) && !self.is_binary()
    }

    pub fn optimize_range(&self, file: &dyn Handler, share: &TableShare, idx: u32, part: u32) -> bool {
        !matches!(self.kind, FieldKind::Enum { .. } | FieldKind::Set { .. })
            && file.index_flags(share, idx, part, true) & HA_READ_RANGE != 0
    }

    pub fn is_gcol(&self) -> bool {
        self.gcol_info.is_some()
    }

    pub fn is_virtual_gcol(&self) -> bool {
        self.gcol_info.as_ref().is_some_and(|g| !g.stored)
    }

    pub fn stored_in_db(&self) -> bool {
        !self.is_virtual_gcol()
    }

    pub fn has_insert_default_general_value_expression(&self) -> bool {
        self.auto_flags & GENERATED_FROM_EXPRESSION != 0
    }

    pub fn has_insert_default_datetime_value_expression(&self) -> bool {
        self.auto_flags & DEFAULT_NOW != 0
    }

    pub fn has_update_default_datetime_value_expression(&self) -> bool {
        self.auto_flags & ON_UPDATE_NOW != 0
    }

    pub fn has_insert_default_constant_expression(&self) -> bool {
        self.auto_flags & (GENERATED_FROM_EXPRESSION | DEFAULT_NOW) == 0
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden != HiddenType::Visible
    }

    pub fn is_hidden_by_system(&self) -> bool {
        matches!(self.hidden, HiddenType::HiddenSe | HiddenType::HiddenSql)
    }

    pub fn is_field_for_functional_index(&self) -> bool {
        self.hidden == HiddenType::HiddenSql && self.is_gcol()
    }

    pub fn handle_old_value(&self) -> bool {
        (self.flags & BLOB_FLAG != 0 || self.is_array()) && self.is_virtual_gcol()
    }
}

/// Its lengths.
impl Field {
    /// The bytes of a value.
    #[inline]
    pub fn pack_length(&self) -> u32 {
        let dec = self.dec as u32;
        match self.kind {
            FieldKind::Tiny | FieldKind::Year => 1,
            FieldKind::Short => 2,
            FieldKind::Medium | FieldKind::Date => 3,
            FieldKind::Long | FieldKind::Float { .. } => 4,
            FieldKind::Longlong | FieldKind::Double { .. } => 8,
            FieldKind::NewDecimal { precision, .. } => my_decimal_get_binary_size(precision.into(), dec) as u32,
            FieldKind::Null => 0,
            FieldKind::Time => temporal_binary_length(3, dec),
            FieldKind::Datetime => temporal_binary_length(5, dec),
            FieldKind::Timestamp => temporal_binary_length(4, dec),
            FieldKind::String => self.field_length,
            FieldKind::Varstring { length_bytes } => self.field_length + length_bytes as u32,
            FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => packlength as u32,
            FieldKind::Bit { .. } | FieldKind::BitAsChar => self.field_length.div_ceil(8),
            _ => (self.blob_packlength() + BLOB_REF_LENGTH) as u32,
        }
    }

    /// The bytes it takes at its offset in a record.
    #[inline]
    pub fn pack_length_in_rec(&self) -> u32 {
        match self.kind {
            FieldKind::Bit { .. } => self.field_length / 8,
            _ => self.pack_length(),
        }
    }

    pub fn row_pack_length(&self) -> u32 {
        match self.kind {
            FieldKind::Date | FieldKind::Null => 0,
            FieldKind::String | FieldKind::Varstring { .. } => self.field_length,
            _ if self.is_blob() => self.blob_packlength() as u32,
            _ => self.pack_length(),
        }
    }

    /// The length of the whole value as a key part, without length bytes; 0 for a blob, which only has prefixes.
    pub fn key_length(&self) -> u32 {
        match self.kind {
            FieldKind::Varstring { .. } => self.field_length,
            FieldKind::TypedArray { elt_type } => {
                crate::calc_key_length(elt_type, self.field_length, self.dec.into(), self.is_unsigned(), 0)
            }
            _ if self.is_blob() => 0,
            _ => self.pack_length(),
        }
    }

    pub fn max_data_length(&self) -> u32 {
        match self.kind {
            FieldKind::String | FieldKind::Varstring { .. } => self.field_length + 1 + (self.field_length > 255) as u32,
            FieldKind::Vector => self.field_length,
            _ if self.is_blob() => ((1u64 << (self.blob_packlength() * 8)) - 1) as u32,
            _ => self.pack_length(),
        }
    }

    pub fn max_display_length(&self) -> u32 {
        match self.kind {
            FieldKind::Tiny | FieldKind::Year | FieldKind::Null => 4,
            FieldKind::Short => 6,
            FieldKind::Medium => 8,
            FieldKind::Long => 11,
            FieldKind::Longlong => 20,
            _ if self.is_blob() => match self.blob_packlength() {
                1 => 255 * self.charset.mbmaxlen,
                2 => 65535 * self.charset.mbmaxlen,
                3 => 16777215 * self.charset.mbmaxlen,
                _ => u32::MAX,
            },
            _ => self.field_length,
        }
    }

    /// The most characters.
    pub fn char_length(&self) -> u32 {
        match self.kind {
            FieldKind::Vector => self.field_length,
            FieldKind::TypedArray { .. } => self.field_length / self.charset.mbmaxlen,
            _ if self.is_blob() => match self.blob_packlength() {
                1 => 255,
                2 => 65535,
                3 => 16777215,
                _ => u32::MAX,
            },
            _ => self.field_length / self.charset.mbmaxlen,
        }
    }

    pub fn max_packed_col_length(&self) -> u32 {
        match self.kind {
            FieldKind::String => 1 + (self.field_length > 255) as u32 + self.field_length,
            _ if self.is_blob() => match self.blob_packlength() {
                4 => u32::MAX,
                n => n as u32 + (1 << (n * 8)) - 1,
            },
            _ => self.pack_length(),
        }
    }

    /// `get_max_int_value`: the largest AUTO_INCREMENT.
    pub fn get_max_int_value(&self) -> u64 {
        let bits = match self.kind {
            FieldKind::Tiny => 8,
            FieldKind::Short => 16,
            FieldKind::Medium => 24,
            FieldKind::Long => 32,
            FieldKind::Longlong => 64,
            // The integers up to there have a float, a double of their own.
            FieldKind::Float { .. } => return 1 << 24,
            FieldKind::Double { .. } => return 1 << 53,
            _ => return 0,
        };
        u64::MAX >> (64 - bits + !self.is_unsigned() as u32)
    }

    /// `Field_vector::get_max_dimensions`
    pub fn get_max_dimensions(&self) -> u32 {
        self.field_length / VECTOR_PRECISION
    }

    /// `save_field_metadata`: what a replica must know of the type; the number of bytes.
    pub fn save_field_metadata(&self, out: &mut Vec<u8>) -> usize {
        let start = out.len();
        let real = self.real_type() as u8;
        match self.kind {
            FieldKind::NewDecimal { precision, .. } => out.extend([precision, self.dec]),
            FieldKind::Float { .. } | FieldKind::Double { .. } => out.push(self.pack_length() as u8),
            FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => out.push(self.dec),
            FieldKind::String => {
                out.extend([real ^ ((self.field_length & 0x300) >> 4) as u8, self.field_length as u8]);
            }
            FieldKind::Varstring { .. } => out.extend((self.field_length as u16).to_le_bytes()),
            FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => out.extend([real, packlength]),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                out.extend([(self.field_length % 8) as u8, (self.field_length / 8) as u8]);
            }
            FieldKind::TypedArray { elt_type } => {
                out.push(elt_type as u8);
                match elt_type {
                    FieldType::Varchar => out.extend(&self.field_length.to_le_bytes()[..3]),
                    FieldType::Newdecimal => {
                        let unsigned = self.is_unsigned();
                        let precision = my_decimal_length_to_precision(self.field_length, self.dec.into(), unsigned);
                        out.extend([precision as u8, self.dec]);
                    }
                    FieldType::Time2 | FieldType::Datetime2 => out.push(self.dec),
                    _ => {}
                }
            }
            _ if self.is_blob() => out.push(self.blob_packlength() as u8),
            _ => {}
        }
        out.len() - start
    }

    /// The bytes of the value on the source of replication, from its metadata.
    pub fn pack_length_from_metadata(&self, metadata: u32) -> u32 {
        let (high, low) = (metadata >> 8 & 0xff, metadata & 0xff);
        match self.kind {
            FieldKind::NewDecimal { .. } => my_decimal_get_binary_size(high, low) as u32,
            FieldKind::Time => temporal_binary_length(3, metadata),
            FieldKind::Datetime => temporal_binary_length(5, metadata),
            FieldKind::Timestamp => temporal_binary_length(4, metadata),
            FieldKind::String if metadata == 0 => self.row_pack_length(),
            FieldKind::String => ((metadata >> 4 & 0x300) ^ 0x300) + low,
            FieldKind::Enum { .. } | FieldKind::Set { .. } => low,
            FieldKind::Bit { .. } | FieldKind::BitAsChar => high + (low > 0) as u32,
            FieldKind::TypedArray { .. } => 4,
            _ if self.is_num() => self.pack_length(),
            _ => metadata,
        }
    }

    /// `compatible_field_size`: whether the type of the source is narrower, the same or wider. `exact_bits`:
    /// `TM_BIT_LEN_EXACT_F` of the event.
    pub fn compatible_field_size(&self, metadata: u32, exact_bits: bool) -> std::cmp::Ordering {
        match self.kind {
            FieldKind::NewDecimal { precision, .. } => {
                (metadata >> 8 & 0xff, metadata & 0xff).cmp(&(precision.into(), self.dec.into()))
            }
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                let bits = 8 * (metadata >> 8) + (metadata & 0xff);
                let own = self.field_length;
                if exact_bits {
                    bits.cmp(&own)
                } else {
                    bits.div_ceil(8).cmp(&own.div_ceil(8))
                }
            }
            _ => self.pack_length_from_metadata(metadata).cmp(&self.row_pack_length()),
        }
    }
}

/// NULL, and what a value that does not fit says.
impl Field {
    #[inline]
    pub fn is_nullable(&self) -> bool {
        self.null_bit != 0
    }

    /// `is_real_null`, and `is_null` without `TABLE::null_row`, which the caller knows.
    #[inline]
    pub fn is_null(&self, row: &Record) -> bool {
        if self.null_bit != 0 {
            row.buf[self.null_offset as usize] & self.null_bit != 0
        } else {
            row.state(self.field_index)
                .is_some_and(|s| s.is_tmp_nullable && s.is_tmp_null)
        }
    }

    pub fn is_tmp_nullable(&self, row: &Record) -> bool {
        row.state(self.field_index).is_some_and(|s| s.is_tmp_nullable)
    }

    /// `set_tmp_nullable`: a NOT NULL column takes NULL until `check_constraints`: a trigger may still change it.
    pub fn set_tmp_nullable(&self, row: &mut Record) {
        row.state_mut(self.field_index).is_tmp_nullable = true;
    }

    pub fn reset_tmp_nullable(&self, row: &mut Record) {
        if row.state(self.field_index).is_some() {
            row.state_mut(self.field_index).is_tmp_nullable = false;
        }
    }

    #[inline]
    pub fn set_null(&self, thd: &Thd, row: &mut Record) {
        if self.null_bit != 0 {
            row.buf[self.null_offset as usize] |= self.null_bit;
        } else if self.is_tmp_nullable(row) {
            let state = row.state_mut(self.field_index);
            state.is_tmp_null = true;
            state.check_for_truncated_fields = thd.check_for_truncated_fields;
        }
    }

    #[inline]
    pub fn set_notnull(&self, row: &mut Record) {
        if self.null_bit != 0 {
            row.buf[self.null_offset as usize] &= !self.null_bit;
        } else if self.is_tmp_nullable(row) {
            row.state_mut(self.field_index).is_tmp_null = false;
        }
    }

    /// `check_constraints`: a NULL that a NOT NULL column has still kept. `code` is the warning where it is none that is an error.
    /// Not to be called for the AUTO_INCREMENT column of an INSERT.
    pub fn check_constraints(&self, thd: &mut Thd, row: &mut Record, code: u32) -> TypeConversionStatus {
        let Some(&FieldState {
            is_tmp_null: true,
            check_for_truncated_fields,
            ..
        }) = row.state(self.field_index).filter(|_| !self.is_nullable())
        else {
            return TypeConversionStatus::Ok;
        };
        match check_for_truncated_fields {
            CheckFields::Warn => {
                self.set_warning_once(thd, row, Severity::Warning, code);
                TypeConversionStatus::Ok
            }
            CheckFields::Ignore => TypeConversionStatus::Ok,
            CheckFields::ErrorForNull => {
                let _ = thd.my_error(errors::ER_BAD_NULL_ERROR, &[(&self.field_name).into()]);
                TypeConversionStatus::ErrNullConstraintViolation
            }
        }
    }

    /// `set_warning`: about the column and the row. Returns whether nobody asks but it was more than a note.
    #[cold]
    pub fn set_warning(&self, thd: &mut Thd, level: Severity, code: u32, truncate_increment: u64) -> bool {
        if thd.check_for_truncated_fields == CheckFields::Ignore {
            return level >= Severity::Warning;
        }
        thd.num_truncated_fields += truncate_increment;
        let row = thd.da().current_row_for_condition;
        thd.push_warning(level, code, &[(&self.field_name).into(), row.into()]);
        false
    }

    /// `set_warning` for `ER_BAD_NULL_ERROR` and `ER_NO_DEFAULT_FOR_FIELD`, which an INSERT of many rows gives once.
    #[cold]
    pub fn set_warning_once(&self, thd: &mut Thd, row: &mut Record, level: Severity, code: u32) {
        let bit = match code {
            errors::ER_BAD_NULL_ERROR => 1,
            errors::ER_NO_DEFAULT_FOR_FIELD => 2,
            _ => 0,
        };
        if bit != 0 && thd.is_insert && thd.check_for_truncated_fields != CheckFields::Ignore {
            let pushed = &mut row.state_mut(self.field_index).warnings_pushed;
            if *pushed & bit != 0 {
                thd.num_truncated_fields += 1;
                return;
            }
            *pushed |= bit;
        }
        self.set_warning(thd, level, code, 1);
    }

    /// "Out of range value for column".
    #[cold]
    pub(crate) fn out_of_range(&self, thd: &mut Thd) -> TypeConversionStatus {
        self.set_warning(thd, Severity::Warning, errors::ER_WARN_DATA_OUT_OF_RANGE, 1);
        TypeConversionStatus::WarnOutOfRange
    }

    #[cold]
    pub(crate) fn truncated(&self, thd: &mut Thd) -> TypeConversionStatus {
        self.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
        TypeConversionStatus::WarnTruncated
    }

    /// "Data too long" where that will be an error, else "Data truncated".
    #[cold]
    pub(crate) fn too_long(&self, thd: &mut Thd) {
        let code = if !thd.is_ignore && thd.is_strict_mode() {
            errors::ER_DATA_TOO_LONG
        } else {
            errors::WARN_DATA_TRUNCATED
        };
        self.set_warning(thd, Severity::Warning, code, 1);
    }

    /// "Incorrect integer value: 'x' for column".
    #[cold]
    pub(crate) fn wrong_value(&self, thd: &mut Thd, type_name: &str, value: &[u8]) {
        let row = thd.da().current_row_for_condition;
        let args = [type_name.into(), value.into(), (&self.field_name).into(), row.into()];
        thd.push_warning(Severity::Warning, errors::ER_TRUNCATED_WRONG_VALUE_FOR_FIELD, &args);
    }
}

/// "Truncated incorrect INTEGER value".
#[cold]
pub(crate) fn truncated_wrong_value(thd: &mut Thd, type_name: &str, value: &[u8]) -> Result<(), Reported> {
    thd.push_warning(
        Severity::Warning,
        errors::ER_TRUNCATED_WRONG_VALUE,
        &[type_name.into(), value.into()],
    );
    thd.check_error()
}

pub(crate) fn err_conv(s: &[u8], cs: &CharsetInfo) -> ErrConvString {
    ErrConvString::from_bytes(s, cs)
}

/// The type in words, and as part of a new table.
impl Field {
    /// `sql_type`: as SHOW COLUMNS has it, in the character set of `res`.
    pub fn sql_type(&self, res: &mut SqlString) {
        let mut out = String::new();
        let (chars, length) = (self.field_length / self.charset.mbmaxlen, self.field_length);
        let text = |binary: &str, text: &str| {
            if self.has_charset() {
                text.to_owned()
            } else {
                binary.to_owned()
            }
        };
        let fraction = |name: &str| {
            if self.dec == 0 {
                name.to_owned()
            } else {
                format!("{name}({})", self.dec)
            }
        };
        match &self.kind {
            FieldKind::Tiny if length == 1 && !self.is_unsigned() && !self.is_zerofill() => out += "tinyint(1)",
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                out += match self.kind {
                    FieldKind::Tiny => "tinyint",
                    FieldKind::Short => "smallint",
                    FieldKind::Medium => "mediumint",
                    FieldKind::Long => "int",
                    _ => "bigint",
                };
                if self.is_zerofill() {
                    out += &format!("({length})");
                }
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                out += if matches!(self.kind, FieldKind::Double { .. }) {
                    "double"
                } else {
                    "float"
                };
                if self.dec != DECIMAL_NOT_SPECIFIED {
                    out += &format!("({length},{})", self.dec);
                }
            }
            FieldKind::NewDecimal { precision, .. } => out = format!("decimal({precision},{})", self.dec),
            FieldKind::Null => out += "null",
            FieldKind::Year => out += "year",
            FieldKind::Date => out += "date",
            FieldKind::Time => out = fraction("time"),
            FieldKind::Datetime => out = fraction("datetime"),
            FieldKind::Timestamp => out = fraction("timestamp"),
            FieldKind::String => out = format!("{}({chars})", text("binary", "char")),
            FieldKind::Varstring { .. } => out = format!("{}({chars})", text("varbinary", "varchar")),
            FieldKind::Blob { packlength } => {
                out += match packlength {
                    1 => "tiny",
                    2 => "",
                    3 => "medium",
                    _ => "long",
                };
                out += if self.charset == my_charset_bin { "blob" } else { "text" };
            }
            FieldKind::Json => out += "json",
            FieldKind::Geometry { geometry_type, .. } => {
                out += match geometry_type {
                    GeometryType::Geometry => "geometry",
                    GeometryType::Point => "point",
                    GeometryType::Linestring => "linestring",
                    GeometryType::Polygon => "polygon",
                    GeometryType::Multipoint => "multipoint",
                    GeometryType::Multilinestring => "multilinestring",
                    GeometryType::Multipolygon => "multipolygon",
                    GeometryType::Geometrycollection => "geomcollection",
                }
            }
            FieldKind::Vector => out = format!("vector({})", self.get_max_dimensions()),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => out = format!("bit({length})"),
            FieldKind::Enum { typelib, .. } => return self.enum_sql_type(b"enum(", typelib, true, res),
            FieldKind::Set { typelib, .. } => return self.enum_sql_type(b"set(", typelib, false, res),
            FieldKind::TypedArray { .. } => {
                self.new_conv_field().sql_type(res);
                return res.append_ascii(b" array");
            }
        }
        if self.is_num() && !matches!(self.kind, FieldKind::Year) {
            if self.is_unsigned() {
                out += " unsigned";
            }
            if self.is_zerofill() {
                out += " zerofill";
            }
        }
        res.clear();
        res.append_ascii(out.as_bytes());
    }

    fn enum_sql_type(&self, name: &[u8], typelib: &Typelib, check: bool, res: &mut SqlString) {
        res.clear();
        res.append_ascii(name);
        let mut item = SqlString::new(res.charset());
        for (i, value) in typelib.names.iter().enumerate() {
            if i > 0 {
                res.append_ascii(b",");
            }
            item.copy_converted(value, self.charset, res.charset());
            if check && res.charset().well_formed_len(item.as_bytes(), item.len()).1 {
                let hex: String = item.as_bytes().iter().map(|b| format!("{b:x}")).collect();
                res.append(format!("x'{hex}'").as_bytes());
            } else {
                append_unescaped(res.as_mut_vec(), item.as_bytes());
            }
        }
        res.append_ascii(b")");
    }

    /// `eq_def`: values of one can be copied to the other as they are.
    pub fn eq_def(&self, other: &Field) -> bool {
        if self.real_type() != other.real_type()
            || self.charset != other.charset
            || self.pack_length() != other.pack_length()
        {
            return false;
        }
        if let (Some(a), Some(b)) = (self.typelib(), other.typelib()) {
            return a.count() == b.count() && compare_type_names(self.charset, a, b);
        }
        if matches!(self.kind, FieldKind::Vector) {
            return self.max_data_length() == other.max_data_length();
        }
        // A DECIMAL that gets ZEROFILL has other text, but only for it does MySQL ask.
        let zerofill = self.is_zerofill() && !other.is_zerofill() && matches!(self.kind, FieldKind::NewDecimal { .. });
        !self.is_num() || (self.is_unsigned() == other.is_unsigned() && !zerofill && self.dec == other.dec)
    }

    /// `is_equal`: whether the column can become what ALTER TABLE wants without a change of its values.
    pub fn is_equal(&self, new: &CreateField) -> IsEqual {
        let yes = |yes| if yes { IsEqual::Yes } else { IsEqual::No };
        let same_type = new.sql_type == self.real_type();
        let same_flag = |flag| new.flags & flag == self.flags & flag;
        let same_num = same_type && same_flag(UNSIGNED_FLAG) && same_flag(AUTO_INCREMENT_FLAG);
        match &self.kind {
            FieldKind::NewDecimal { .. } => yes(same_num
                && new.max_display_width_in_bytes() == self.max_display_length() as usize
                && new.decimals == self.dec as u32),
            _ if self.is_num() => yes(same_num && new.pack_length(false) == self.pack_length() as usize),
            _ if self.is_temporal() => yes(same_type && new.decimals == self.dec as u32),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                yes(same_type && new.max_display_width_in_bytes() == self.max_display_length() as usize)
            }
            FieldKind::Enum { typelib, .. } | FieldKind::Set { typelib, .. } => {
                let known = new.interval.as_ref().is_some_and(|new_typelib| {
                    typelib.count() <= new_typelib.count() && compare_type_names(new.charset, typelib, new_typelib)
                });
                yes(same_type && known && new.pack_length(false) == self.pack_length() as usize)
            }
            FieldKind::Json => yes(same_type),
            FieldKind::TypedArray { .. } => yes(same_type),
            FieldKind::Geometry { geometry_type, .. } => yes(same_type
                && new.geom_type == *geometry_type
                && new.charset == self.charset
                && new.pack_length(false) == self.pack_length() as usize),
            FieldKind::Vector => yes(same_type
                && new.max_display_width_in_codepoints() == self.field_length as usize
                && new.charset == self.charset),
            FieldKind::Blob { .. } => {
                if new.sql_type != crate::get_blob_type_from_length(self.max_data_length() as usize)
                    || new.pack_length(false) != self.pack_length() as usize
                    || self.charset_prevents_inplace(new)
                {
                    IsEqual::No
                } else if new.charset == self.charset {
                    IsEqual::Yes
                } else {
                    IsEqual::PackLength
                }
            }
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Null => {
                let varchar = matches!(self.kind, FieldKind::Varstring { .. });
                if !same_type
                    || new.pack_length(false) < self.pack_length() as usize
                    || (new.max_display_width_in_bytes() >= 256 && self.row_pack_length() < 256)
                    || self.charset_prevents_inplace(new)
                    || (!varchar && new.max_display_width_in_codepoints() != self.char_length() as usize)
                {
                    IsEqual::No
                } else if new.charset == self.charset
                    && (!varchar || new.pack_length(false) == self.pack_length() as usize)
                {
                    IsEqual::Yes
                } else {
                    IsEqual::PackLength
                }
            }
            _ => unreachable!("numbers and times are above"),
        }
    }

    /// The bytes would not be the same text; only from utf8mb3 to utf8mb4 they are.
    fn charset_prevents_inplace(&self, new: &CreateField) -> bool {
        let (from, to) = (self.charset, new.charset);
        !my_charset_same(to, from)
            && !my_charset_same(to, my_charset_bin)
            && !(to.csname == "utf8mb4" && from.csname == "utf8mb3")
    }

    /// `new_field`: for another table, where it is in no key and has no default.
    pub fn new_field(&self) -> Field {
        let mut tmp = self.clone();
        (
            tmp.key_start,
            tmp.part_of_key,
            tmp.part_of_sortkey,
            tmp.part_of_prefixkey,
        ) = (0, 0, 0, 0);
        tmp.auto_flags = 0;
        tmp.flags &= NOT_NULL_FLAG
            | BLOB_FLAG
            | UNSIGNED_FLAG
            | ZEROFILL_FLAG
            | BINARY_FLAG
            | ENUM_FLAG
            | SET_FLAG
            | NOT_SECONDARY_FLAG;
        tmp
    }

    /// `new_key_field`: the field as a part of a key: a VARCHAR always has two length bytes, all of a BIT is together. A blob, of
    /// which a key has a prefix of `length` bytes, becomes a VARCHAR, as `store_key` has it.
    pub fn new_key_field(&self, offset: u32, null_offset: u32, null_bit: u8, length: u32) -> Field {
        let mut tmp = self.new_field();
        (tmp.offset, tmp.null_offset, tmp.null_bit) = (offset, null_offset, null_bit);
        match &mut tmp.kind {
            FieldKind::Varstring { length_bytes } => *length_bytes = 2,
            FieldKind::Bit {
                bit_len,
                bit_ofs,
                bit_offset,
            } => {
                (*bit_ofs, *bit_offset) = (0, offset);
                tmp.offset += (*bit_len > 0) as u32;
            }
            FieldKind::Blob { .. } | FieldKind::Geometry { .. } => {
                tmp.kind = FieldKind::Varstring { length_bytes: 2 };
                tmp.field_length = length;
                tmp.flags &= !BLOB_FLAG;
            }
            _ => {}
        }
        tmp
    }

    /// The field that `Field_typed_array::init` makes for an element of the array.
    pub(crate) fn new_conv_field(&self) -> Field {
        let field_type = self.real_type();
        let mut field = crate::make_field(
            &crate::FieldDefinition {
                field_type,
                field_length: self.field_length,
                charset: self.charset,
                field_name: &self.field_name,
                is_unsigned: self.is_unsigned(),
                decimals: self.dec.into(),
                is_nullable: true,
                ..Default::default()
            },
            crate::FieldPlace {
                offset: 1,
                ..Default::default()
            },
        )
        .expect("a type of an array");
        if let FieldKind::NewDecimal { keep_precision, .. } = &mut field.kind {
            *keep_precision = true;
        }
        field
    }
}

fn compare_type_names(cs: &CharsetInfo, a: &Typelib, b: &Typelib) -> bool {
    a.names
        .iter()
        .zip(&b.names)
        .all(|(a, b)| cs.strnncoll(a, b, false) == 0)
}

/// `append_unescaped`: a string in quotes, as SHOW CREATE TABLE has it.
pub fn append_unescaped(res: &mut Vec<u8>, s: &[u8]) {
    res.push(b'\'');
    for &c in s {
        match c {
            0 => res.extend(b"\\0"),
            b'\n' => res.extend(b"\\n"),
            b'\r' => res.extend(b"\\r"),
            b'\\' => res.extend(b"\\\\"),
            b'\'' => res.extend(b"''"),
            _ => res.push(c),
        }
    }
    res.push(b'\'');
}
