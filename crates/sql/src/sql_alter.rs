// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_alter.cc, sql/sql_alter.h, sql/key_spec.cc, sql/key_spec.h, sql/sql_parse.cc
// (Alter_info::add_field), sql/parse_tree_nodes.cc and sql/parse_tree_column_attrs.h (do_contextualize of what CREATE and ALTER
// TABLE are made of).

//! What a statement says of a table: `Alter_info` and `HA_CREATE_INFO`, from its tree.

use crate::handler::ha_resolve_by_name;
use crate::sql_table::PRIMARY_KEY_NAME;
use crate::table::{NAME_CHAR_LEN, TableName, check_and_convert_db_name, check_table_name, lower_case};
use crate::value_generator::{DefaultLiteral, Source, StatementItems};
use errors::*;
use handler::*;
use item::ItemId;
use parser::{
    ColumnAttrKind, ColumnFormatType, FieldTypes, FkMatchOpt, FkOption, HaKeyAlg, KeyType, LexString,
    PtCheckConstraint, PtColumnDef, PtCreateTableOption, PtFieldDef, PtForeignKeyDefinition, PtIndexOption,
    PtInlineIndexDefinition, PtKeyPartSpecification, PtTableConstraintDef, PtTableElement, StorageMedia, TernaryOption,
};
use session::sql_mode::MODE_NO_ENGINE_SUBSTITUTION;
use session::{GLOBAL, Reported, Severity, Thd};
use strings::{CharsetInfo, SqlString};

// `HA_CREATE_USED_…`: what the statement names.
pub const HA_CREATE_USED_AUTO: u64 = 1;
pub const HA_CREATE_USED_CHARSET: u64 = 1 << 8;
pub const HA_CREATE_USED_DEFAULT_CHARSET: u64 = 1 << 9;
pub const HA_CREATE_USED_ROW_FORMAT: u64 = 1 << 15;
pub const HA_CREATE_USED_COMMENT: u64 = 1 << 16;
pub const HA_CREATE_USED_PACK_KEYS: u64 = 1 << 7;
pub const HA_CREATE_USED_MAX_ROWS: u64 = 1 << 5;
pub const HA_CREATE_USED_MIN_ROWS: u64 = 1 << 4;
pub const HA_CREATE_USED_AVG_ROW_LENGTH: u64 = 1 << 6;
pub const HA_CREATE_USED_ENGINE: u64 = 1 << 12;
pub const HA_CREATE_USED_CHECKSUM: u64 = 1 << 13;
pub const HA_CREATE_USED_DELAY_KEY_WRITE: u64 = 1 << 14;
pub const HA_CREATE_USED_PASSWORD: u64 = 1 << 17;
pub const HA_CREATE_USED_CONNECTION: u64 = 1 << 18;
pub const HA_CREATE_USED_KEY_BLOCK_SIZE: u64 = 1 << 19;
pub const HA_CREATE_USED_TABLESPACE: u64 = 1 << 25;
pub const HA_CREATE_USED_STATS_PERSISTENT: u64 = 1 << 22;
pub const HA_CREATE_USED_STATS_AUTO_RECALC: u64 = 1 << 23;
pub const HA_CREATE_USED_STATS_SAMPLE_PAGES: u64 = 1 << 24;
pub const HA_CREATE_USED_COMPRESS: u64 = 1 << 26;
pub const HA_CREATE_USED_ENCRYPT: u64 = 1 << 27;
pub const HA_CREATE_USED_SECONDARY_ENGINE: u64 = 1 << 29;
pub const HA_CREATE_USED_DATADIR: u64 = 1 << 10;
pub const HA_CREATE_USED_INDEXDIR: u64 = 1 << 11;
pub const HA_CREATE_USED_DEFAULT_COLLATE: u64 = 1 << 28;
pub const HA_CREATE_USED_AUTOEXTEND_SIZE: u64 = 1 << 35;

/// `HA_LEX_CREATE_TMP_TABLE` in `HaCreateInfo::options`
pub const HA_LEX_CREATE_TMP_TABLE: u32 = 1;

// `Alter_info::Alter_info_flag`
pub const ALTER_ADD_COLUMN: u64 = 1;
pub const ALTER_DROP_COLUMN: u64 = 1 << 1;
pub const ALTER_CHANGE_COLUMN: u64 = 1 << 2;
pub const ALTER_ADD_INDEX: u64 = 1 << 3;
pub const ALTER_DROP_INDEX: u64 = 1 << 4;
pub const ALTER_RENAME: u64 = 1 << 5;
pub const ALTER_ORDER: u64 = 1 << 6;
pub const ALTER_OPTIONS: u64 = 1 << 7;
pub const ALTER_CHANGE_COLUMN_DEFAULT: u64 = 1 << 8;
pub const ALTER_KEYS_ONOFF: u64 = 1 << 9;
pub const ALTER_RECREATE: u64 = 1 << 10;
pub const ALTER_COLUMN_ORDER: u64 = 1 << 21;
pub const ADD_FOREIGN_KEY: u64 = 1 << 22;
pub const DROP_FOREIGN_KEY: u64 = 1 << 23;
pub const ALTER_RENAME_INDEX: u64 = 1 << 24;
pub const ALTER_INDEX_VISIBILITY: u64 = 1 << 25;
pub const ADD_CHECK_CONSTRAINT: u64 = 1 << 27;
pub const DROP_CHECK_CONSTRAINT: u64 = 1 << 28;
pub const ENFORCE_CHECK_CONSTRAINT: u64 = 1 << 29;
pub const SUSPEND_CHECK_CONSTRAINT: u64 = 1 << 30;
pub const DROP_ANY_CONSTRAINT: u64 = 1 << 31;
pub const ALTER_COLUMN_VISIBILITY: u64 = 1 << 34;
pub const ANY_ENGINE_ATTRIBUTE: u64 = 1 << 33;

