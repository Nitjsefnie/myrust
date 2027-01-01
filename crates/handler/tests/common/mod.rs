//! What the tests of several crates share: columns and tables from their text in CREATE TABLE.
#![allow(dead_code)]

use handler::*;
use session::{Reported, Thd};
use std::sync::Arc;
use strings::*;

/// A column as CREATE TABLE has it, with what the parser does for it.
pub fn column_of(thd: &mut Thd, text: &str, default_charset: &'static CharsetInfo) -> Result<CreateField, Reported> {
    let (name, rest) = text.split_at(text.find([' ', '(']).unwrap_or(text.len()));
    let (args, rest) = match rest.strip_prefix('(') {
        Some(rest) => rest.split_once(')').unwrap(),
        None => ("", rest),
    };
    let modifier = |word: &str, flag| if rest.contains(word) { flag } else { 0 };
    let flags = modifier("not null", NOT_NULL_FLAG)
        | modifier("unsigned", UNSIGNED_FLAG)
        | modifier("zerofill", ZEROFILL_FLAG | UNSIGNED_FLAG)
        | modifier("auto_increment", AUTO_INCREMENT_FLAG | NOT_NULL_FLAG);
    let word_after = |word: &str| {
        rest.split_once(word)
            .map(|(_, rest)| rest.split(' ').next().unwrap().as_bytes())
    };
    let charset = match (word_after("collate "), word_after("character set ")) {
        (Some(name), _) => find_by_name(name).unwrap(),
        (_, Some(b"binary")) => my_charset_bin,
        (_, Some(name)) => find_primary(name).unwrap(),
        _ if name.contains("binary") || name.contains("blob") || name == "vector" => my_charset_bin,
        _ => default_charset,
    };
    let default = rest.split_once("default '").map(|(_, rest)| {
        let text = rest.split('\'').next().unwrap();
        ConstantValue::Str(SqlString::from_bytes(text.as_bytes(), my_charset_utf8mb4_0900_ai_ci))
    });
    let (mut length, mut decimals) = match args.split_once(',') {
        Some((length, decimals)) => (Some(length), Some(decimals)),
        None => (Some(args).filter(|a| !a.is_empty()), None),
    };
    use FieldType::*;
    let field_type = match name {
        "tinyint" => Tiny,
        "smallint" => Short,
        "mediumint" => Int24,
        "int" => Long,
        "bigint" => Longlong,
        "float" => Float,
        "double" => Double,
        "decimal" => Newdecimal,
        "year" => Year,
        "date" => Date,
        "time" => Time2,
        "datetime" => Datetime2,
        "timestamp" => Timestamp2,
        "char" | "binary" => String,
        "varchar" | "varbinary" => Varchar,
        "tinyblob" | "tinytext" => TinyBlob,
        "text" | "blob" => Blob,
        "mediumblob" | "mediumtext" => MediumBlob,
        "longblob" | "longtext" => LongBlob,
        "bit" => Bit,
        "enum" => Enum,
        "set" => Set,
        "json" => Json,
        "vector" => Vector,
        _ => Geometry,
    };
    let geometry_type = match name {
        "point" => GeometryType::Point,
        "multipolygon" => GeometryType::Multipolygon,
        "geometrycollection" => GeometryType::Geometrycollection,
        _ => GeometryType::Geometry,
    };
    let bytes = match (name, length) {
        ("vector", n) => Some((n.map_or(2048, |n| n.parse::<u32>().unwrap()) * VECTOR_PRECISION).to_string()),
        ("char" | "bit", None) => Some("1".to_owned()),
        _ => None,
    };
    length = bytes.as_deref().or(length);
    let mut interval = None;
    if matches!(field_type, Enum | Set) {
        let names = args.split("',").map(|v| {
            let v = v.strip_prefix('\'').unwrap();
            let v = v.strip_suffix('\'').unwrap_or(v);
            v.replace("''", "'").replace("\\\\", "\\").into_bytes().into()
        });
        interval = Some(std::sync::Arc::new(Typelib { names: names.collect() }));
        (length, decimals) = (None, None);
    } else if field_type.is_temporal() {
        (length, decimals) = (None, length);
    }
    let mut column = CreateField::init(
        thd,
        "c",
        field_type,
        length.map(str::as_bytes),
        decimals.map(str::as_bytes),
        flags,
        default,
        false,
        false,
        b"",
        None,
        Vec::new(),
        Some(charset),
        true,
        geometry_type,
        None,
        None,
        None,
        None,
        HiddenType::Visible,
        false,
    )?;
    column.interval = interval;
    column.is_unsigned = flags & UNSIGNED_FLAG != 0;
    column.is_zerofill = flags & ZEROFILL_FLAG != 0;
    Ok(column)
}

/// The field of a type as the cases write it.
pub fn field_of(thd: &mut Thd, sql_type: &str) -> Field {
    let place = FieldPlace {
        offset: 3,
        null_bit: 6,
        ..FieldPlace::default()
    };
    let column = column_of(thd, sql_type, my_charset_utf8mb4_0900_ai_ci).unwrap();
    let mut field = column.make_field(place).unwrap();
    // As dd_table_share.cc does.
    field.flags |= column.flags & NO_DEFAULT_VALUE_FLAG;
    field
}

