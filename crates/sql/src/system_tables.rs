// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/bootstrap/bootstrapper.cc (create_tables, create_system_views), sql/sql_show.cc (schema_tables).

//! The tables that the server computes when somebody reads them: those of the dictionary, as long as it lies in files, and those of
//! `information_schema` and `performance_schema` that show the state of the server. Their definitions are statements.

mod engine;
mod functions;
pub mod state;

pub use functions::TableStatistics;

use crate::sql_table::definition_of;
use crate::sql_view::create_system_view;
use dd::bootstrapper::{MYSQL_SCHEMA_NAME, new_bootstrap_session};
use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err};
use errors::ER_LOG_PRINTF_MSG;
use handler::Handlerton;
use session::{GLOBAL, Thd};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// The database and the name of a table, as statements have it: in `information_schema` names are in upper case.
type Tables = HashMap<(String, String), Definition>;

/// A table's statement, read when somebody asks for the table first: most servers never need most of them.
struct Definition {
    statement: String,
    table: OnceLock<Option<Arc<dd::Table>>>,
}

static TABLES: OnceLock<Tables> = OnceLock::new();

/// The definition of a table that is computed.
pub fn find(db: &str, table_name: &str) -> Option<Arc<dd::Table>> {
    let definition = TABLES.get()?.get(&(db.into(), table_name.into()))?;
    definition.table.get_or_init(|| define(&definition.statement)).clone()
}

fn define(statement: &str) -> Option<Arc<dd::Table>> {
    let caller = error_log::set_thread_id(0);
    let mut thd = new_bootstrap_session(false);
    let hton: Arc<dyn Handlerton> = Arc::new(engine::ComputedHton);
    let table = definition_of(&mut thd, statement, &hton);
    if table.is_err() {
        let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
        log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &String::from_utf8_lossy(&text)[..]);
    }
    error_log::set_thread_id(caller);
    Some(Arc::new(table.ok()?.1))
}

/// `Dictionary::is_dd_table_name`
pub fn is_dd_table(db: &str, table_name: &str) -> bool {
    db == MYSQL_SCHEMA_NAME
        && TABLES
            .get()
            .is_some_and(|t| t.contains_key(&(db.into(), table_name.into())))
}

/// The statements of a file of definitions, with the names' collation for `lower_case_table_names`.
fn statements(text: &str) -> impl Iterator<Item = String> {
    let is_exact = GLOBAL.lower_case_table_names.get() == 0;
    let of_names = if is_exact { "utf8mb3_bin" } else { "utf8mb3_tolower_ci" };
    let (fs, fs_utf8mb4) = match is_exact {
        true => ("", " COLLATE utf8mb4_bin"),
        false => (" COLLATE utf8mb3_tolower_ci", " COLLATE utf8mb4_0900_as_ci"),
    };
    let modes: Vec<String> = session::sys_var_names::SQL_MODE_NAMES
        .iter()
        .map(|name| format!("'{name}'"))
        .collect();
    let sql_mode = format!("sql_mode SET({}) NOT NULL", modes.join(","));
    text.split("\n\n").map(move |statement| {
        statement
            .replace("{fs_collation}", of_names)
            .replace("{fs_utf8mb4}", fs_utf8mb4)
            .replace("{fs}", fs)
            .replace("{sql_mode}", &sql_mode)
    })
}

/// Finds the definitions; with `initialize` the views of `information_schema` are made, too, which stay in the dictionary.
pub fn init(initialize: bool) {
    let _ = item::item_create::INTERNAL_FUNCTIONS.set(functions::make);
    handler::ha_install_engine(Arc::new(engine::ComputedHton));
    let _ = TABLES.set(tables());
    if initialize {
        create_system_views(&mut new_bootstrap_session(true));
        error_log::set_thread_id(0);
    }
}

fn tables() -> Tables {
    let of_dictionary = statements(dd::raw::TABLES)
        .filter(|s| s.starts_with("CREATE"))
        .map(|s| {
            // Foreign keys between them need no check: nobody writes them.
            let kept: Vec<&str> = s
                .lines()
                .filter(|l| !l.trim_start().starts_with("FOREIGN KEY"))
                .collect();
            kept.join("\n").replace(",\n) ", "\n) ") + "DEFAULT CHARSET=utf8mb3 COLLATE=utf8mb3_bin"
        });
    let all = of_dictionary.chain(state::DEFINITIONS.iter().map(|s| s.to_string()));
    let named = all.map(|statement| {
        let name = statement.split(' ').nth(2).and_then(|name| name.split_once('.'));
        let (db, name) = name.expect("CREATE TABLE db.name");
        let key = (db.to_owned(), name.to_owned());
        let table = OnceLock::new();
        (key, Definition { statement, table })
    });
    named.collect()
}

/// `create_system_views`. A view that asks for something that is not ported is told of in the log.
fn create_system_views(thd: &mut Thd) {
    for statement in statements(dd::raw::SYSTEM_VIEWS) {
        if create_system_view(thd, &statement).is_err() {
            let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
            let name = statement
                .split("VIEW ")
                .nth(1)
                .and_then(|s| s.split(' ').next())
                .unwrap_or_default();
            let text = format!("{name}: {}", String::from_utf8_lossy(&text));
            log_err!(WARNING_LEVEL, ER_LOG_PRINTF_MSG, &text[..]);
        }
        thd.da().reset_status();
        thd.da().reset_conditions();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_definition_can_be_read() {
        for ((db, name), definition) in tables() {
            let table = define(&definition.statement).unwrap_or_else(|| panic!("{db}.{name}"));
            assert_eq!(table.name, name);
        }
    }
}
