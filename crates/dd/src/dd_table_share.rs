// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd_table_share.cc.

//! From the dictionary's object to the table that a statement opens. `TableShare::from_definition` computes the rest.

use crate::dd_table::HA_OPTION_CREATE_EXTERNAL_TABLE;
use crate::types::{Column, Table, *};
use crate::{DictionaryClient, INVALID_OBJECT_ID, Kind};
use errors::*;
use handler::{TableShare, *};
use session::charset::CollationId;
use session::sql_plugin::find_plugin;
use session::{Reported, Thd};
use std::borrow::Cow;
use std::sync::Arc;
use strings::CharsetInfo;

/// `dd_get_old_field_type`
pub fn dd_get_old_field_type(column_type: EnumColumnTypes) -> FieldType {
    use EnumColumnTypes as C;
    match column_type {
        C::Decimal => FieldType::Decimal,
        C::Tiny => FieldType::Tiny,
        C::Short => FieldType::Short,
        C::Long => FieldType::Long,
        C::Float => FieldType::Float,
        C::Double => FieldType::Double,
        C::TypeNull => FieldType::Null,
        C::Timestamp => FieldType::Timestamp,
        C::Longlong => FieldType::Longlong,
        C::Int24 => FieldType::Int24,
        C::Date => FieldType::Date,
        C::Time => FieldType::Time,
        C::Datetime => FieldType::Datetime,
        C::Year => FieldType::Year,
        C::Newdate => FieldType::Newdate,
        C::Varchar => FieldType::Varchar,
        C::Bit => FieldType::Bit,
        C::Timestamp2 => FieldType::Timestamp2,
        C::Datetime2 => FieldType::Datetime2,
        C::Time2 => FieldType::Time2,
        C::Newdecimal => FieldType::Newdecimal,
        C::Enum => FieldType::Enum,
        C::Set => FieldType::Set,
        C::TinyBlob => FieldType::TinyBlob,
        C::MediumBlob => FieldType::MediumBlob,
        C::LongBlob => FieldType::LongBlob,
        C::Blob => FieldType::Blob,
        C::VarString => FieldType::VarString,
        C::String => FieldType::String,
        C::Geometry => FieldType::Geometry,
        C::Json => FieldType::Json,
        C::Vector => FieldType::Vector,
    }
}

pub fn dd_get_old_row_format(format: EnumRowFormat) -> RowType {
    match format {
        EnumRowFormat::Fixed => RowType::Fixed,
        EnumRowFormat::Dynamic => RowType::Dynamic,
        EnumRowFormat::Compressed => RowType::Compressed,
        EnumRowFormat::Redundant => RowType::Redundant,
        EnumRowFormat::Compact => RowType::Compact,
        EnumRowFormat::Paged => RowType::Paged,
    }
}

fn collation(id: u64) -> Option<&'static CharsetInfo> {
    u16::try_from(id).ok().and_then(|id| CollationId(id).get())
}

/// `get_auto_flags`
fn get_auto_flags(column: &Column) -> u8 {
    let mut flags = 0;
    if column.default_option.starts_with(b"CURRENT_TIMESTAMP") {
        flags |= DEFAULT_NOW;
    } else if !column.default_option.is_empty() {
        flags |= GENERATED_FROM_EXPRESSION;
    }
    if !column.update_option.is_empty() {
        flags |= ON_UPDATE_NOW;
    }
    if column.is_auto_increment {
        flags |= NEXT_NUMBER;
    }
    flags
}

/// `make_field(dd::Column)`: what it hands to the other one.
fn field_definition<'a>(column: &'a Column, charset: &'static CharsetInfo) -> FieldDefinition<'a> {
    let field_type = dd_get_old_field_type(column.type_);
    let is_enum = matches!(field_type, FieldType::Enum | FieldType::Set);
    let interval = is_enum.then(|| {
        let mut names = vec![Box::default(); column.elements.len()];
        for element in &column.elements {
            names[element.index as usize - 1] = element.name.as_slice().into();
        }
        Arc::new(Typelib { names })
    });
    let decimals = match field_type {
        FieldType::Decimal | FieldType::Newdecimal => column.numeric_scale,
        FieldType::Float | FieldType::Double if column.numeric_scale_null => DECIMAL_NOT_SPECIFIED as u32,
        FieldType::Float | FieldType::Double => column.numeric_scale,
        _ => 0,
    };
    const GEOMETRIES: [GeometryType; 8] = [
        GeometryType::Geometry,
        GeometryType::Point,
        GeometryType::Linestring,
        GeometryType::Polygon,
        GeometryType::Multipoint,
        GeometryType::Multilinestring,
        GeometryType::Multipolygon,
        GeometryType::Geometrycollection,
    ];
    let geom_type = column
        .options
        .get("geom_type")
        .and_then(|n: usize| GEOMETRIES.get(n).copied());
    FieldDefinition {
        field_type,
        field_length: column.char_length as u32,
        charset,
        geom_type: geom_type.unwrap_or(GeometryType::Geometry),
        auto_flags: get_auto_flags(column),
        interval,
        field_name: &column.name,
        is_nullable: column.is_nullable,
        is_zerofill: column.is_zerofill,
        is_unsigned: column.is_unsigned,
        decimals,
        treat_bit_as_char: column.options.get_bool("treat_bit_as_char").unwrap_or(false),
        pack_length_override: 0,
        srid: column.srs_id.0,
        is_array: column.options.get_bool("is_array").unwrap_or(false),
    }
}

