// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/admin_cmd_index.cc, plugin/x/src/index_field.cc, plugin/x/src/index_array_field.cc.

//! Indexes of a collection: each member of the document that one covers gets a generated column of its own, or an expression if it is an
//! array.

use crate::admin_cmd_arguments::Arguments;
use crate::admin_cmd_collection_handler::{generate_hash, invalid_collection, invalid_schema};
use crate::client::Client;
use crate::command_delegate::CollectDelegate;
use crate::log_plugin;
use crate::query_string_builder::QueryStringBuilder;
use crate::session::Session;
use crate::xpl_error::*;
use crate::xpl_regex::Regex;
use error_log::ERROR_LEVEL;
use errors::*;
use std::sync::LazyLock;

fn wrong_value(text: impl Into<Vec<u8>>) -> ErrorCode {
    ErrorCode::new(ER_X_CMD_ARGUMENT_VALUE, text)
}

fn table_is_missing(schema: &[u8], collection: &[u8]) -> ErrorCode {
    let text = format!("Invalid collection name: {}.{}", lossy(schema), lossy(collection));
    ErrorCode::new(ER_X_BAD_TABLE, text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndexType {
    Index,
    Spatial,
    Fulltext,
}

impl IndexType {
    fn of_name(name: &[u8]) -> Option<IndexType> {
        match &name.to_ascii_uppercase()[..] {
            b"INDEX" => Some(IndexType::Index),
            b"SPATIAL" => Some(IndexType::Spatial),
            b"FULLTEXT" => Some(IndexType::Fulltext),
            _ => None,
        }
    }

    /// `get_default_field_type`
    fn default_field_type(self, is_array: bool) -> &'static str {
        match self {
            IndexType::Index if is_array => "CHAR(64)",
            IndexType::Index => "TEXT(64)",
            IndexType::Spatial => "GEOJSON",
            IndexType::Fulltext => "FULLTEXT",
        }
    }
}

/// `Index_field_info`
struct FieldInfo {
    path: Vec<u8>,
    field_type: String,
    is_required: bool,
    options: Option<u64>,
    srid: Option<u64>,
}

/// What stands between the name of a generated column and its value
#[derive(Clone, Debug, PartialEq, Eq)]
enum FieldKind {
    /// `Index_numeric_field`
    Numeric,
    /// `Index_string_field`, `Index_binary_field`, `Index_text_field`: what is added to the column in the index
    String {
        length: String,
    },
    Geojson {
        options: i64,
        srid: i64,
    },
}

/// `Index_field_interface`
enum Field {
    Column {
        name: String,
        /// Of the column, as the statement has it
        column_type: String,
        kind: FieldKind,
        is_virtual: bool,
        path: Vec<u8>,
        is_required: bool,
    },
    /// `Index_array_field`
    Array { path: Vec<u8>, field_type: String },
}

/// `get_prefix`
fn prefix(name: &str, precision: i32, scale: i32, is_unsigned: bool, is_required: bool) -> String {
    let mut result = format!("$ix_{name}");
    if precision > 0 {
        result += &precision.to_string();
    }
    if scale > 0 {
        result += &format!("_{scale}");
    }
    result += "_";
    if is_unsigned || is_required {
        let traits = [(is_unsigned, "u"), (is_required, "r")];
        traits.iter().filter(|t| t.0).for_each(|t| result += t.1);
        result += "_";
    }
    result
}

/// `docpath_hash`: of the path without its `$.`
fn docpath_hash(path: &[u8]) -> String {
    generate_hash(if path.len() > 2 { &path[2..] } else { path })
}

/// `get_virtual_column_name`: the same member with the same type has the same column, whatever index asks for it.
fn virtual_column_name(name: &str, type_name: &str, path: &[u8], is_required: bool) -> String {
    static DETAILS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\w+(?:\(([0-9]+)(?: *, *([0-9]+))?\))?( +UNSIGNED)?.*"));
    let groups = DETAILS.groups(type_name.as_bytes()).unwrap_or_default();
    let number = |i: usize| groups.get(i).and_then(|digits| digits.parse().ok()).unwrap_or(-1);
    let is_unsigned = groups.get(3).is_some_and(|group| !group.is_empty());
    prefix(name, number(1), number(2), is_unsigned, is_required) + &docpath_hash(path)
}

impl Field {
    /// `Index_array_field::create`
    fn of_array(info: FieldInfo) -> Result<Field> {
        static TYPES: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"^(BINARY(\([[:digit:]]+\))?|DATE|DATETIME|TIME|CHAR(\([[:digit:]]+\))?|DECIMAL(\([[:digit:]]+(,[[:digit:]]+)?\))?|SIGNED( INTEGER)?|UNSIGNED( INTEGER)?){1}$",
            )
        });
        if !TYPES.matches(info.field_type.as_bytes()) {
            let text = format!(
                "Invalid or unsupported type specification for array index '{}'",
                info.field_type
            );
            return Err(wrong_value(text));
        }
        if info.is_required || info.options.is_some() || info.srid.is_some() {
            return Err(unsupported_argument(&info.path));
        }
        Ok(Field::Array {
            path: info.path,
            field_type: info.field_type,
        })
    }

    /// `Index_field::create`
    fn of_member(is_virtual_allowed: bool, info: FieldInfo) -> Result<Field> {
        static TYPES: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"(BIT)(?:\([0-9]+\))?|",
                r"(TINYINT|SMALLINT|MEDIUMINT|INT|INTEGER|BIGINT)(?:\([0-9]+\))?(?: +UNSIGNED)?|",
                r"(DECIMAL|FLOAT|DOUBLE|REAL|NUMERIC)(?:\([0-9]+(?: *, *[0-9]+)?\))?(?: +UNSIGNED)?|",
                r"(DATE)|(TIME|TIMESTAMP|DATETIME)(?:\([0-6]\))?|(YEAR)(?:\(4\))?|",
                r"(BLOB)(?:(\([0-9]+\)))?|",
                r"(CHAR|TEXT)(?:(\([0-9]+\)))?(?: +(?:CHARACTER SET|CHARSET) +\w+)?(?: +COLLATE +\w+)?|",
                r"(GEOJSON|FULLTEXT)",
            ))
        });
        let FieldInfo {
            path,
            field_type,
            is_required,
            options,
            srid,
        } = info;
        let groups = TYPES.groups(field_type.as_bytes()).ok_or_else(|| {
            let text = format!("Invalid or unsupported type specification '{field_type}'");
            wrong_value(text)
        })?;
        let mut groups = groups.into_iter().skip(1).filter(|group| !group.is_empty());
        let type_name = groups.next().unwrap_or_default().to_ascii_uppercase();
        let length = groups.next().unwrap_or_default();
        if type_name != "GEOJSON" && (options.is_some() || srid.is_some()) {
            return Err(unsupported_argument(&path));
        }
        let no_length = FieldKind::String { length: String::new() };
        let (short, kind) = match type_name.as_str() {
            "TINYINT" => ("it", FieldKind::Numeric),
            "SMALLINT" => ("is", FieldKind::Numeric),
            "MEDIUMINT" => ("im", FieldKind::Numeric),
            "INT" | "INTEGER" => ("i", FieldKind::Numeric),
            "BIGINT" => ("ib", FieldKind::Numeric),
            "REAL" => ("fr", FieldKind::Numeric),
            "FLOAT" => ("f", FieldKind::Numeric),
            "DOUBLE" => ("fd", FieldKind::Numeric),
            "DECIMAL" => ("xd", FieldKind::Numeric),
            "NUMERIC" => ("xn", FieldKind::Numeric),
            "DATE" => ("d", no_length),
            "TIME" => ("dt", no_length),
            "TIMESTAMP" => ("ds", no_length),
            "DATETIME" => ("dd", no_length),
            "YEAR" => ("dy", no_length),
            "BIT" => ("t", no_length),
            "CHAR" => ("c", no_length),
            "BLOB" => ("bt", FieldKind::String { length }),
            "TEXT" => ("t", FieldKind::String { length }),
            "GEOJSON" => {
                let kind = FieldKind::Geojson {
                    options: options.map_or(1, |n| n as i64),
                    srid: srid.map_or(4326, |n| n as i64),
                };
                ("gj", kind)
            }
            _ => ("ft", no_length),
        };
        let is_plain = matches!(type_name.as_str(), "GEOJSON" | "FULLTEXT");
        let name = match is_plain {
            true => prefix(short, -1, -1, false, is_required) + &docpath_hash(&path),
            false => virtual_column_name(short, &field_type, &path, is_required),
        };
        let column_type = match (type_name.as_str(), &kind) {
            ("GEOJSON", _) => "GEOMETRY".into(),
            ("FULLTEXT", _) => "TEXT".into(),
            // The length belongs to the index, not to the column.
            ("TEXT", FieldKind::String { length }) => field_type.replacen(length, "", 1),
            _ => field_type,
        };
        Ok(Field::Column {
            name,
            column_type,
            kind,
            is_virtual: is_virtual_allowed && !is_plain,
            path,
            is_required,
        })
    }

    fn is_required(&self) -> bool {
        matches!(self, Field::Column { is_required: true, .. })
    }

    /// `add_column`
    fn add_column(&self, qb: &mut QueryStringBuilder) {
        let Field::Column {
            name,
            column_type,
            kind,
            is_virtual,
            path,
            is_required,
        } = self
        else {
            return;
        };
        qb.put(" ADD COLUMN ")
            .quote_identifier(name.as_bytes())
            .put(" ")
            .put(column_type)
            .put(" GENERATED ALWAYS AS (");
        match kind {
            FieldKind::Numeric => qb.put("JSON_EXTRACT(doc, ").quote_string(path).put(")"),
            FieldKind::String { .. } => qb.put("JSON_UNQUOTE(JSON_EXTRACT(doc, ").quote_string(path).put("))"),
            FieldKind::Geojson { options, srid } => qb
                .put("ST_GEOMFROMGEOJSON(JSON_EXTRACT(doc, ")
                .quote_string(path)
                .put(format!("),{options},{srid})")),
        };
        qb.put(") ").put(if *is_virtual { "VIRTUAL" } else { "STORED" });
        if *is_required {
            qb.put(" NOT NULL");
        }
        if let FieldKind::Geojson { srid, .. } = kind {
            qb.put(format!(" SRID {srid}"));
        }
        qb.put(",");
    }

    /// `add_field`
    fn add_field(&self, qb: &mut QueryStringBuilder) {
        match self {
            Field::Column { name, kind, .. } => {
                qb.quote_identifier(name.as_bytes());
                if let FieldKind::String { length } = kind {
                    qb.put(length);
                }
            }
            Field::Array { path, field_type } => {
                qb.put("(CAST(JSON_EXTRACT(`doc`,")
                    .quote_string(path)
                    .put(") AS ")
                    .put(field_type)
                    .put(" ARRAY))");
            }
        }
    }
}

