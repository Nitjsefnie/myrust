// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_engine_table.cc, storage/perfschema/ha_perfschema.cc.

//! The tables that show the state of the server: those of `performance_schema`, and those of `information_schema` that are no views on the
//! dictionary. The crates that have the state register how each table is filled.

mod computed;
mod events;
mod instances;
mod setup;
mod summaries;
mod tables;
mod variables;

pub use computed::*;
pub use instances::show_status;

use auth::{PfsAcl, register_pfs_table};
use handler::FieldType;

/// A table of `performance_schema`, as MySQL defines it
pub struct PfsTable {
    pub name: &'static str,
    pub acl: PfsAcl,
    /// The columns and keys of CREATE TABLE
    definition: &'static str,
}

impl PfsTable {
    /// `Plugin_table::get_ddl`
    pub fn get_ddl(&self) -> String {
        let PfsTable { name, definition, .. } = self;
        format!("CREATE TABLE IF NOT EXISTS performance_schema.{name}(\n{definition}) ENGINE=PERFORMANCE_SCHEMA")
    }
}

/// `m_get_row_count` of a table with the options that a server has by default
fn row_count(table: &str) -> Option<u64> {
    let mut all = include_str!("row_counts.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'));
    all.find(|(name, _)| name.eq_ignore_ascii_case(table))?.1.parse().ok()
}

pub fn pfs_tables() -> impl Iterator<Item = PfsTable> {
    include_str!("pfs_tables.tsv").lines().map(|line| {
        let mut parts = line.split('\t');
        let mut part = || parts.next().expect("name, privileges, definition");
        let name = part();
        let acl = match part() {
            "readonly" => PfsAcl::Readonly,
            "readonly_world" => PfsAcl::ReadonlyWorld,
            "readonly_processlist" => PfsAcl::ReadonlyProcesslist,
            "truncatable" => PfsAcl::Truncatable,
            "truncatable_world" => PfsAcl::TruncatableWorld,
            "updatable" => PfsAcl::Updatable,
            "editable" => PfsAcl::Editable,
            other => unreachable!("{other} guards no table"),
        };
        PfsTable {
            name,
            acl,
            definition: part(),
        }
    })
}

/// `ST_FIELD_INFO`
#[derive(Clone, Copy, Debug)]
pub struct StFieldInfo {
    pub field_name: &'static str,
    pub field_length: u32,
    pub field_type: FieldType,
    pub maybe_null: bool,
    pub is_unsigned: bool,
}

/// `ST_SCHEMA_TABLE`: a table of `information_schema` that is no view
#[derive(Clone, Debug)]
pub struct StSchemaTable {
    pub table_name: &'static str,
    /// Only SHOW reads it.
    pub hidden: bool,
    pub fields_info: Vec<StFieldInfo>,
}

pub fn schema_tables() -> Vec<StSchemaTable> {
    let mut tables: Vec<StSchemaTable> = Vec::new();
    for line in include_str!("schema_tables.tsv").lines() {
        let parts: Vec<&'static str> = line.split('\t').collect();
        let &[table_name, hidden, field_name, length, field_type, flags, _] = &parts[..] else {
            unreachable!("seven values: {line}")
        };
        let field = StFieldInfo {
            field_name,
            // The largest stands for a text without a limit.
            field_length: length.parse().unwrap_or(u32::MAX),
            field_type: match field_type {
                "TINY" => FieldType::Tiny,
                "LONG" => FieldType::Long,
                "LONGLONG" => FieldType::Longlong,
                "FLOAT" => FieldType::Float,
                "DECIMAL" => FieldType::Decimal,
                "DATETIME" => FieldType::Datetime,
                "BLOB" => FieldType::Blob,
                _ => FieldType::Varchar,
            },
            maybe_null: matches!(flags, "1" | "3"),
            is_unsigned: matches!(flags, "2" | "3"),
        };
        match tables.last_mut().filter(|t| t.table_name == table_name) {
            Some(table) => table.fields_info.push(field),
            None => tables.push(StSchemaTable {
                table_name,
                hidden: hidden == "true",
                fields_info: vec![field],
            }),
        }
    }
    tables
}

impl StSchemaTable {
    /// `create_schema_table`: the table that a statement reads.
    pub fn get_ddl(&self) -> String {
        let columns: Vec<String> = self.fields_info.iter().map(StFieldInfo::column).collect();
        format!(
            "CREATE TABLE information_schema.{} ({}) CHARSET=utf8mb3",
            self.table_name,
            columns.join(", ")
        )
    }
}

impl StFieldInfo {
    fn column(&self) -> String {
        let length = self.field_length;
        let kind = match self.field_type {
            FieldType::Tiny => "TINYINT".into(),
            FieldType::Long => "INT".into(),
            FieldType::Longlong => "BIGINT".into(),
            FieldType::Float => "DOUBLE".into(),
            FieldType::Decimal => format!("DECIMAL({},{})", length / 100 % 100, length % 10),
            FieldType::Datetime => "DATETIME".into(),
            FieldType::Blob => "LONGTEXT".into(),
            _ if length > 21_844 => "LONGTEXT".into(),
            _ => format!("VARCHAR({length})"),
        };
        let unsigned = if self.is_unsigned { " UNSIGNED" } else { "" };
        let null = if self.maybe_null { "" } else { " NOT NULL" };
        format!("`{}` {kind}{unsigned}{null}", self.field_name)
    }
}

/// The privileges on the tables of `performance_schema`, and the tables whose rows are in the sessions.
pub fn init() {
    pfs_tables().for_each(|t| register_pfs_table(t.name, t.acl));
    setup::init();
    events::init();
    summaries::init();
    instances::init();
    variables::init();
    tables::init();
}
