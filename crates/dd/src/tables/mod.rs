// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/types/object_table_impl.cc, sql/dd/impl/types/object_table_definition_impl.cc,
// sql/dd/impl/system_registry.cc.

//! The tables in which MySQL keeps the dictionary: what they are called, and the statements that make them.

mod definitions;
pub mod rows;

use crate::properties::Properties;
pub use definitions::TABLES;
use session::GLOBAL;

/// The statements that make the views of `information_schema` on these tables
pub const SYSTEM_VIEWS: &str = include_str!("../definitions/system_views.sql");

/// `System_tables::Types`, of the tables made here
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableType {
    /// Never changes, so that every version can read it
    Inert,
    /// Of InnoDB; a private one is hidden.
    DdsePrivate,
    DdseProtected,
    Core,
    Second,
}

/// `Object_table_definition_impl`: the elements are in the order of their numbers, each with its label.
#[derive(Debug)]
pub struct TableDef {
    pub name: &'static str,
    pub table_type: TableType,
    pub fields: &'static [(&'static str, &'static str)],
    pub indexes: &'static [(&'static str, &'static str)],
    pub foreign_keys: &'static [(&'static str, &'static str)],
    /// The rows that it begins with
    pub populate: &'static [&'static str],
}

/// `Object_table_impl::Common_option`
const OPTIONS: [(&str, &str); 6] = [
    ("ENGINE", "ENGINE=INNODB"),
    ("CHARSET", "DEFAULT CHARSET=utf8mb3"),
    ("COLLATION", "COLLATE=utf8mb3_bin"),
    ("ROW_FORMAT", "ROW_FORMAT=DYNAMIC"),
    ("STATS_PERSISTENT", "STATS_PERSISTENT=0"),
    ("TABLESPACE", "TABLESPACE=mysql"),
];

/// Names of schemas and tables are compared as `lower_case_table_names` says (`fs_name_collation`).
fn definition(text: &str) -> String {
    let collation = match GLOBAL.lower_case_table_names.get() {
        0 => "utf8mb3_bin",
        _ => "utf8mb3_tolower_ci",
    };
    text.replace("{fs_name_collation}", collation)
}

/// `System_tables::find_table`
pub fn find_table(name: &str) -> Option<&'static TableDef> {
    TABLES.iter().find(|t| t.name == name)
}

/// `get_element_properties`: sorted by label
fn element_properties(elements: &[(&str, &str)]) -> Properties {
    let mut order: Vec<_> = elements.iter().enumerate().collect();
    order.sort_by_key(|(_, (label, _))| *label);
    let mut all = Properties::default();
    for (count, (position, (label, text))) in order.into_iter().enumerate() {
        let mut element = Properties::default();
        element.set("lbl", label);
        element.set("pos", position);
        element.set("def", definition(text));
        all.set(&format!("elem{count}"), element.raw_string());
    }
    all
}

impl TableDef {
    /// `get_ddl`
    pub fn get_ddl(&self) -> String {
        let elements = [self.fields, self.indexes, self.foreign_keys].concat();
        let elements: Vec<String> = elements
            .iter()
            .map(|(_, text)| format!("  {}", definition(text)))
            .collect();
        let options: Vec<&str> = OPTIONS.iter().map(|o| o.1).collect();
        format!(
            "CREATE TABLE {}(\n{}\n) {}",
            self.name,
            elements.join(",\n"),
            options.join(" ")
        )
    }

    /// `store_into_properties`
    pub fn properties(&self) -> Properties {
        let mut all = Properties::default();
        all.set("name", self.name);
        for (key, elements) in [
            ("fields", self.fields),
            ("indexes", self.indexes),
            ("foreign_keys", self.foreign_keys),
            ("options", &OPTIONS),
        ] {
            all.set(key, element_properties(elements).raw_string());
        }
        all
    }
}