fn unsupported_argument(path: &[u8]) -> ErrorCode {
    wrong_value(format!("Unsupported argument specification for '{}'", lossy(path)))
}

/// `create_field`
fn create_field(is_virtual_allowed: bool, index_type: IndexType, constraint: &mut Arguments<'_>) -> Result<Field> {
    let path = constraint.docpath(["field", "member"])?;
    let field_type = constraint.optional_string("type")?.unwrap_or_default();
    let is_required = constraint.optional_bool("required")?;
    let (options, srid) = (constraint.optional_uint("options")?, constraint.optional_uint("srid")?);
    let is_array = constraint.optional_bool("array")?;
    let info = FieldInfo {
        path,
        field_type: match field_type.is_empty() {
            true => index_type.default_field_type(is_array).into(),
            false => lossy(&field_type),
        },
        is_required,
        options: options.filter(|n| *n != u64::MAX),
        srid: srid.filter(|n| *n != u64::MAX),
    };
    match is_array {
        true => Field::of_array(info),
        false => Field::of_member(is_virtual_allowed, info),
    }
}

impl Session {
    /// `is_table_support_virtual_columns`: a virtual column can be in an index of InnoDB.
    fn supports_virtual_columns(&mut self, schema: &[u8], name: &[u8]) -> Result<bool> {
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("SHOW CREATE TABLE ")
            .quote_identifier(schema)
            .put(".")
            .quote_identifier(name);
        let internal_error = || ErrorCode::new(ER_INTERNAL_ERROR, "Error executing statement");
        let result = self.sql.query(qb.get()).map_err(|error| match error.error {
            ER_INTERNAL_ERROR => error,
            _ => table_is_missing(schema, name),
        })?;
        let full_name = format!("{}.{}", lossy(schema), lossy(name));
        if result.rows.len() != 1 {
            let count = result.rows.len() as u64;
            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_GET_CREATION_STMT, &full_name, count);
            return Err(internal_error());
        }
        let statement = result.row(0).and_then(|mut row| {
            row.string()?;
            Ok(lossy(row.string()?.unwrap_or_default()))
        });
        let statement = statement.map_err(|_| table_is_missing(schema, name))?;
        let Some(at) = statement.find("ENGINE=") else {
            log_plugin!(
                ERROR_LEVEL,
                ER_XPLUGIN_FAILED_TO_GET_ENGINE_INFO,
                &full_name,
                &statement
            );
            return Err(internal_error());
        };
        Ok(statement[at..].starts_with("ENGINE=InnoDB"))
    }

    fn has_column(&mut self, schema: &[u8], table: &[u8], name: &str) -> Result<bool> {
        let mut qb = self.sql.query_string_builder();
        qb.put("SHOW COLUMNS FROM ")
            .quote_identifier(schema)
            .put(".")
            .quote_identifier(table)
            .put(" WHERE Field = ")
            .quote_string(name.as_bytes());
        Ok(!self.sql.query(qb.get())?.rows.is_empty())
    }

    /// `Admin_command_index::create`
    pub fn create_collection_index(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_create_collection_index, 1);
        let (schema, collection) = (args.string("schema")?, args.string("collection")?);
        let index_name = args.string("name")?;
        let is_unique = args.bool("unique")?;
        let type_name = args.optional_string("type")?.unwrap_or(b"INDEX".to_vec());
        let parser = args.optional_string("with_parser")?.unwrap_or_default();
        let mut constraints = args.objects(["fields", "constraint"])?;
        if schema.is_empty() {
            return Err(ErrorCode::new(ER_X_BAD_SCHEMA, "Invalid schema ''"));
        }
        if collection.is_empty() {
            return Err(ErrorCode::new(ER_X_BAD_TABLE, "Invalid collection name ''"));
        }
        if index_name.is_empty() {
            return Err(wrong_value("Argument value '' for index name is invalid"));
        }
        let index_type = IndexType::of_name(&type_name).ok_or_else(|| {
            let name = lossy(&type_name);
            wrong_value(format!("Argument value '{name}' for index type is invalid"))
        })?;
        match index_type {
            IndexType::Spatial if is_unique => return Err(wrong_value("Unique spatial index is not supported")),
            IndexType::Fulltext if is_unique => return Err(wrong_value("Unique fulltext index is not supported")),
            IndexType::Fulltext => {}
            _ if parser.is_empty() => {}
            _ => {
                let text = "'with_parser' argument is supported for fulltext index only";
                return Err(wrong_value(text));
            }
        }
        let is_virtual_allowed = self.supports_virtual_columns(&schema, &collection)?;
        let fields = constraints
            .iter_mut()
            .map(|constraint| create_field(is_virtual_allowed, index_type, constraint))
            .collect::<Result<Vec<_>>>()?;
        args.end()?;
        let mut qb = self.sql.query_string_builder();
        qb.put("ALTER TABLE ")
            .quote_identifier(&schema)
            .put(".")
            .quote_identifier(&collection);
        for field in &fields {
            if let Field::Column { name, .. } = field
                && !self.has_column(&schema, &collection, name)?
            {
                field.add_column(&mut qb);
            }
        }
        qb.put(" ADD ").put(if is_unique { "UNIQUE " } else { "" });
        qb.put(match index_type {
            IndexType::Index => "",
            IndexType::Spatial => "SPATIAL ",
            IndexType::Fulltext => "FULLTEXT ",
        });
        qb.put("INDEX ").quote_identifier(&index_name).put(" (");
        for (i, field) in fields.iter().enumerate() {
            qb.put(if i > 0 { "," } else { "" });
            field.add_field(&mut qb);
        }
        qb.put(")");
        if !parser.is_empty() {
            qb.put(" WITH PARSER ").put(&parser);
        }
        let done = self.sql.execute(qb.get(), Box::<CollectDelegate>::default()).0;
        let missing = |text: &str| ErrorCode::new(ER_X_DOC_REQUIRED_FIELD_MISSING, text);
        const MISSING_FIELD: &str = "Collection contains document missing required field";
        done.map_err(|error| match error.error {
            ER_BAD_NULL_ERROR if fields.iter().any(Field::is_required) => missing(MISSING_FIELD),
            ER_INVALID_USE_OF_NULL => missing(MISSING_FIELD),
            ER_SPATIAL_CANT_HAVE_NULL => missing("GEOJSON index requires 'constraint.required: TRUE"),
            _ => error,
        })?;
        client.proto().send_exec_ok();
        Ok(())
    }

    /// `get_index_generated_column_names`: those of the index that no other index has
    fn generated_columns_of_index(&mut self, schema: &[u8], collection: &[u8], index: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut qb = self.sql.query_string_builder();
        let regex = match qb.no_backslash_escapes {
            true => r"^\$ix_[[:alnum:]_]+[[:xdigit:]]+$",
            false => r"^\\$ix_[[:alnum:]_]+[[:xdigit:]]+$",
        };
        qb.put("SELECT column_name, COUNT(index_name) AS count FROM information_schema.statistics WHERE table_name=")
            .quote_string(collection)
            .put(" AND table_schema=")
            .quote_string(schema)
            .put(" AND column_name IN (SELECT BINARY column_name FROM information_schema.statistics WHERE table_name=")
            .quote_string(collection)
            .put(" AND table_schema=")
            .quote_string(schema)
            .put(" AND index_name=")
            .quote_string(index)
            .put(" AND column_name RLIKE '")
            .put(regex)
            .put("') GROUP BY column_name HAVING count = 1");
        let result = self.sql.query(qb.get())?;
        let name = |i| Ok(result.row(i)?.string()?.unwrap_or_default().to_vec());
        (0..result.rows.len()).map(name).collect()
    }

    /// `Admin_command_index::drop`
    pub fn drop_collection_index(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_drop_collection_index, 1);
        let (schema, collection) = (args.string("schema")?, args.string("collection")?);
        let name = args.string("name")?;
        args.end()?;
        if schema.is_empty() {
            return Err(invalid_schema());
        }
        if collection.is_empty() {
            return Err(invalid_collection());
        }
        if name.is_empty() {
            return Err(ErrorCode::new(ER_X_MISSING_ARGUMENT, "Invalid index name"));
        }
        let columns = self.generated_columns_of_index(&schema, &collection, &name)?;
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("ALTER TABLE ")
            .quote_identifier(&schema)
            .put(".")
            .quote_identifier(&collection)
            .put(" DROP INDEX ")
            .quote_identifier(&name);
        for column in &columns {
            qb.put(", DROP COLUMN ").quote_identifier(column);
        }
        let done = self.sql.execute(qb.get(), Box::<CollectDelegate>::default()).0;
        done.map_err(|error| match error.error {
            ER_BAD_DB_ERROR | ER_NO_SUCH_TABLE => table_is_missing(&schema, &collection),
            _ => error,
        })?;
        client.proto().send_exec_ok();
        Ok(())
    }
}