/// `HA_CREATE_INFO`, with what only the server reads.
#[derive(Clone, Debug, Default)]
pub struct CreateInfo {
    pub info: HaCreateInfo,
    /// `HA_STATS_AUTO_RECALC_…`
    pub stats_auto_recalc: u8,
    /// `HA_SM_…`
    pub storage_media: u8,
    pub secondary_load: bool,
    pub autoextend_size: u64,
    /// The bits before the values of a row.
    pub null_bits: u32,
    /// How many of the last columns come from a SELECT.
    pub select_field_count: usize,
}

impl CreateInfo {
    pub fn uses(&self, what: u64) -> bool {
        self.info.used_fields & what != 0
    }

    pub fn is_temporary(&self) -> bool {
        self.info.options & HA_LEX_CREATE_TMP_TABLE != 0
    }

    /// The engine, once it is chosen.
    pub fn hton(&self) -> &std::sync::Arc<dyn Handlerton> {
        self.info.db_type.as_ref().expect("the engine has been chosen")
    }
}

/// `Key_part_spec`: a part of a key as the statement has it.
#[derive(Clone, Debug)]
pub struct KeyPartSpec {
    /// Empty until a functional part has its hidden column.
    pub field_name: String,
    /// In characters; 0 is the whole column.
    pub prefix_length: u32,
    pub is_ascending: bool,
    /// ASC or DESC is written.
    pub is_explicit: bool,
    pub expression: Option<ItemId>,
}

impl KeyPartSpec {
    pub fn column(name: &str, prefix_length: u32) -> KeyPartSpec {
        KeyPartSpec {
            field_name: name.into(),
            prefix_length,
            is_ascending: true,
            is_explicit: false,
            expression: None,
        }
    }

    /// `operator==`
    fn is(&self, other: &KeyPartSpec) -> bool {
        self.prefix_length == other.prefix_length
            && self.is_ascending == other.is_ascending
            && crate::table::same_ident(&self.field_name, &other.field_name)
    }
}

/// `KEY_CREATE_INFO`
#[derive(Clone, Debug)]
pub struct KeyCreateInfo {
    pub algorithm: KeyAlgorithm,
    pub is_algorithm_explicit: bool,
    pub block_size: u32,
    pub parser_name: Option<String>,
    pub comment: Vec<u8>,
    pub is_visible: bool,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
}

impl Default for KeyCreateInfo {
    fn default() -> KeyCreateInfo {
        KeyCreateInfo {
            algorithm: KeyAlgorithm::SeSpecific,
            is_algorithm_explicit: false,
            block_size: 0,
            parser_name: None,
            comment: Vec::new(),
            is_visible: true,
            engine_attribute: Vec::new(),
            secondary_engine_attribute: Vec::new(),
        }
    }
}

/// `Foreign_key_spec`
#[derive(Clone, Debug)]
pub struct ForeignKeyInfo {
    pub ref_db: String,
    pub ref_table: String,
    /// As they are written, for `lower_case_table_names` = 2.
    pub orig_ref_db: String,
    pub orig_ref_table: String,
    pub ref_columns: Vec<String>,
    pub delete_opt: FkOption,
    pub update_opt: FkOption,
    pub match_opt: FkMatchOpt,
}

/// `Key_spec`
#[derive(Clone, Debug)]
pub struct KeySpec {
    /// Of a foreign key it means nothing.
    pub key_type: KeyType,
    pub name: Option<String>,
    pub key_create_info: KeyCreateInfo,
    /// The server made it for a foreign key.
    pub generated: bool,
    pub check_for_duplicate_indexes: bool,
    pub columns: Vec<KeyPartSpec>,
    /// `KEYTYPE_FOREIGN`
    pub foreign: Option<ForeignKeyInfo>,
}

impl KeySpec {
    pub fn new(key_type: KeyType, name: Option<String>, columns: Vec<KeyPartSpec>) -> KeySpec {
        KeySpec {
            key_type,
            name,
            key_create_info: KeyCreateInfo::default(),
            generated: false,
            check_for_duplicate_indexes: true,
            columns,
            foreign: None,
        }
    }

    pub fn is_foreign(&self) -> bool {
        self.foreign.is_some()
    }
}

/// `foreign_key_prefix`: `false` if one of the two is made for a foreign key and the other serves for it.
pub fn foreign_key_prefix<'a>(mut a: &'a KeySpec, mut b: &'a KeySpec) -> bool {
    if a.generated {
        if b.generated && a.columns.len() > b.columns.len() {
            (a, b) = (b, a);
        }
    } else {
        if !b.generated {
            return true;
        }
        (a, b) = (b, a);
    }
    a.columns.len() > b.columns.len() || !a.columns.iter().zip(&b.columns).all(|(x, y)| x.is(y))
}