/// `sort_keys` of sql_table.cc: the order that CREATE TABLE gives keys.
fn key_rank(key: &KeyDefinition, columns: &[CreateField]) -> [bool; 4] {
    if !matches!(key.index_type, IndexType::Primary | IndexType::Unique) {
        return [true; 4];
    }
    let any = |is: fn(&KeyElement, &CreateField) -> bool| {
        let mut elements = key.elements.iter();
        elements.any(|e| is(e, &columns[e.column as usize]))
    };
    let nullable = any(|_, column| column.is_nullable);
    let has_prefix = any(|e, column| e.length != column.key_length() as u32);
    [false, nullable, key.index_type != IndexType::Primary, has_prefix]
}

/// The table `core.t` of CREATE TABLE: columns `c0`, `c1`, … of these types, and keys as `PRIMARY c0`, `UNIQUE k1 c0,c1(3) DESC` or
/// `KEY k2 c1 USING HASH`.
pub fn table_of(
    thd: &mut Thd,
    engine: Arc<dyn Handlerton>,
    row_type: RowType,
    column_types: &[&str],
    keys: &[&str],
) -> TableShare {
    let file = engine.create_handler(false);
    let treat_bit_as_char = file.table_flags(thd) & HA_CAN_BIT_FIELD == 0;
    let mut columns: Vec<_> = (column_types.iter().enumerate())
        .map(|(i, text)| {
            let mut column = column_of(thd, text, my_charset_utf8mb4_0900_ai_ci).unwrap();
            column.field_name = format!("c{i}");
            // As `prepare_create_field` does.
            column.treat_bit_as_char = treat_bit_as_char && column.sql_type == FieldType::Bit;
            column
        })
        .collect();
    let mut definitions: Vec<_> = keys
        .iter()
        .map(|text| {
            let (text, algorithm) = match text.split_once(" USING ") {
                Some((text, "HASH")) => (text, KeyAlgorithm::Hash),
                Some((text, _)) => (text, KeyAlgorithm::Btree),
                None => (*text, file.get_default_index_algorithm()),
            };
            let (index_type, rest) = text.split_once(' ').unwrap();
            let (index_type, (name, parts)) = match index_type {
                "PRIMARY" => (IndexType::Primary, ("PRIMARY", rest)),
                "UNIQUE" => (IndexType::Unique, rest.split_once(' ').unwrap()),
                _ => (IndexType::Multiple, rest.split_once(' ').unwrap()),
            };
            let mut flags = 0;
            let elements = parts.split(',').enumerate().map(|(place, part)| {
                let (part, descending) = match part.strip_suffix(" DESC") {
                    Some(part) => (part, true),
                    None => (part, false),
                };
                let (column, prefix) = part.split_once('(').unwrap_or((part, ""));
                let number: u16 = column[1..].parse().unwrap();
                let column = &mut columns[number as usize];
                let whole = column.key_length() as u32;
                let prefix: Option<u32> = prefix.trim_end_matches(')').parse().ok();
                if index_type == IndexType::Primary && column.is_nullable {
                    column.is_nullable = false;
                    column.flags |= NOT_NULL_FLAG | NO_DEFAULT_VALUE_FLAG;
                }
                let blob = column.sql_type.is_blob();
                let length = prefix.map_or(whole, |n| n * column.charset.mbmaxlen);
                let length = if blob { length } else { length.min(whole) };
                // `prepare_key_column`: an engine that can packs long texts.
                let is_varchar = column.sql_type == FieldType::Varchar;
                // `f_is_blob` takes the decimals of a number for the flag of a blob.
                let phony = matches!(column.sql_type, FieldType::Newdecimal | FieldType::Double);
                let blob = blob || (phony && column.decimals & 4 != 0);
                if length >= 8 && (blob || is_varchar || column.sql_type == FieldType::String) {
                    let whole = is_varchar || (blob && place == 0);
                    flags |= if whole { HA_BINARY_PACK_KEY } else { HA_PACK_KEY };
                }
                KeyElement {
                    column: number,
                    length,
                    descending,
                }
            });
            let elements = elements.collect();
            KeyDefinition {
                name: name.to_owned(),
                index_type,
                algorithm,
                is_visible: true,
                elements,
                flags,
                ..KeyDefinition::default()
            }
        })
        .collect();
    definitions.sort_by_key(|key| key_rank(key, &columns));
    let packed =
        |c: &CreateField| c.sql_type.is_blob() || c.sql_type == FieldType::Varchar && row_type != RowType::Fixed;
    let pack_record = row_type == RowType::Dynamic || columns.iter().any(packed);
    let columns = columns
        .iter()
        .map(|c| ColumnDefinition::from_create_field(thd, c).unwrap())
        .collect();
    let share = TableShare {
        db: "core".to_owned(),
        table_name: "t".to_owned(),
        normalized_path: "./core/t".to_owned(),
        row_type,
        db_create_options: if pack_record { HA_OPTION_PACK_RECORD } else { 0 },
        ..TableShare::new(engine)
    };
    share.from_definition(thd, columns, &definitions).unwrap()
}
