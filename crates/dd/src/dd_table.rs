// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/dd_table.cc, sql/default_values.cc, sql/sql_gipk.cc
// (table_def_has_generated_invisible_primary_key).

//! From the columns, keys and options of CREATE TABLE to the dictionary's object. An expression comes as its text, which
//! `item` prints: this crate does not know items.

use crate::object_id::INVALID_OBJECT_ID;
use crate::object_id::TablespaceId;
use crate::properties::Properties;
use crate::types::{Column, Table, *};
use crate::{DictionaryClient, Kind, Schema};
use errors::*;
use handler::*;
use session::{CheckFields, Reported, Thd};
use std::sync::Arc;
use strings::{CharsetInfo, SqlString, my_charset_bin, my_charset_utf8mb3_general_ci as system_charset_info};

pub const PRIMARY_KEY_NAME: &str = "PRIMARY";
/// `Dictionary_impl::DEFAULT_CATALOG_NAME`
pub const DEFAULT_CATALOG_NAME: &str = "def";

pub const HA_OPTION_CREATE_EXTERNAL_TABLE: u64 = 1 << 19;

/// `FOREIGN_KEY`, prepared: the parent key is found, the referenced names are complete.
#[derive(Clone, Debug, Default)]
pub struct ForeignKeySpec {
    pub name: String,
    /// `unique_index_name`: empty when the parent table is missing.
    pub unique_index_name: String,
    pub match_opt: EnumMatchOption,
    pub update_opt: EnumRule,
    pub delete_opt: EnumRule,
    pub ref_db: String,
    pub ref_table: String,
    /// Each column with the one that it refers to.
    pub columns: Vec<(String, String)>,
}

/// `Sql_check_constraint_spec`, prepared.
#[derive(Clone, Debug, Default)]
pub struct CheckConstraintSpec {
    pub name: String,
    /// The expression as it is printed for storing, without its brackets.
    pub check_expr: Vec<u8>,
    pub is_enforced: bool,
}

/// What `create_table` takes from the statement and from the engine.
pub struct CreateTable<'a> {
    pub table_name: &'a str,
    pub create_info: &'a HaCreateInfo,
    /// `HA_STATS_AUTO_RECALC_…`: 0 is the default, 1 on, 2 off.
    pub stats_auto_recalc: u8,
    /// `HA_SM_…`: 0 is the default, 1 disk, 2 memory.
    pub storage_media: u8,
    pub secondary_load: bool,
    /// The table is a step of ALTER TABLE and not to be seen (`m_hidden`).
    pub is_hidden: bool,
    pub is_temporary: bool,
    /// `handler::get_real_row_type`
    pub real_row_type: RowType,
    pub fields: &'a [CreateField],
    pub keys: &'a [Key],
    /// ALTER TABLE … DISABLE KEYS
    pub keys_disabled: bool,
    pub foreign_keys: &'a [ForeignKeySpec],
    pub check_constraints: &'a [CheckConstraintSpec],
    pub engine: &'a dyn Handlerton,
    /// `handler::index_flags` of a part of a key, both by number.
    pub index_flags: &'a dyn Fn(u32, u32) -> IndexFlags,
}

/// `get_new_field_type`
pub fn get_new_field_type(field_type: FieldType) -> EnumColumnTypes {
    use EnumColumnTypes as C;
    match field_type {
        FieldType::Decimal => C::Decimal,
        FieldType::Tiny => C::Tiny,
        FieldType::Short => C::Short,
        FieldType::Long => C::Long,
        FieldType::Float => C::Float,
        FieldType::Double => C::Double,
        FieldType::Null | FieldType::Invalid | FieldType::Bool | FieldType::TypedArray => C::TypeNull,
        FieldType::Timestamp => C::Timestamp,
        FieldType::Longlong => C::Longlong,
        FieldType::Int24 => C::Int24,
        FieldType::Date => C::Date,
        FieldType::Time => C::Time,
        FieldType::Datetime => C::Datetime,
        FieldType::Year => C::Year,
        FieldType::Newdate => C::Newdate,
        FieldType::Varchar => C::Varchar,
        FieldType::Bit => C::Bit,
        FieldType::Timestamp2 => C::Timestamp2,
        FieldType::Datetime2 => C::Datetime2,
        FieldType::Time2 => C::Time2,
        FieldType::Newdecimal => C::Newdecimal,
        FieldType::Enum => C::Enum,
        FieldType::Set => C::Set,
        FieldType::TinyBlob => C::TinyBlob,
        FieldType::MediumBlob => C::MediumBlob,
        FieldType::LongBlob => C::LongBlob,
        FieldType::Blob => C::Blob,
        FieldType::VarString => C::VarString,
        FieldType::String => C::String,
        FieldType::Geometry => C::Geometry,
        FieldType::Json => C::Json,
        FieldType::Vector => C::Vector,
    }
}