/// `Sql_check_constraint_spec`
#[derive(Clone, Debug)]
pub struct CheckConstraintSpec {
    /// Empty until one is made up.
    pub name: String,
    pub check_expr: ItemId,
    pub is_enforced: bool,
    /// The column that the constraint stands at.
    pub column_name: Option<String>,
}

/// `Alter_drop::drop_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropType {
    Key,
    Column,
    ForeignKey,
    CheckConstraint,
    AnyConstraint,
}

/// `Alter_column`: a change of a column that is not a new definition.
pub enum AlterColumn {
    SetDefault(parser::Expr),
    DropDefault,
    Visible(bool),
    MaskingPolicy(Option<String>),
}

/// `Alter_info`: columns, keys and checks to make, and what ALTER TABLE does to those there are.
#[derive(Default)]
pub struct AlterInfo {
    pub create_list: Vec<CreateField>,
    pub key_list: Vec<KeySpec>,
    pub check_constraint_spec_list: Vec<CheckConstraintSpec>,
    /// The expressions of generated columns and defaults, by the name of their column.
    pub generators: Vec<(String, ItemId, Source)>,
    pub flags: u64,
    pub drop_list: Vec<(DropType, String)>,
    pub alter_list: Vec<(String, AlterColumn)>,
    pub alter_rename_key_list: Vec<(String, String)>,
    pub alter_rename_column_list: Vec<(String, String)>,
    pub alter_index_visibility_list: Vec<(String, bool)>,
    pub alter_constraint_enforcement_list: Vec<(DropType, String, bool)>,
}

fn text(s: &[u8]) -> String {
    String::from_utf8_lossy(s).into_owned()
}

/// `check_string_char_length(name, "", NAME_CHAR_LEN)`: `ER_TOO_LONG_IDENT`.
pub fn check_ident_length(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    if name.chars().count() > NAME_CHAR_LEN {
        return Err(thd.my_error(ER_TOO_LONG_IDENT, &[name.into()]));
    }
    Ok(())
}

fn algorithm(alg: HaKeyAlg) -> KeyAlgorithm {
    match alg {
        HaKeyAlg::Btree => KeyAlgorithm::Btree,
        HaKeyAlg::Rtree => KeyAlgorithm::Rtree,
        HaKeyAlg::Hash => KeyAlgorithm::Hash,
    }
}

