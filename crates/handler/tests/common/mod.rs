//! What the tests of several crates share: a column from its text in CREATE TABLE.
#![allow(dead_code)]

use handler::*;
use session::{Reported, Thd};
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