fn utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `get_sql_type_by_create_field`
fn get_sql_type_by_create_field(field: &Field) -> String {
    let mut text = SqlString::new(system_charset_info);
    field.sql_type(&mut text);
    utf8(text.as_bytes())
}

/// `convert_and_print`: the text of an expression, with what a terminal could not show escaped. MySQL takes the text to be of
/// `binary`, so that each of its bytes becomes a character.
pub fn convert_and_print(expr: &[u8]) -> String {
    let mut out = String::with_capacity(expr.len());
    for c in expr.iter().copied().map(char::from) {
        let short = match c {
            '\\' | '\'' => c,
            '\0' => '0',
            '\n' => 'n',
            '\r' => 'r',
            '\x1A' => 'Z',
            _ => {
                out.push(c);
                continue;
            }
        };
        out.extend(['\\', short]);
    }
    out
}

fn now_with_opt_decimals(decimals: u32) -> String {
    match decimals {
        0 => "CURRENT_TIMESTAMP".into(),
        n => format!("CURRENT_TIMESTAMP({n})"),
    }
}

/// `prepare_default_value_string`: DEFAULT as a user reads it; `None` without one.
fn prepare_default_value_string(
    thd: &mut Thd,
    f: &Field,
    row: &Record,
    field: &CreateField,
    column: &Column,
) -> Result<Option<String>, Reported> {
    let is_blob = f.is_blob() || matches!(f.kind, FieldKind::Json | FieldKind::Geometry { .. } | FieldKind::Vector);
    let has_default = (!is_blob || f.auto_flags & GENERATED_FROM_EXPRESSION != 0)
        && !column.has_no_default
        && f.auto_flags & NEXT_NUMBER == 0;
    if !has_default {
        return Ok(None);
    }
    if field.default_val_expr.is_some() {
        return Ok(Some(convert_and_print(column.default_option.as_bytes())));
    }
    if f.auto_flags & DEFAULT_NOW != 0 {
        return Ok(Some(now_with_opt_decimals(f.dec.into())));
    }
    if f.is_null(row) {
        return Ok(None);
    }
    if f.field_type() == FieldType::Bit {
        // The odd bits stand last and are the highest.
        let (whole, odd) = column.default_value.split_at(field.pack_length(false));
        let value = odd
            .iter()
            .chain(whole)
            .fold(0, |n: u64, &byte| n << 8 | u64::from(byte));
        return Ok(Some(format!("b'{value:b}'")));
    }
    let mut buffer = SqlString::new(f.charset);
    let value = f.val_str(thd, row, &mut buffer)?.to_vec();
    let is_binary = matches!(f.field_type(), FieldType::Varchar | FieldType::String) && f.charset == my_charset_bin;
    if is_binary && !value.is_empty() {
        // Up to the first zero, as it was a C string.
        let end = value.iter().position(|b| *b == 0).unwrap_or(value.len());
        let hex: String = value[..end].iter().map(|b| format!("{b:02X}")).collect();
        return Ok(Some(format!("0x{hex}")));
    }
    let mut text = SqlString::new(system_charset_info);
    text.copy_converted(&value, f.charset, system_charset_info);
    Ok(Some(utf8(text.as_bytes())))
}

fn get_field_numeric_scale(field: &CreateField) -> Option<u32> {
    match field.sql_type {
        FieldType::Float | FieldType::Double => {
            (field.decimals != DECIMAL_NOT_SPECIFIED as u32).then_some(field.decimals)
        }
        FieldType::Newdecimal | FieldType::Decimal => Some(field.decimals),
        FieldType::Tiny | FieldType::Short | FieldType::Long | FieldType::Int24 | FieldType::Longlong => Some(0),
        _ => None,
    }
}