#[test]
fn columns_of_an_index() {
    let sql = |field_type: &str, is_required, srid| {
        let info = FieldInfo {
            path: b"$.a".to_vec(),
            field_type: field_type.into(),
            is_required,
            options: None,
            srid,
        };
        let field = Field::of_member(true, info).map_err(|error| error.text())?;
        let qb = &mut QueryStringBuilder::new(false);
        field.add_column(qb);
        qb.put("|");
        field.add_field(qb);
        // SHA1(SHA1('a'))
        Ok(lossy(qb.get()).replace("667F407DE7C6AD07358FA38DAED7828A72014B4E", "HASH"))
    };
    let ok = |text: &str| Ok::<_, String>(text.to_string());
    assert_eq!(
        sql("TEXT(64)", false, None),
        ok(
            " ADD COLUMN `$ix_t64_HASH` TEXT GENERATED ALWAYS AS (JSON_UNQUOTE(JSON_EXTRACT(doc, '$.a'))) VIRTUAL,|\
             `$ix_t64_HASH`(64)"
        )
    );
    assert_eq!(
        sql("decimal(10, 2) unsigned", true, None),
        ok(
            " ADD COLUMN `$ix_xd10_2_ur_HASH` decimal(10, 2) unsigned GENERATED ALWAYS AS (JSON_EXTRACT(doc, '$.a')) VIRTUAL \
             NOT NULL,|`$ix_xd10_2_ur_HASH`"
        )
    );
    assert_eq!(
        sql("GEOJSON", true, Some(0)),
        ok(
            " ADD COLUMN `$ix_gj_r_HASH` GEOMETRY GENERATED ALWAYS AS (ST_GEOMFROMGEOJSON(JSON_EXTRACT(doc, '$.a'),1,0)) \
             STORED NOT NULL SRID 0,|`$ix_gj_r_HASH`"
        )
    );
    assert_eq!(
        sql("INT", false, Some(0)),
        Err("Unsupported argument specification for '$.a'".into())
    );
    assert_eq!(
        sql("INT(", false, None),
        Err("Invalid or unsupported type specification 'INT('".into())
    );
}