/// `fill_column_from_dd`
fn column_definition<'a>(
    thd: &mut Thd,
    share: &TableShare,
    column: &'a Column,
) -> Result<ColumnDefinition<'a>, Reported> {
    let Some(charset) = collation(column.collation_id) else {
        let text = format!(
            "invalid collation id {} for table {}, column {}",
            column.collation_id, share.table_name, column.name
        );
        return Err(thd.my_message(ER_UNKNOWN_COLLATION, text.into_bytes()));
    };
    let field = field_definition(column, charset);
    let generator = |expr: &[u8], stored| {
        Some(Box::new(ValueGenerator {
            expr: expr.to_vec(),
            stored,
            base_columns: Bitmap::new(0),
            named_columns: Bitmap::new(0),
        }))
    };
    let has_expression = field.auto_flags & GENERATED_FROM_EXPRESSION != 0;
    Ok(ColumnDefinition {
        gcol_info: if column.is_generated() {
            generator(&column.generation_expression, !column.is_virtual)
        } else {
            None
        },
        default_val_expr: if has_expression {
            generator(&column.default_option, true)
        } else {
            None
        },
        field,
        default_value: (!column.default_value_null).then(|| Cow::Borrowed(&column.default_value[..])),
        has_no_default: column.has_no_default,
        masking_policy: column.options.get_str("masking_policy").map(Into::into),
        comment: column.comment.as_bytes(),
        hidden: match column.hidden {
            ColumnHidden::Visible => HiddenType::Visible,
            ColumnHidden::HiddenSe => HiddenType::HiddenSe,
            ColumnHidden::HiddenSql => HiddenType::HiddenSql,
            ColumnHidden::HiddenUser => HiddenType::HiddenUser,
        },
        not_secondary: column.options.exists("not_secondary"),
        storage: column.options.get("storage").unwrap_or(0),
        column_format: column.options.get("column_format").unwrap_or(0),
        engine_attribute: column.engine_attribute.as_bytes(),
        secondary_engine_attribute: column.secondary_engine_attribute.as_bytes(),
    })
}

/// `fill_index_from_dd`, `fill_index_elements_from_dd`; `columns` has the number of each column among those that the server sees.
fn key_definition(index: &Index, columns: &[u16]) -> KeyDefinition {
    let element = |e: &IndexElement| KeyElement {
        column: columns[e.column_opx as usize],
        length: e.length,
        descending: e.order == EnumIndexElementOrder::Desc,
    };
    KeyDefinition {
        name: index.name.clone(),
        index_type: match index.type_ {
            EnumIndexType::Primary => IndexType::Primary,
            EnumIndexType::Unique => IndexType::Unique,
            EnumIndexType::Multiple => IndexType::Multiple,
            EnumIndexType::Fulltext => IndexType::Fulltext,
            EnumIndexType::Spatial => IndexType::Spatial,
        },
        algorithm: match index.algorithm {
            EnumIndexAlgorithm::SeSpecific => KeyAlgorithm::SeSpecific,
            EnumIndexAlgorithm::Btree => KeyAlgorithm::Btree,
            EnumIndexAlgorithm::Rtree => KeyAlgorithm::Rtree,
            EnumIndexAlgorithm::Hash => KeyAlgorithm::Hash,
            EnumIndexAlgorithm::Fulltext => KeyAlgorithm::Fulltext,
        },
        is_algorithm_explicit: index.is_algorithm_explicit,
        is_visible: index.is_visible,
        is_generated: index.is_generated,
        flags: index.options.get("flags").unwrap_or(0),
        elements: index.elements.iter().filter(|e| !e.hidden).map(element).collect(),
        block_size: index.options.get("block_size"),
        parser_name: index.options.get_str("parser_name").map(Into::into),
        comment: index.comment.as_bytes().to_vec(),
        engine_attribute: index.engine_attribute.as_bytes().to_vec(),
        secondary_engine_attribute: index.secondary_engine_attribute.as_bytes().to_vec(),
    }
}

/// What `open_table_def` is told of the table beside its object.
#[derive(Clone, Debug)]
pub struct OpenAs<'a> {
    pub db: &'a str,
    pub table_name: &'a str,
    /// `./db/table`, with the names as they are in file names.
    pub path: &'a str,
    pub category: TableCategory,
    pub tmp_table: TmpTableType,
    pub table_map_id: u64,
}