fn get_field_numeric_precision(field: &CreateField) -> Option<u32> {
    let width = field.max_display_width_in_codepoints() as u32;
    Some(match field.sql_type {
        FieldType::Tiny => 3,
        FieldType::Short => 5,
        FieldType::Int24 => 7,
        FieldType::Long => 10,
        FieldType::Longlong if field.is_unsigned => 20,
        FieldType::Longlong => 19,
        FieldType::Bit | FieldType::Float | FieldType::Double => width,
        FieldType::Decimal => width - u32::from(!field.is_unsigned) - u32::from(field.decimals != 0),
        FieldType::Newdecimal => {
            mysys::my_decimal::my_decimal_length_to_precision(width, field.decimals, field.is_unsigned)
        }
        _ => return None,
    })
}

fn get_field_datetime_precision(field: &CreateField) -> Option<u32> {
    let whole = match field.sql_type {
        FieldType::Datetime | FieldType::Datetime2 | FieldType::Timestamp | FieldType::Timestamp2 => MAX_DATETIME_WIDTH,
        FieldType::Time | FieldType::Time2 => MAX_TIME_WIDTH,
        _ => return None,
    };
    Some((field.max_display_width_in_codepoints() as u32).saturating_sub(1 + whole))
}

/// `fill_dd_columns_from_create_fields`; also for the columns of a view.
pub fn fill_dd_columns_from_create_fields(thd: &mut Thd, fields: &[CreateField]) -> Result<Vec<Column>, Reported> {
    let saved = std::mem::replace(&mut thd.check_for_truncated_fields, CheckFields::Warn);
    let columns = fields.iter().enumerate().map(|(i, field)| {
        fill_dd_column(thd, field).map(|column| Column {
            ordinal_position: i as u32 + 1,
            ..column
        })
    });
    let columns = columns.collect();
    thd.check_for_truncated_fields = saved;
    columns
}

fn fill_dd_column(thd: &mut Thd, field: &CreateField) -> Result<Column, Reported> {
    let mut col = Column {
        name: field.field_name.clone(),
        type_: get_new_field_type(field.sql_type),
        char_length: field.max_display_width_in_bytes() as u64,
        is_nullable: field.is_nullable,
        is_unsigned: field.is_unsigned,
        is_zerofill: field.is_zerofill,
        srs_id: SrsId(field.srid),
        hidden: match field.hidden {
            HiddenType::Visible => ColumnHidden::Visible,
            HiddenType::HiddenSe => ColumnHidden::HiddenSe,
            HiddenType::HiddenSql => ColumnHidden::HiddenSql,
            HiddenType::HiddenUser => ColumnHidden::HiddenUser,
        },
        is_auto_increment: field.auto_flags & NEXT_NUMBER != 0,
        comment: utf8(&field.comment),
        collation_id: field.charset.number.into(),
        is_explicit_collation: field.is_explicit_collation,
        engine_attribute: utf8(&field.engine_attribute),
        secondary_engine_attribute: utf8(&field.secondary_engine_attribute),
        ..Column::default()
    };
    if let Some(scale) = get_field_numeric_scale(field) {
        (col.numeric_scale, col.numeric_scale_null) = (scale, false);
    }
    col.numeric_precision = get_field_numeric_precision(field).unwrap_or(0);
    if let Some(precision) = get_field_datetime_precision(field) {
        (col.datetime_precision, col.datetime_precision_null) = (precision, 0);
    }
    if field.auto_flags & DEFAULT_NOW != 0 {
        col.default_option = now_with_opt_decimals(field.decimals);
    }
    if field.auto_flags & ON_UPDATE_NOW != 0 {
        col.update_option = now_with_opt_decimals(field.decimals);
    }
    if let Some(expr) = &field.default_val_expr {
        col.default_option = utf8(&expr.expr);
    }
    if let Some(expr) = &field.gcol_info {
        col.is_virtual = !expr.stored;
        col.generation_expression = utf8(&expr.expr);
        col.generation_expression_utf8 = convert_and_print(&expr.expr);
    }
    let options = &mut col.options;
    if let Some(policy) = &field.masking_policy {
        options.set("masking_policy", policy);
    }
    if field.sql_type == FieldType::Bit {
        options.set_bool("treat_bit_as_char", field.treat_bit_as_char);
    }
    if field.sql_type == FieldType::Geometry {
        options.set("geom_type", field.geom_type as u32);
    }
    for (name, shift) in [
        ("storage", FIELD_FLAGS_STORAGE_MEDIA),
        ("column_format", FIELD_FLAGS_COLUMN_FORMAT),
    ] {
        let value = field.flags >> shift & 3;
        if value != 0 {
            options.set(name, value);
        }
    }
    if field.flags & NOT_SECONDARY_FLAG != 0 {
        options.set_bool("not_secondary", true);
    }
    if field.is_array {
        options.set_bool("is_array", true);
    }
    if let Some(interval) = &field.interval {
        let names = interval.names.iter().zip(1..);
        col.elements = names
            .map(|(name, index)| ColumnTypeElement {
                name: name.to_vec(),
                index,
            })
            .collect();
    }
    options.set("interval_count", col.elements.len());

    let place = FieldPlace {
        offset: 2,
        ..FieldPlace::default()
    };
    let Some(f) = field.make_field(place) else {
        return Err(thd.my_error(ER_WRONG_FIELD_SPEC, &[(&field.field_name).into()]));
    };
    col.column_type_utf8 = get_sql_type_by_create_field(&f);
    col.has_no_default = field.flags & NO_DEFAULT_VALUE_FLAG != 0;
    let mut row = Record::new(2 + f.pack_length() as usize, 1);
    match prepare_default_value(thd, field)? {
        None => f.set_null(thd, &mut row),
        Some(value) => {
            let length = field.pack_length(false);
            row.buf[2..2 + length].copy_from_slice(&value[..length]);
            (col.default_value, col.default_value_null) = (value, false);
        }
    }
    if let Some(text) = prepare_default_value_string(thd, &f, &row, field, &col)? {
        (col.default_value_utf8, col.default_value_utf8_null) = (text, false);
    }
    Ok(col)
}

