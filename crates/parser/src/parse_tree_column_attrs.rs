// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_column_attrs.h.

//! The type of a column.

use crate::lex_string::LexString;
use crate::parse_location::Pos;
use strings::{CharsetInfo, my_charset_bin};

/// `enum_field_types`, those that a statement can ask for; the numbers are MySQL's.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[repr(u8)]
pub enum FieldTypes {
    Tiny = 1,
    Short = 2,
    Long = 3,
    Float = 4,
    Double = 5,
    Longlong = 8,
    Int24 = 9,
    Date = 10,
    Year = 13,
    Varchar = 15,
    Bit = 16,
    Timestamp2 = 17,
    Datetime2 = 18,
    Time2 = 19,
    Vector = 242,
    Json = 245,
    Newdecimal = 246,
    Enum = 247,
    Set = 248,
    TinyBlob = 249,
    MediumBlob = 250,
    LongBlob = 251,
    Blob = 252,
    String = 254,
    Geometry = 255,
}

// Flags of a field, by their names and values in `include/mysql_com.h`.
pub const NOT_NULL_FLAG: u32 = 1;
pub const UNSIGNED_FLAG: u32 = 32;
pub const ZEROFILL_FLAG: u32 = 64;
pub const AUTO_INCREMENT_FLAG: u32 = 512;
pub const UNIQUE_FLAG: u32 = 65536;
pub const BINCMP_FLAG: u32 = 131072;

/// `Field::geometry_type`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum GeometryType {
    #[default]
    Geometry = 0,
    Point = 1,
    Linestring = 2,
    Polygon = 3,
    Multipoint = 4,
    Multilinestring = 5,
    Multipolygon = 6,
    Geometrycollection = 7,
}

/// `PT_type` and all classes made from it: what their methods return.
#[derive(Clone, Debug)]
pub struct PtType {
    pub pos: Pos,
    pub field_type: FieldTypes,
    /// `get_type_flags()`. `contextualize()` of a `TIMESTAMP` adds `NOT_NULL_FLAG` without `explicit_defaults_for_timestamp`.
    pub type_flags: u32,
    pub length: Option<LexString>,
    pub dec: Option<LexString>,
    pub charset: Option<&'static CharsetInfo>,
    pub uint_geom_type: GeometryType,
    /// The values of an `ENUM` or `SET`, in `collation_connection`, or `my_charset_bin` for one in hexadecimal or binary form.
    pub interval_list: Vec<crate::parse_tree_items::PtString>,
    /// `SERIAL`
    pub is_serial_type: bool,
}

impl PtType {
    pub(crate) fn new(pos: Pos, field_type: FieldTypes) -> Box<PtType> {
        Box::new(PtType {
            pos,
            field_type,
            type_flags: 0,
            length: None,
            dec: None,
            charset: None,
            uint_geom_type: GeometryType::Geometry,
            interval_list: Vec::new(),
            is_serial_type: false,
        })
    }

    /// `PT_char_type`, `PT_blob_type`, `PT_enum_type_tmpl`
    pub(crate) fn text(
        pos: Pos,
        field_type: FieldTypes,
        length: Option<LexString>,
        charset: CharsetWithOptBinary,
    ) -> Box<PtType> {
        let mut t = PtType::new(pos, field_type);
        t.length = length;
        t.charset = charset.charset;
        t.type_flags = if charset.force_binary { BINCMP_FLAG } else { 0 };
        t
    }

    pub(crate) fn sized(pos: Pos, field_type: FieldTypes, length: Option<LexString>) -> Box<PtType> {
        PtType::text(pos, field_type, length, CharsetWithOptBinary::default())
    }

    /// `PT_vector_type`: the length counts bytes.
    pub(crate) fn vector(pos: Pos, length: Option<LexString>) -> Box<PtType> {
        // `atoi`, and a product that wraps around.
        let number: u32 = length.map_or(2048, |length| {
            (mysys::my_strtoll10::my_strtoll10(&length).value as u64).min(i64::MAX as u64) as u32
        });
        let bytes = number.wrapping_mul(size_of::<f32>() as u32);
        PtType::bytes(pos, FieldTypes::Vector, Some(bytes.to_string().as_str().into()))
    }

    /// `PT_time_type`, `PT_timestamp_type`
    pub(crate) fn temporal(pos: Pos, field_type: FieldTypes, dec: Option<LexString>) -> Box<PtType> {
        let mut t = PtType::new(pos, field_type);
        t.dec = dec;
        t
    }

    pub(crate) fn serial(pos: Pos) -> Box<PtType> {
        let mut t = PtType::new(pos, FieldTypes::Longlong);
        t.type_flags = AUTO_INCREMENT_FLAG | NOT_NULL_FLAG | UNSIGNED_FLAG | UNIQUE_FLAG;
        t.is_serial_type = true;
        t
    }

    /// The same for bytes.
    pub(crate) fn bytes(pos: Pos, field_type: FieldTypes, length: Option<LexString>) -> Box<PtType> {
        PtType::text(pos, field_type, length, Some(my_charset_bin).into())
    }

    /// `PT_spacial_type`
    pub(crate) fn spatial(pos: Pos, geo_type: GeometryType) -> Box<PtType> {
        let mut t = PtType::bytes(pos, FieldTypes::Geometry, None);
        t.uint_geom_type = geo_type;
        t
    }
}

/// `CHARACTER SET x`, or `BINARY` alone: the binary collation of the character set that applies.
#[derive(Clone, Copy, Debug, Default)]
pub struct CharsetWithOptBinary {
    pub charset: Option<&'static CharsetInfo>,
    pub force_binary: bool,
}

impl From<Option<&'static CharsetInfo>> for CharsetWithOptBinary {
    fn from(charset: Option<&'static CharsetInfo>) -> Self {
        CharsetWithOptBinary {
            charset,
            force_binary: false,
        }
    }
}

/// The numbers in `(length, dec)`.
#[derive(Clone, Debug, Default)]
pub struct Precision {
    pub length: Option<LexString>,
    pub dec: Option<LexString>,
}