pub(crate) fn field_type(t: FieldTypes) -> FieldType {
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

pub(crate) fn geometry_type(t: parser::GeometryType) -> GeometryType {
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

/// `real_type_with_now_as_default`, `real_type_with_now_on_update`
fn real_type_with_now(t: FieldType) -> bool {
    matches!(
        t,
        FieldType::Timestamp | FieldType::Timestamp2 | FieldType::Datetime | FieldType::Datetime2
    )
}

/// `PT_field_def_base` after its attributes.
pub(crate) struct FieldDef {
    node: parser::PtType,
    /// The expression of a generated column, and whether it is stored.
    generated: Option<(ItemId, bool)>,
    type_flags: u32,
    charset: Option<&'static CharsetInfo>,
    has_explicit_collation: bool,
    comment: Vec<u8>,
    default_value: Option<parser::Expr>,
    default_val_expr: Option<ItemId>,
    on_update: Option<u8>,
    masking_policy: Option<Box<str>>,
    srid: Option<u32>,
    checks: Vec<PtCheckConstraint>,
    engine_attribute: Vec<u8>,
    secondary_engine_attribute: Vec<u8>,
}

impl AlterInfo {
    /// `PT_table_element::contextualize`. `table` is the one that is made.
    pub fn add_element(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        table: &TableName,
        element: PtTableElement,
    ) -> Result<(), Reported> {
        match element {
            PtTableElement::Column(column) => self.add_column(thd, items, table, *column),
            PtTableElement::Constraint(constraint) => self.add_constraint(thd, items, table, *constraint),
        }
    }

    /// `PT_column_def::do_contextualize`
    pub fn add_column(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        table: &TableName,
        column: PtColumnDef,
    ) -> Result<(), Reported> {
        let name = text(&column.field_ident);
        let after = match column.opt_place {
            parser::OptPlace::None => None,
            parser::OptPlace::First => Some(String::new()),
            parser::OptPlace::After(name) => Some(text(&name)),
        };
        let mut foreign_key = column.opt_column_constraint;
        // The attributes are read first, then REFERENCES, then the column is added.
        let field = self.read_field_def(thd, items, &name, column.field_def)?;
        if let Some(fk) = foreign_key.take() {
            self.add_foreign_key(thd, table, *fk, Some(&name))?;
        }
        self.add_field(thd, items, &name, field, None, after)
    }

    pub fn add_constraint(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        table: &TableName,
        constraint: PtTableConstraintDef,
    ) -> Result<(), Reported> {
        match constraint {
            PtTableConstraintDef::InlineIndex(index) => self.add_inline_index(thd, items, index),
            PtTableConstraintDef::ForeignKey(fk) => self.add_foreign_key(thd, table, fk, None),
            PtTableConstraintDef::Check(check) => self.add_check(thd, items, check, None),
        }
    }

    /// `PT_check_constraint::do_contextualize`
    fn add_check(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        check: PtCheckConstraint,
        column_name: Option<&str>,
    ) -> Result<(), Reported> {
        let check_expr = items.itemize(thd, check.check_expr)?;
        self.check_constraint_spec_list.push(CheckConstraintSpec {
            name: check.name.as_deref().map(text).unwrap_or_default(),
            check_expr,
            is_enforced: check.is_enforced,
            column_name: column_name.map(Into::into),
        });
        self.flags |= ADD_CHECK_CONSTRAINT;
        Ok(())
    }

    /// `PT_field_def_base::do_contextualize`, `contextualize_attrs`
    pub(crate) fn read_field_def(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        name: &str,
        def: PtFieldDef,
    ) -> Result<FieldDef, Reported> {
        let node = def.type_node;
        let mut f = FieldDef {
            type_flags: node.type_flags,
            charset: node.charset,
            node,
            generated: None,
            has_explicit_collation: false,
            comment: Vec::new(),
            default_value: None,
            default_val_expr: None,
            on_update: None,
            masking_policy: None,
            srid: None,
            checks: Vec::new(),
            engine_attribute: Vec::new(),
            secondary_engine_attribute: Vec::new(),
        };
        if f.node.field_type == FieldTypes::Timestamp2 && !thd.variables.explicit_defaults_for_timestamp {
            f.type_flags |= NOT_NULL_FLAG;
        }
        let mut last = Vec::with_capacity(def.attrs.len());
        for (i, attr) in def.attrs.iter().enumerate() {
            let kind = std::mem::discriminant(&attr.kind);
            let later = def.attrs[i + 1..]
                .iter()
                .any(|a| std::mem::discriminant(&a.kind) == kind);
            let adds_up = matches!(
                attr.kind,
                ColumnAttrKind::EngineAttribute(_)
                    | ColumnAttrKind::SecondaryEngineAttribute(_)
                    | ColumnAttrKind::ExternalFormat(_)
                    | ColumnAttrKind::CheckConstraint(_)
                    | ColumnAttrKind::Collate(_)
            );
            last.push(adds_up || !later);
        }
        let mut last = last.into_iter();
        let attrs = def.attrs.into_iter().filter(|_| last.next().unwrap_or(true));
        for attr in attrs.collect::<Vec<_>>() {
            match attr.kind {
                ColumnAttrKind::Null => f.type_flags = f.type_flags & !NOT_NULL_FLAG | EXPLICIT_NULL_FLAG,
                ColumnAttrKind::NotNull => f.type_flags |= NOT_NULL_FLAG,
                ColumnAttrKind::Secondary => f.type_flags |= NOT_SECONDARY_FLAG,
                ColumnAttrKind::Default(expr) => f.default_value = Some(expr),
                ColumnAttrKind::GeneratedDefaultVal(expr) => f.default_val_expr = Some(items.itemize(thd, expr)?),
                ColumnAttrKind::MaskingPolicyName(policy) => f.masking_policy = Some(text(&policy).into()),
                ColumnAttrKind::OnUpdate { precision } => f.on_update = Some(precision),
                ColumnAttrKind::AutoIncrement => f.type_flags |= AUTO_INCREMENT_FLAG | NOT_NULL_FLAG,
                ColumnAttrKind::SerialDefaultValue => {
                    f.type_flags |= AUTO_INCREMENT_FLAG | NOT_NULL_FLAG | UNIQUE_FLAG;
                    self.flags |= ALTER_ADD_INDEX;
                }
                ColumnAttrKind::PrimaryKey => {
                    f.type_flags |= PRI_KEY_FLAG | NOT_NULL_FLAG;
                    self.flags |= ALTER_ADD_INDEX;
                }
                ColumnAttrKind::UniqueKey => {
                    f.type_flags |= UNIQUE_KEY_FLAG;
                    self.flags |= ALTER_ADD_INDEX;
                }
                ColumnAttrKind::Comment(comment) => f.comment = comment.to_vec(),
                ColumnAttrKind::Collate(collation) => {
                    f.charset = Some(collation);
                    f.has_explicit_collation = true;
                }
                ColumnAttrKind::ColumnFormat(format) => {
                    let format = match format {
                        ColumnFormatType::Default => 0,
                        ColumnFormatType::Fixed => 1,
                        ColumnFormatType::Dynamic => 2,
                    };
                    f.type_flags |= format << FIELD_FLAGS_COLUMN_FORMAT;
                }
                ColumnAttrKind::StorageMedia(media) => {
                    f.type_flags |= u32::from(storage_media(media)) << FIELD_FLAGS_STORAGE_MEDIA;
                }
                ColumnAttrKind::Srid(srid) => f.srid = Some(srid),
                ColumnAttrKind::CheckConstraint(check) => f.checks.push(check),
                ColumnAttrKind::EngineAttribute(value) => {
                    f.engine_attribute = value.to_vec();
                    self.flags |= ANY_ENGINE_ATTRIBUTE;
                }
                ColumnAttrKind::SecondaryEngineAttribute(value) => {
                    f.secondary_engine_attribute = value.to_vec();
                    self.flags |= ANY_ENGINE_ATTRIBUTE;
                }
                ColumnAttrKind::ExternalFormat(_) => {
                    return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["EXTERNAL_FORMAT".into()]));
                }
                ColumnAttrKind::Visibility(false) => f.type_flags |= FIELD_IS_INVISIBLE,
                ColumnAttrKind::Visibility(true) => f.type_flags &= !FIELD_IS_INVISIBLE,
                ColumnAttrKind::ConstraintEnforcement(_) => unreachable!("the check before it has taken it"),
            }
        }
        let checks = std::mem::take(&mut f.checks);
        for check in checks {
            self.add_check(thd, items, check, Some(name))?;
        }
        if let Some(g) = def.generated {
            f.generated = Some((items.itemize(thd, g.expr)?, g.is_stored));
        }
        if f.node.is_serial_type && f.generated.is_some() {
            return Err(thd.my_error(ER_WRONG_USAGE, &["SERIAL".into(), "generated column".into()]));
        }
        Ok(f)
    }

    /// `Alter_info::add_field`
    pub(crate) fn add_field(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        name: &str,
        f: FieldDef,
        change: Option<&str>,
        after: Option<String>,
    ) -> Result<(), Reported> {
        check_ident_length(thd, name)?;
        let (flags, node, generated) = (f.type_flags, f.node, f.generated);
        for (is, key_type) in [
            (flags & PRI_KEY_FLAG != 0, KeyType::Primary),
            (flags & (UNIQUE_FLAG | UNIQUE_KEY_FLAG) != 0, KeyType::Unique),
        ] {
            if is {
                let columns = vec![KeyPartSpec::column(name, 0)];
                self.key_list.push(KeySpec::new(key_type, None, columns));
            }
        }
        let field_type = field_type(node.field_type);
        let invalid = |thd: &mut Thd, code| Err(thd.my_error(code, &[name.into()]));
        let digits = |s: &LexString| text(s).parse::<u32>().unwrap_or(0);
        let datetime_precision = node.dec.as_ref().map_or(0, digits);
        let (mut constant, mut default_now) = (None, false);
        if let Some(expr) = f.default_value {
            match items.default_literal(thd, expr, field_type)? {
                DefaultLiteral::Now(dec) => {
                    if !real_type_with_now(field_type) || u32::from(dec) != datetime_precision {
                        return invalid(thd, ER_INVALID_DEFAULT);
                    }
                    default_now = true;
                }
                DefaultLiteral::Null => {
                    if flags & (NOT_NULL_FLAG | AUTO_INCREMENT_FLAG) == NOT_NULL_FLAG {
                        return invalid(thd, ER_INVALID_DEFAULT);
                    }
                }
                DefaultLiteral::Value(_) if flags & AUTO_INCREMENT_FLAG != 0 => {
                    return invalid(thd, ER_INVALID_DEFAULT);
                }
                DefaultLiteral::Value(value) => constant = Some(value),
            }
        }
        if f.default_val_expr.is_some() && (constant.is_some() || default_now || flags & AUTO_INCREMENT_FLAG != 0) {
            return invalid(thd, ER_INVALID_DEFAULT);
        }
        if let Some(dec) = f.on_update
            && (!real_type_with_now(field_type) || u32::from(dec) != datetime_precision)
        {
            return invalid(thd, ER_INVALID_ON_UPDATE);
        }
        if field_type != FieldType::Geometry && f.srid.is_some() {
            return Err(thd.my_error(ER_WRONG_USAGE, &["SRID".into(), "non-geometry column".into()]));
        }
        let generator = |thd: &mut Thd, item: Option<ItemId>, source, stored| match item {
            None => Ok(None),
            Some(item) => {
                items.pre_validate(thd, item, name, source)?;
                Ok(Some(Box::new(ValueGenerator {
                    expr: items.print(thd, item),
                    stored,
                    base_columns: Bitmap::new(0),
                })))
            }
        };
        for (item, source) in [
            (generated.map(|g| g.0), Source::GeneratedColumn),
            (f.default_val_expr, Source::DefaultExpression),
        ] {
            self.generators.extend(item.map(|item| (name.to_owned(), item, source)));
        }
        let stored = generated.is_some_and(|g| g.1);
        let gcol_info = generator(thd, generated.map(|g| g.0), Source::GeneratedColumn, stored)?;
        let default_val_expr = generator(thd, f.default_val_expr, Source::DefaultExpression, true)?;
        let string = |s: parser::PtString| SqlString::from_bytes(&s.str, s.charset);
        let mut field = CreateField::init(
            thd,
            name,
            field_type,
            node.length.as_deref(),
            node.dec.as_deref(),
            flags,
            constant,
            default_now,
            f.on_update.is_some(),
            &f.comment,
            change,
            node.interval_list.into_iter().map(string).collect(),
            f.charset,
            f.has_explicit_collation,
            geometry_type(node.uint_geom_type),
            gcol_info,
            default_val_expr,
            f.masking_policy,
            f.srid,
            if flags & FIELD_IS_INVISIBLE != 0 {
                HiddenType::HiddenUser
            } else {
                HiddenType::Visible
            },
            false,
        )?;
        (field.engine_attribute, field.secondary_engine_attribute) = (f.engine_attribute, f.secondary_engine_attribute);
        if after.is_some() {
            self.flags |= ALTER_COLUMN_ORDER;
        }
        field.after = after;
        self.create_list.push(field);
        Ok(())
    }

    /// `PT_key_part_specification::contextualize`
    fn key_parts(
        thd: &mut Thd,
        items: &mut StatementItems,
        columns: Vec<PtKeyPartSpecification>,
    ) -> Result<Vec<KeyPartSpec>, Reported> {
        let mut parts = Vec::with_capacity(columns.len());
        for part in columns {
            let (name, prefix_length, expression) = match part.part {
                parser::KeyPart::Column {
                    column_name,
                    prefix_length,
                } => (text(&column_name), prefix_length, None),
                parser::KeyPart::Expression(expr) => (String::new(), 0, Some(items.itemize(thd, expr)?)),
            };
            parts.push(KeyPartSpec {
                field_name: name,
                prefix_length,
                is_ascending: part.order != parser::EnumOrder::Desc,
                is_explicit: part.order != parser::EnumOrder::NotRelevant,
                expression,
            });
        }
        Ok(parts)
    }

    /// `setup_index`
    pub(crate) fn setup_index(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        key_type: KeyType,
        name: Option<&LexString>,
        type_: Option<HaKeyAlg>,
        columns: Vec<PtKeyPartSpecification>,
        options: Vec<PtIndexOption>,
    ) -> Result<(), Reported> {
        let mut info = KeyCreateInfo::default();
        if let Some(alg) = type_ {
            (info.algorithm, info.is_algorithm_explicit) = (algorithm(alg), true);
        }
        for option in options {
            match option {
                PtIndexOption::BlockSize(size) => info.block_size = size as u32,
                PtIndexOption::Comment(comment) => info.comment = comment.to_vec(),
                PtIndexOption::Visibility(visible) => info.is_visible = visible,
                PtIndexOption::EngineAttribute(value) => {
                    info.engine_attribute = value.to_vec();
                    self.flags |= ANY_ENGINE_ATTRIBUTE;
                }
                PtIndexOption::SecondaryEngineAttribute(value) => {
                    info.secondary_engine_attribute = value.to_vec();
                    self.flags |= ANY_ENGINE_ATTRIBUTE;
                }
                PtIndexOption::FulltextIndexParserName(parser) => {
                    let parser = text(&parser);
                    // The one parser that comes with the server.
                    if !parser.eq_ignore_ascii_case("ngram") {
                        return Err(thd.my_error(ER_FUNCTION_NOT_DEFINED, &[(&parser).into()]));
                    }
                    info.parser_name = Some(parser);
                }
                PtIndexOption::IndexType(alg) => {
                    (info.algorithm, info.is_algorithm_explicit) = (algorithm(alg), true);
                }
            }
        }
        let unordered =
            matches!(key_type, KeyType::Fulltext | KeyType::Spatial) || info.algorithm == KeyAlgorithm::Hash;
        if unordered && columns.iter().any(|c| c.order != parser::EnumOrder::NotRelevant) {
            let args = ["spatial/fulltext/hash index".into(), "explicit index order".into()];
            return Err(thd.my_error(ER_WRONG_USAGE, &args));
        }
        if key_type == KeyType::Primary && !info.is_visible {
            let _ = thd.my_error(ER_PK_INDEX_CANT_BE_INVISIBLE, &[]);
        }
        let columns = Self::key_parts(thd, items, columns)?;
        let mut key = KeySpec::new(key_type, name.map(|n| text(n)), columns);
        key.key_create_info = info;
        self.key_list.push(key);
        self.flags |= ALTER_ADD_INDEX;
        thd.check_error()
    }

    fn add_inline_index(
        &mut self,
        thd: &mut Thd,
        items: &mut StatementItems,
        index: PtInlineIndexDefinition,
    ) -> Result<(), Reported> {
        let name = index.name.as_ref();
        self.setup_index(
            thd,
            items,
            index.keytype,
            name,
            index.type_,
            index.columns,
            index.options,
        )
    }

    /// `PT_foreign_key_definition::do_contextualize`: the foreign key, and a key for it that goes away if there is a better one.
    fn add_foreign_key(
        &mut self,
        thd: &mut Thd,
        table: &TableName,
        fk: PtForeignKeyDefinition,
        column_name: Option<&str>,
    ) -> Result<(), Reported> {
        let references = fk.references;
        let referenced = references.referenced_table;
        let (ref_db, orig_ref_db) = match &referenced.db {
            Some(db) => (check_and_convert_db_name(thd, db)?, text(db)),
            None => (table.db.clone(), table.db.clone()),
        };
        let orig_ref_table = text(&referenced.table);
        if check_table_name(&orig_ref_table) != crate::table::IdentNameCheck::Ok {
            return Err(thd.my_error(ER_WRONG_TABLE_NAME, &[(&orig_ref_table).into()]));
        }
        let ref_table = match GLOBAL.lower_case_table_names.get() {
            0 => orig_ref_table.clone(),
            _ => lower_case(&orig_ref_table),
        };
        let constraint_name = fk.constraint_name.as_deref().map(text);
        let key_name = constraint_name.clone().or(fk.key_name.as_deref().map(text));
        if let Some(name) = &key_name {
            check_ident_length(thd, name)?;
        }
        let mut columns = Vec::new();
        for part in fk.columns {
            let parser::KeyPart::Column {
                column_name,
                prefix_length,
            } = part.part
            else {
                return Err(thd.my_error(ER_FUNCTIONAL_INDEX_ON_FIELD, &[]));
            };
            columns.push(KeyPartSpec {
                is_ascending: part.order != parser::EnumOrder::Desc,
                is_explicit: part.order != parser::EnumOrder::NotRelevant,
                ..KeyPartSpec::column(&text(&column_name), prefix_length)
            });
        }
        if let Some(name) = column_name {
            columns = vec![KeyPartSpec::column(name, 0)];
        }
        self.key_list.push(KeySpec {
            foreign: Some(ForeignKeyInfo {
                ref_db,
                ref_table,
                orig_ref_db,
                orig_ref_table,
                ref_columns: references.ref_list.iter().map(|c| text(c)).collect(),
                delete_opt: references.fk_delete_opt,
                update_opt: references.fk_update_opt,
                match_opt: references.fk_match_option,
            }),
            ..KeySpec::new(KeyType::Multiple, constraint_name, columns.clone())
        });
        self.key_list.push(KeySpec {
            generated: true,
            ..KeySpec::new(KeyType::Multiple, key_name, columns)
        });
        self.flags |= ADD_FOREIGN_KEY;
        Ok(())
    }
}