fn dd_get_new_index_type(key: &Key) -> EnumIndexType {
    match () {
        () if key.flags & HA_FULLTEXT != 0 => EnumIndexType::Fulltext,
        () if key.flags & HA_SPATIAL != 0 => EnumIndexType::Spatial,
        () if key.flags & HA_NOSAME == 0 => EnumIndexType::Multiple,
        () if key.name == PRIMARY_KEY_NAME => EnumIndexType::Primary,
        () => EnumIndexType::Unique,
    }
}

/// `is_suitable_for_primary_key`
pub(crate) fn is_suitable_for_primary_key(part_length: u32, field: &Field) -> bool {
    if field.is_virtual_gcol() || field.is_nullable() {
        return false;
    }
    let is_blob = field.field_type() == FieldType::Blob;
    is_blob && field.field_length == part_length || field.key_length() == part_length
}

/// `is_candidate_primary_key`
fn is_candidate_primary_key(key: &Key, fields: &[CreateField]) -> bool {
    if key.flags & HA_NOSAME == 0 || key.flags & (HA_NULL_PART_KEY | HA_VIRTUAL_GEN_KEY) != 0 {
        return false;
    }
    key.key_part[..key.user_defined_key_parts.into()].iter().all(|part| {
        let field = &fields[usize::from(part.field_index)];
        let made = field.make_field(FieldPlace::default());
        !field.is_array && made.is_some_and(|f| is_suitable_for_primary_key(part.length.into(), &f))
    })
}

/// `fill_dd_index_elements_from_key_parts`; the columns learn what kind of key they begin.
fn fill_dd_index_elements_from_key_parts(
    table: &mut Table,
    index_type: EnumIndexType,
    key_nr: u32,
    key: &Key,
    index_flags: &dyn Fn(u32, u32) -> IndexFlags,
    is_primary_key: bool,
) -> Vec<IndexElement> {
    let parts = &key.key_part[..key.user_defined_key_parts.into()];
    let mut elements = Vec::with_capacity(parts.len());
    for (i, part) in parts.iter().enumerate() {
        let column = &mut table.columns[usize::from(part.field_index)];
        if column.column_key == EnumColumnKey::None {
            column.column_key = match index_type {
                _ if is_primary_key => EnumColumnKey::Primary,
                EnumIndexType::Primary => EnumColumnKey::Primary,
                _ if i > 0 => EnumColumnKey::None,
                EnumIndexType::Unique if parts.len() == 1 => EnumColumnKey::Unique,
                _ => EnumColumnKey::Multiple,
            };
        }
        let order = match () {
            () if index_flags(key_nr, i as u32) & HA_READ_ORDER == 0 => EnumIndexElementOrder::Undef,
            () if part.key_part_flag & HA_REVERSE_SORT != 0 => EnumIndexElementOrder::Desc,
            () => EnumIndexElementOrder::Asc,
        };
        elements.push(IndexElement {
            ordinal_position: i as u32 + 1,
            length: part.length.into(),
            order,
            hidden: false,
            column_opx: part.field_index.into(),
        });
    }
    elements
}