/// `fill_share_from_dd`: the options of the table.
fn fill_share_from_dd(
    thd: &mut Thd,
    table: &Arc<Table>,
    open: &OpenAs,
    db_type: Arc<dyn Handlerton>,
) -> Result<TableShare, Reported> {
    let options = &table.options;
    let number = |key: &str| options.get::<u64>(key).unwrap_or(0);
    let is = |key: &str| options.get_bool(key);
    let mut create_options = 0;
    for (set, bit) in [
        (is("pack_record") == Some(true), HA_OPTION_PACK_RECORD),
        (is("pack_keys") == Some(true), HA_OPTION_PACK_KEYS),
        (is("pack_keys") == Some(false), HA_OPTION_NO_PACK_KEYS),
        (is("checksum") == Some(true), HA_OPTION_CHECKSUM),
        (is("delay_key_write") == Some(true), HA_OPTION_DELAY_KEY_WRITE),
        (is("stats_persistent") == Some(true), HA_OPTION_STATS_PERSISTENT),
        (is("stats_persistent") == Some(false), HA_OPTION_NO_STATS_PERSISTENT),
        (
            is("create_external_table") == Some(true),
            HA_OPTION_CREATE_EXTERNAL_TABLE,
        ),
    ] {
        if set {
            create_options |= bit;
        }
    }
    let charset = collation(table.collation_id);
    let default = || {
        session::system_variables::global_system_variables()
            .collation_server
            .get()
    };
    // get_tablespace_name
    let tablespace = match options.get_str("tablespace") {
        Some(name) => Some(name.to_owned()),
        None if table.tablespace_id.0 == INVALID_OBJECT_ID => None,
        None => {
            let space = DictionaryClient::acquire_by_id(thd, Kind::Tablespace, table.tablespace_id.0)?;
            let Some(space) = space else {
                let args = [table.tablespace_id.0.into()];
                return Err(thd.my_error(ER_INVALID_DD_OBJECT_ID, &args));
            };
            // Only one that the statement named is told of.
            is("explicit_tablespace")
                .unwrap_or(false)
                .then(|| space.name().to_owned())
        }
    };
    let row_type = options.get::<u64>("row_type").and_then(EnumRowFormat::from_number);
    let bytes = |key: &str| options.get_str(key).map(|s| s.as_bytes().to_vec());
    Ok(TableShare {
        db: open.db.into(),
        table_name: open.table_name.into(),
        normalized_path: open.path.into(),
        category: open.category,
        tmp_table: open.tmp_table,
        partitioned: table.partition_type != EnumPartitionType::None,
        table_charset: charset.or_else(default).expect("the server has a character set"),
        row_type: row_type.map_or(RowType::Default, dd_get_old_row_format),
        real_row_type: dd_get_old_row_format(table.row_format),
        comment: table.comment.as_bytes().to_vec(),
        min_rows: number("min_rows"),
        max_rows: number("max_rows"),
        avg_row_length: number("avg_row_length") as u32,
        key_block_size: number("key_block_size") as u32,
        stats_sample_pages: number("stats_sample_pages") as u32,
        stats_auto_recalc: match number("stats_auto_recalc") {
            0 => None,
            n => Some(n == 1),
        },
        db_create_options: create_options,
        compress: bytes("compress").unwrap_or_default(),
        encrypt_type: bytes("encrypt_type").unwrap_or_default(),
        connect_string: bytes("connection_string").unwrap_or_default(),
        secondary_engine: bytes("secondary_engine"),
        secondary_load: is("secondary_load").unwrap_or(false),
        engine_attribute: table.engine_attribute.as_bytes().to_vec(),
        secondary_engine_attribute: table.secondary_engine_attribute.as_bytes().to_vec(),
        table_map_id: open.table_map_id,
        tablespace,
        mysql_version: table.mysql_version_id,
        dd_table: Some(table.clone()),
        ..TableShare::new(db_type)
    })
}

/// `open_table_def`. `db_type` is the engine that `table.engine` names, which the caller has looked up. What the share has
/// no member for (foreign keys, checks, triggers, partitions) is read from the object, `share.dd_table`.
pub fn open_table_def(
    thd: &mut Thd,
    table: &Arc<Table>,
    open: &OpenAs,
    db_type: Arc<dyn Handlerton>,
) -> Result<TableShare, Reported> {
    let share = fill_share_from_dd(thd, table, open, db_type)?;
    let mut columns = Vec::with_capacity(table.columns.len());
    // The numbers of the columns among those that the server sees.
    let mut numbers = Vec::with_capacity(table.columns.len());
    for column in &table.columns {
        numbers.push(columns.len() as u16);
        if !column.is_se_hidden() {
            columns.push(column_definition(thd, &share, column)?);
        }
    }
    let seen = table.indexes.iter().filter(|i| !i.hidden);
    for parser in seen.clone().filter_map(|index| index.options.get_str("parser_name")) {
        if !find_plugin(parser).is_some_and(|p| p.is_active()) {
            return Err(thd.my_error(ER_PLUGIN_IS_NOT_LOADED, &[parser.into()]));
        }
    }
    let keys: Vec<_> = seen.map(|index| key_definition(index, &numbers)).collect();
    share.from_definition(thd, columns, &keys)
}