fn storage_media(media: StorageMedia) -> u8 {
    match media {
        StorageMedia::Default => 0,
        StorageMedia::Disk => 1,
        StorageMedia::Memory => 2,
    }
}

impl CreateInfo {
    /// `PT_create_table_option::contextualize`. An engine that is not there is `None` when another may take its place.
    pub fn add_option(
        &mut self,
        thd: &mut Thd,
        alter_info: &mut AlterInfo,
        option: PtCreateTableOption,
    ) -> Result<(), Reported> {
        use PtCreateTableOption as O;
        let is_temporary = self.is_temporary();
        let info = &mut self.info;
        let used = &mut info.used_fields;
        let ternary = |bits: &mut u64, value, on, off| {
            *bits &= !(on | off);
            *bits |= match value {
                TernaryOption::Default => 0,
                TernaryOption::On => on,
                TernaryOption::Off => off,
            };
        };
        let on_off = |on: bool| if on { TernaryOption::On } else { TernaryOption::Off };
        alter_info.flags |= ALTER_OPTIONS;
        match option {
            O::Engine(name) => {
                *used |= HA_CREATE_USED_ENGINE;
                info.db_type = resolve_engine(thd, &text(&name), is_temporary)?;
            }
            O::SecondaryEngine(name) => {
                *used |= HA_CREATE_USED_SECONDARY_ENGINE;
                info.secondary_engine = name.map(|n| n.to_vec());
            }
            O::MaxRows(n) => (info.max_rows, *used) = (n, *used | HA_CREATE_USED_MAX_ROWS),
            O::MinRows(n) => (info.min_rows, *used) = (n, *used | HA_CREATE_USED_MIN_ROWS),
            O::AvgRowLength(n) => (info.avg_row_length, *used) = (n, *used | HA_CREATE_USED_AVG_ROW_LENGTH),
            O::Password(s) => (info.password, *used) = (s.to_vec(), *used | HA_CREATE_USED_PASSWORD),
            O::Comment(s) => (info.comment, *used) = (s.to_vec(), *used | HA_CREATE_USED_COMMENT),
            O::Compress(s) => (info.compress, *used) = (s.to_vec(), *used | HA_CREATE_USED_COMPRESS),
            O::Encryption(s) => (info.encrypt_type, *used) = (s.to_vec(), *used | HA_CREATE_USED_ENCRYPT),
            O::AutoIncrement(n) => (info.auto_increment_value, *used) = (n, *used | HA_CREATE_USED_AUTO),
            O::PackKeys(v) => {
                *used |= HA_CREATE_USED_PACK_KEYS;
                ternary(&mut info.table_options, v, HA_OPTION_PACK_KEYS, HA_OPTION_NO_PACK_KEYS);
            }
            O::StatsAutoRecalc(v) => {
                *used |= HA_CREATE_USED_STATS_AUTO_RECALC;
                self.stats_auto_recalc = match v {
                    TernaryOption::Default => 0,
                    TernaryOption::On => 1,
                    TernaryOption::Off => 2,
                };
            }
            O::StatsPersistent(v) => {
                *used |= HA_CREATE_USED_STATS_PERSISTENT;
                let (on, off) = (HA_OPTION_STATS_PERSISTENT, HA_OPTION_NO_STATS_PERSISTENT);
                ternary(&mut info.table_options, v, on, off);
            }
            O::StatsStablePages(n) => {
                (info.stats_sample_pages, *used) = (n.into(), *used | HA_CREATE_USED_STATS_SAMPLE_PAGES);
            }
            O::Checksum(n) => {
                *used |= HA_CREATE_USED_CHECKSUM;
                let value = on_off(n != 0);
                ternary(
                    &mut info.table_options,
                    value,
                    HA_OPTION_CHECKSUM,
                    HA_OPTION_NO_CHECKSUM,
                );
            }
            O::DelayKeyWrite(n) => {
                *used |= HA_CREATE_USED_DELAY_KEY_WRITE;
                let (on, off) = (HA_OPTION_DELAY_KEY_WRITE, HA_OPTION_NO_DELAY_KEY_WRITE);
                ternary(&mut info.table_options, on_off(n != 0), on, off);
            }
            O::RowFormat(format) => {
                *used |= HA_CREATE_USED_ROW_FORMAT;
                info.row_type = match format {
                    parser::RowType::Default => RowType::Default,
                    parser::RowType::Fixed => RowType::Fixed,
                    parser::RowType::Dynamic => RowType::Dynamic,
                    parser::RowType::Compressed => RowType::Compressed,
                    parser::RowType::Redundant => RowType::Redundant,
                    parser::RowType::Compact => RowType::Compact,
                };
            }
            O::DefaultCharset(cs) => {
                if let Some(old) = info.default_table_charset
                    && *used & HA_CREATE_USED_DEFAULT_CHARSET != 0
                    && old.csname != cs.csname
                {
                    let args = [
                        "CHARACTER SET ".into(),
                        old.csname.into(),
                        "CHARACTER SET ".into(),
                        cs.csname.into(),
                    ];
                    return Err(thd.my_error(ER_CONFLICTING_DECLARATIONS, &args));
                }
                if *used & HA_CREATE_USED_DEFAULT_COLLATE == 0 {
                    info.default_table_charset = Some(cs);
                }
                *used |= HA_CREATE_USED_DEFAULT_CHARSET;
            }
            O::DefaultCollation(cs) => {
                if let Some(old) = info.default_table_charset
                    && old.csname != cs.csname
                {
                    let args = [cs.m_coll_name.into(), old.csname.into()];
                    return Err(thd.my_error(ER_COLLATION_CHARSET_MISMATCH, &args));
                }
                info.default_table_charset = Some(cs);
                *used |= HA_CREATE_USED_DEFAULT_CHARSET | HA_CREATE_USED_DEFAULT_COLLATE;
            }
            O::DataDirectory(s) => {
                (info.data_file_name, *used) = (Some(s.to_vec()), *used | HA_CREATE_USED_DATADIR);
            }
            O::IndexDirectory(s) => {
                (info.index_file_name, *used) = (Some(s.to_vec()), *used | HA_CREATE_USED_INDEXDIR);
            }
            O::Tablespace(s) => (info.tablespace, *used) = (Some(text(&s)), *used | HA_CREATE_USED_TABLESPACE),
            O::Storage(media) => self.storage_media = storage_media(media),
            O::Connection(s) => (info.connect_string, *used) = (s.to_vec(), *used | HA_CREATE_USED_CONNECTION),
            O::KeyBlockSize(n) => {
                (info.key_block_size, *used) = (n.into(), *used | HA_CREATE_USED_KEY_BLOCK_SIZE);
            }
            O::EngineAttribute(s) => {
                info.engine_attribute = s.to_vec();
                alter_info.flags |= ANY_ENGINE_ATTRIBUTE;
            }
            O::SecondaryEngineAttribute(s) => {
                info.secondary_engine_attribute = s.to_vec();
                alter_info.flags |= ANY_ENGINE_ATTRIBUTE;
            }
            O::TsAutoextendSize(n) => {
                *used |= HA_CREATE_USED_AUTOEXTEND_SIZE;
                self.autoextend_size = n;
            }
            O::Union(_) | O::InsertMethod(_) => {
                return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["UNION and INSERT_METHOD of a table".into()]));
            }
            O::StartTransaction => {
                return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["CREATE TABLE ... START TRANSACTION".into()]));
            }
            O::ExternalFileFormat(_)
            | O::ExternalFiles(_)
            | O::AllowMissingFiles(_)
            | O::VerifyKeyConstraints(_)
            | O::StrictLoad(_)
            | O::AutoRefresh(_)
            | O::AutoRefreshEventSource(_) => {
                return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["options of an external table".into()]));
            }
        }
        Ok(())
    }
}

/// `resolve_engine`
pub fn resolve_engine(
    thd: &mut Thd,
    name: &str,
    is_temp_table: bool,
) -> Result<Option<std::sync::Arc<dyn Handlerton>>, Reported> {
    if let Some(hton) = ha_resolve_by_name(thd, name, is_temp_table) {
        return Ok(Some(hton));
    }
    if thd.variables.sql_mode & MODE_NO_ENGINE_SUBSTITUTION != 0 {
        return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[name.into()]));
    }
    thd.push_warning(Severity::Warning, ER_UNKNOWN_STORAGE_ENGINE, &[name.into()]);
    Ok(None)
}

/// Whether a key has the name that only a primary key may have.
pub fn is_primary_name(name: &str) -> bool {
    crate::table::same_ident(name, PRIMARY_KEY_NAME)
}