/// `fill_dd_indexes_from_keyinfo`
fn fill_dd_indexes_from_keyinfo(table: &mut Table, info: &CreateTable) {
    let mut primary_key = None;
    for (nr, key) in info.keys.iter().enumerate() {
        let type_ = dd_get_new_index_type(key);
        if type_ == EnumIndexType::Primary || primary_key.is_none() && is_candidate_primary_key(key, info.fields) {
            primary_key = Some(nr);
        }
        let mut options = Properties::default();
        options.set("flags", key.flags & (HA_PACK_KEY | HA_BINARY_PACK_KEY));
        if key.block_size != 0 {
            options.set("block_size", key.block_size);
        }
        if let Some(parser) = &key.parser_name {
            options.set("parser_name", parser);
        }
        let is_primary = primary_key == Some(nr);
        let elements =
            fill_dd_index_elements_from_key_parts(table, type_, nr as u32, key, info.index_flags, is_primary);
        let engine = table.engine.clone();
        let index = table.add_index();
        *index = Index {
            name: key.name.clone(),
            ordinal_position: index.ordinal_position,
            algorithm: match key.algorithm {
                KeyAlgorithm::SeSpecific => EnumIndexAlgorithm::SeSpecific,
                KeyAlgorithm::Btree => EnumIndexAlgorithm::Btree,
                KeyAlgorithm::Rtree => EnumIndexAlgorithm::Rtree,
                KeyAlgorithm::Hash => EnumIndexAlgorithm::Hash,
                KeyAlgorithm::Fulltext => EnumIndexAlgorithm::Fulltext,
            },
            is_algorithm_explicit: key.is_algorithm_explicit,
            is_visible: key.is_visible,
            type_,
            is_generated: key.flags & HA_GENERATED_KEY != 0,
            comment: utf8(&key.comment),
            engine,
            engine_attribute: utf8(&key.engine_attribute),
            secondary_engine_attribute: utf8(&key.secondary_engine_attribute),
            options,
            elements,
            ..Index::default()
        };
    }
}

/// `fill_dd_foreign_keys_from_create_fields`
fn fill_dd_foreign_keys(table: &Table, keys: &[ForeignKeySpec]) -> Vec<ForeignKey> {
    let element = |i: usize, (column, referenced): &(String, String)| ForeignKeyElement {
        column_opx: table.get_column(column).expect("the key was prepared").ordinal_position - 1,
        ordinal_position: i as u32 + 1,
        referenced_column_name: referenced.clone(),
    };
    let make = |key: &ForeignKeySpec| ForeignKey {
        name: key.name.clone(),
        match_option: key.match_opt,
        update_rule: key.update_opt,
        delete_rule: key.delete_opt,
        unique_constraint_name: key.unique_index_name.clone(),
        referenced_table_catalog_name: DEFAULT_CATALOG_NAME.into(),
        referenced_table_schema_name: key.ref_db.clone(),
        referenced_table_name: key.ref_table.clone(),
        elements: key.columns.iter().enumerate().map(|(i, c)| element(i, c)).collect(),
    };
    keys.iter().map(make).collect()
}

/// `fill_dd_check_constraints`
fn fill_dd_check_constraints(specs: &[CheckConstraintSpec]) -> Vec<CheckConstraint> {
    let make = |spec: &CheckConstraintSpec| CheckConstraint {
        name: spec.name.clone(),
        constraint_state: if spec.is_enforced {
            EnumConstraintState::Enforced
        } else {
            EnumConstraintState::NotEnforced
        },
        check_clause: spec.check_expr.clone(),
        check_clause_utf8: convert_and_print(&spec.check_expr),
    };
    specs.iter().map(make).collect()
}

