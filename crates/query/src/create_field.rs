// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_column_attrs.h (PT_type and what is made from it), sql/create_field.cc.

//! Columns from the types of the parse tree.

use handler::{CreateField, FieldType, GeometryType, HiddenType};
use parser::{FieldTypes, PtType};
use session::{Reported, Thd};
use strings::{CharsetInfo, SqlString};

pub fn field_type(t: FieldTypes) -> FieldType {
    match t {
        FieldTypes::Tiny => FieldType::Tiny,
        FieldTypes::Short => FieldType::Short,
        FieldTypes::Long => FieldType::Long,
        FieldTypes::Float => FieldType::Float,
        FieldTypes::Double => FieldType::Double,
        FieldTypes::Longlong => FieldType::Longlong,
        FieldTypes::Int24 => FieldType::Int24,
        FieldTypes::Date => FieldType::Date,
        FieldTypes::Year => FieldType::Year,
        FieldTypes::Varchar => FieldType::Varchar,
        FieldTypes::Bit => FieldType::Bit,
        FieldTypes::Timestamp2 => FieldType::Timestamp2,
        FieldTypes::Datetime2 => FieldType::Datetime2,
        FieldTypes::Time2 => FieldType::Time2,
        FieldTypes::Vector => FieldType::Vector,
        FieldTypes::Json => FieldType::Json,
        FieldTypes::Newdecimal => FieldType::Newdecimal,
        FieldTypes::Enum => FieldType::Enum,
        FieldTypes::Set => FieldType::Set,
        FieldTypes::TinyBlob => FieldType::TinyBlob,
        FieldTypes::MediumBlob => FieldType::MediumBlob,
        FieldTypes::LongBlob => FieldType::LongBlob,
        FieldTypes::Blob => FieldType::Blob,
        FieldTypes::String => FieldType::String,
        FieldTypes::Geometry => FieldType::Geometry,
    }
}

pub fn geometry_type(t: parser::GeometryType) -> GeometryType {
    match t {
        parser::GeometryType::Geometry => GeometryType::Geometry,
        parser::GeometryType::Point => GeometryType::Point,
        parser::GeometryType::Linestring => GeometryType::Linestring,
        parser::GeometryType::Polygon => GeometryType::Polygon,
        parser::GeometryType::Multipoint => GeometryType::Multipoint,
        parser::GeometryType::Multilinestring => GeometryType::Multilinestring,
        parser::GeometryType::Multipolygon => GeometryType::Multipolygon,
        parser::GeometryType::Geometrycollection => GeometryType::Geometrycollection,
    }
}

/// `Create_field::init` of a column that is no column of a stored table. The values of an ENUM or SET are `interval_list` still.
pub fn field_of_type(
    thd: &mut Thd,
    name: &str,
    t: &PtType,
    charset: Option<&'static CharsetInfo>,
    is_explicit_collation: bool,
) -> Result<CreateField, Reported> {
    let string = |s: &parser::PtString| SqlString::from_bytes(&s.str, s.charset);
    CreateField::init(
        thd,
        name,
        field_type(t.field_type),
        t.length.as_deref(),
        t.dec.as_deref(),
        t.type_flags,
        None,
        false,
        false,
        b"",
        None,
        t.interval_list.iter().map(string).collect(),
        charset,
        is_explicit_collation,
        geometry_type(t.uint_geom_type),
        None,
        None,
        None,
        None,
        HiddenType::Visible,
        false,
    )
}
