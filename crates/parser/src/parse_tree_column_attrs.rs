// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_column_attrs.h.

//! The type of a column, and what stands behind it.

use crate::error::{ErrorArg, Message, Reported};
use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_ddl::{PtCheckConstraint, StorageMedia, merge_charset_and_collation};
use crate::parse_tree_items::Expr;
use crate::reported;
use crate::sp_name::sp_check_name;
use crate::sql_parse::Parser;
use errors::*;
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

/// `PT_field_def`, `PT_generated_field_def`
#[derive(Clone, Debug)]
pub struct PtFieldDef {
    pub pos: Pos,
    pub type_node: PtType,
    /// `AS (expr) VIRTUAL`
    pub generated: Option<PtGenerated>,
    /// In the order of the text. Of two of a kind the last one counts: `effective_attrs`.
    pub attrs: Vec<PtColumnAttr>,
}

#[derive(Clone, Debug)]
pub struct PtGenerated {
    pub expr: Expr,
    /// `Virtual_or_stored`
    pub is_stored: bool,
}

/// `column_format_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnFormatType {
    Default,
    Fixed,
    Dynamic,
}

/// `PT_column_attr_base`
#[derive(Clone, Debug)]
pub struct PtColumnAttr {
    pub pos: Pos,
    pub kind: ColumnAttrKind,
}

/// The classes made from `PT_column_attr_base`.
#[derive(Clone, Debug)]
pub enum ColumnAttrKind {
    Null,
    NotNull,
    /// `NOT SECONDARY`
    Secondary,
    Default(Expr),
    /// `DEFAULT (expr)`
    GeneratedDefaultVal(Expr),
    MaskingPolicyName(LexString),
    /// `ON UPDATE NOW(n)`
    OnUpdate {
        precision: u8,
    },
    AutoIncrement,
    SerialDefaultValue,
    PrimaryKey,
    UniqueKey,
    Comment(LexString),
    Collate(&'static CharsetInfo),
    ColumnFormat(ColumnFormatType),
    StorageMedia(StorageMedia),
    Srid(u32),
    CheckConstraint(PtCheckConstraint),
    /// `PT_constraint_enforcement_attr`: never in a list, the check before it takes it.
    ConstraintEnforcement(bool),
    EngineAttribute(LexString),
    SecondaryEngineAttribute(LexString),
    ExternalFormat(LexString),
    Visibility(bool),
}

impl ColumnAttrKind {
    /// `PT_field_def_base::is_overridden`: a later attribute of the kind replaces it.
    fn can_be_overridden(&self) -> bool {
        use ColumnAttrKind::*;
        // Those of engines add up, checks too; two collations are an error.
        !matches!(
            self,
            EngineAttribute(_) | SecondaryEngineAttribute(_) | ExternalFormat(_) | CheckConstraint(_) | Collate(_)
        )
    }
}

impl PtFieldDef {
    /// The attributes that `contextualize_attrs` applies, in their order.
    pub fn effective_attrs(&self) -> impl Iterator<Item = &PtColumnAttr> {
        self.attrs.iter().enumerate().filter_map(|(i, attr)| {
            let same = |later: &PtColumnAttr| {
                std::mem::discriminant(&later.kind) == std::mem::discriminant(&attr.kind)
                    && attr.kind.can_be_overridden()
            };
            (!self.attrs[i + 1..].iter().any(same)).then_some(attr)
        })
    }
}

/// `column_attribute_list: column_attribute_list column_attribute`: `[NOT] ENFORCED` belongs to the `CHECK` before it.
pub(crate) fn add_column_attr(p: &Parser, list: &mut Vec<PtColumnAttr>, attr: PtColumnAttr) -> Result<(), Reported> {
    match (attr.kind, list.last_mut()) {
        (ColumnAttrKind::ConstraintEnforcement(enforced), Some(last)) => match &mut last.kind {
            ColumnAttrKind::CheckConstraint(check) => check.is_enforced = enforced,
            _ => return Err(p.syntax_error_at(attr.pos)),
        },
        (ColumnAttrKind::ConstraintEnforcement(_), None) => return Err(p.syntax_error_at(attr.pos)),
        (kind, _) => list.push(PtColumnAttr { pos: attr.pos, kind }),
    }
    Ok(())
}

impl Parser<'_> {
    /// `PT_field_def_base::do_contextualize`: what it refuses.
    pub(crate) fn check_field_def(&self, field_def: &PtFieldDef) -> Result<(), Reported> {
        let mut charset = field_def.type_node.charset;
        let mut has_explicit_collation = false;
        for attr in field_def.effective_attrs() {
            if field_def.generated.is_some() {
                let what = match attr.kind {
                    ColumnAttrKind::Default(_) | ColumnAttrKind::GeneratedDefaultVal(_) => "DEFAULT",
                    ColumnAttrKind::OnUpdate { .. } => "ON UPDATE",
                    ColumnAttrKind::AutoIncrement => "AUTO_INCREMENT",
                    ColumnAttrKind::SerialDefaultValue => "SERIAL DEFAULT VALUE",
                    ColumnAttrKind::ColumnFormat(_) => "COLUMN_FORMAT",
                    ColumnAttrKind::StorageMedia(_) => "STORAGE",
                    _ => "",
                };
                if !what.is_empty() {
                    return Err(reported!(ER_WRONG_USAGE, what, "generated column"));
                }
            }
            match &attr.kind {
                ColumnAttrKind::MaskingPolicyName(name) => sp_check_name(name)?,
                ColumnAttrKind::Collate(_) if has_explicit_collation => {
                    let message = Message::new(ER_INVALID_MULTIPLE_CLAUSES, vec!["COLLATE".into()]);
                    let text = ErrorArg::Message(Box::new(message));
                    return Err(self.lip.parse_error_at(attr.pos.raw.start, text));
                }
                ColumnAttrKind::Collate(collation) => {
                    charset = Some(merge_charset_and_collation(charset, collation)?);
                    has_explicit_collation = true;
                }
                _ => {}
            }
        }
        Ok(())
    }
}