/// `get_implicit_tablespace_options`: the tablespace that a table, or its first partition, has for itself.
pub fn implicit_tablespace(thd: &mut Thd, table: &Table) -> Result<Option<Arc<Tablespace>>, Reported> {
    let is_explicit = table.options.get_bool("explicit_tablespace").unwrap_or(false);
    if is_explicit && table.options.get_str("tablespace") != Some("innodb_file_per_table") {
        return Ok(None);
    }
    let id = match table.partitions.first() {
        Some(part) => {
            let leaf = part.subpartitions.first().unwrap_or(part);
            leaf.indexes.first().map(|i| i.tablespace_id)
        }
        None => table.indexes.first().map(|i| i.tablespace_id),
    };
    let Some(id) = id.filter(|id| id.0 != INVALID_OBJECT_ID) else {
        return Ok(None);
    };
    let object = DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id.0)?;
    Ok(object.and_then(|o| o.try_into().ok()))
}

/// `dd_get_and_save_data_dir_path`: DATA DIRECTORY of a table, with a separator behind it
pub fn data_directory(table: &Table, tablespace: &Tablespace) -> Option<String> {
    let has_one = table.se_private_data.get_bool("data_directory").unwrap_or(false);
    let path = &tablespace.files.first().filter(|_| has_one)?.filename;
    let schema = path.rsplitn(3, '/').nth(2)?;
    Some(format!("{schema}/"))
}

/// `fill_dd_tablespace_id_or_name`
fn fill_dd_tablespace_id_or_name(
    thd: &mut Thd,
    options: &mut Properties,
    name: Option<&str>,
    in_dictionary: bool,
) -> Result<TablespaceId, Reported> {
    let mut id = TablespaceId::default();
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Ok(id);
    };
    if in_dictionary && !name.starts_with("innodb_file_per_table") {
        let Some(space) = DictionaryClient::acquire_tablespace(thd, name)? else {
            return Err(thd.my_error(ER_TABLESPACE_MISSING_WITH_NAME, &[name.into()]));
        };
        id = TablespaceId(space.id);
    } else {
        options.set("tablespace", name);
    }
    options.set_bool("explicit_tablespace", true);
    Ok(id)
}

fn dd_get_new_row_format(row_type: RowType) -> EnumRowFormat {
    match row_type {
        RowType::Dynamic => EnumRowFormat::Dynamic,
        RowType::Compressed => EnumRowFormat::Compressed,
        RowType::Redundant => EnumRowFormat::Redundant,
        RowType::Compact => EnumRowFormat::Compact,
        RowType::Paged => EnumRowFormat::Paged,
        RowType::Fixed | RowType::Default => EnumRowFormat::Fixed,
    }
}

fn fill_dd_table_options(info: &CreateTable) -> Properties {
    let create = info.create_info;
    let mut options = Properties::default();
    if create.max_rows != 0 {
        options.set("max_rows", create.max_rows);
    }
    if create.min_rows != 0 {
        options.set("min_rows", create.min_rows);
    }
    let has = |bits: u64| create.table_options & bits != 0;
    // The value is the bit.
    options.set("pack_record", create.table_options & HA_OPTION_PACK_RECORD);
    for (name, on, off) in [
        ("pack_keys", HA_OPTION_PACK_KEYS, HA_OPTION_NO_PACK_KEYS),
        ("checksum", HA_OPTION_CHECKSUM, HA_OPTION_NO_CHECKSUM),
        (
            "delay_key_write",
            HA_OPTION_DELAY_KEY_WRITE,
            HA_OPTION_NO_DELAY_KEY_WRITE,
        ),
        (
            "stats_persistent",
            HA_OPTION_STATS_PERSISTENT,
            HA_OPTION_NO_STATS_PERSISTENT,
        ),
    ] {
        if has(on | off) {
            options.set(name, create.table_options & on);
        }
    }
    if has(HA_OPTION_CREATE_EXTERNAL_TABLE) {
        options.set_bool("create_external_table", true);
    }
    options.set("avg_row_length", create.avg_row_length);
    if create.row_type != RowType::Default {
        options.set("row_type", dd_get_new_row_format(create.row_type) as u32);
    }
    options.set("stats_sample_pages", create.stats_sample_pages & 0xffff);
    options.set("stats_auto_recalc", info.stats_auto_recalc);
    options.set("key_block_size", create.key_block_size);
    if !create.connect_string.is_empty() {
        options.set("connection_string", utf8(&create.connect_string));
    }
    if !create.compress.is_empty() {
        options.set("compress", utf8(&create.compress));
    }
    if info.engine.flags() & HTON_SUPPORTS_TABLE_ENCRYPTION != 0 && !info.is_temporary {
        let given = utf8(&create.encrypt_type);
        options.set("encrypt_type", if given.is_empty() { "N" } else { &given });
    }
    if info.storage_media != 0 {
        options.set("storage", info.storage_media);
    }
    options.set_bool("keys_disabled", info.keys_disabled);
    if let Some(engine) = &create.secondary_engine {
        options.set("secondary_engine", utf8(engine));
        options.set_bool("secondary_load", info.secondary_load);
    }
    options
}

/// The column that `sql_generate_invisible_primary_key` makes.
pub const GENERATED_INVISIBLE_PK_NAME: &str = "my_row_id";

/// `table_def_has_generated_invisible_primary_key`
fn has_generated_invisible_primary_key(info: &CreateTable) -> bool {
    let same = |a: &str, b: &str| system_charset_info.strcasecmp(a.as_bytes(), b.as_bytes()) == 0;
    let (Some(field), Some(key)) = (info.fields.first(), info.keys.first()) else {
        return false;
    };
    info.engine.flags() & HTON_SUPPORTS_GENERATED_INVISIBLE_PK != 0
        && key.flags & HA_NOSAME != 0
        && same(&key.name, PRIMARY_KEY_NAME)
        && key.user_defined_key_parts == 1
        && key.key_part[0].field_index == 0
        && same(&field.field_name, GENERATED_INVISIBLE_PK_NAME)
        && field.sql_type == FieldType::Longlong
        && field.flags & UNSIGNED_FLAG != 0
        && !field.is_nullable
        && field.auto_flags & NEXT_NUMBER != 0
        && field.hidden == HiddenType::HiddenUser
}

/// `create_table`, `create_tmp_table`: the object of a new table, which `DictionaryClient::store` takes after the engine
/// has added its columns and private data. Its times are not set. Partitions are not ported.
pub fn create_table(thd: &mut Thd, schema: &Schema, info: &CreateTable) -> Result<Table, Reported> {
    let create = info.create_info;
    let charset: &CharsetInfo = create.default_table_charset.expect("it has been set");
    let mut table = Table {
        name: info.table_name.into(),
        schema_ref: schema.name.clone(),
        schema_id: schema.id,
        is_temporary: info.is_temporary,
        hidden: if info.is_hidden {
            TableHidden::HiddenDdl
        } else {
            TableHidden::Visible
        },
        engine: info.engine.name().into(),
        comment: utf8(&create.comment),
        row_format: dd_get_new_row_format(info.real_row_type),
        options: fill_dd_table_options(info),
        collation_id: charset.number.into(),
        engine_attribute: utf8(&create.engine_attribute),
        secondary_engine_attribute: utf8(&create.secondary_engine_attribute),
        columns: fill_dd_columns_from_create_fields(thd, info.fields)?,
        ..Table::default()
    };
    fill_dd_indexes_from_keyinfo(&mut table, info);
    table.check_constraints = fill_dd_check_constraints(info.check_constraints);
    if info.engine.flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0 {
        table.foreign_keys = fill_dd_foreign_keys(&table, info.foreign_keys);
    }
    // InnoDB alone has `alter_tablespace`.
    let in_dictionary = info.engine.name() == "InnoDB" && !info.is_temporary;
    let space = create.tablespace.as_deref();
    table.tablespace_id = fill_dd_tablespace_id_or_name(thd, &mut table.options, space, in_dictionary)?;
    if space == Some("mysql") && schema.name != "mysql" && !thd.is_dd_system_thread() {
        let args = [info.table_name.into(), "mysql".into()];
        return Err(thd.my_error(ER_RESERVED_TABLESPACE_NAME, &args));
    }
    if has_generated_invisible_primary_key(info) {
        table.options.set_bool("gipk", true);
        table.indexes[0].options.set_bool("gipk", true);
        table.columns[0].options.set_bool("gipk", true);
    }
    Ok(table)
}
