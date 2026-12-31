// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/bootstrap/bootstrapper.cc (create_tables, create_system_views), sql/sql_show.cc (schema_tables).

//! The tables that the server computes when somebody reads them: those of the dictionary, as long as it lies in files, and those of
//! `information_schema` and `performance_schema` that show the state of the server. Their definitions are statements, read at the start.

mod engine;
mod functions;
pub mod state;

pub use functions::TableStatistics;

use crate::sql_table::definition_of;
use crate::sql_view::create_system_view;
use dd::bootstrapper::{MYSQL_SCHEMA_NAME, new_bootstrap_session};
use error_log::{ERROR_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::ER_LOG_PRINTF_MSG;
use handler::Handlerton;
use session::{GLOBAL, Reported, Thd};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// The database and the name of a table, as statements have it: in `information_schema` names are in upper case.
type Tables = HashMap<(String, String), Arc<dd::Table>>;

static TABLES: OnceLock<Tables> = OnceLock::new();

/// The definition of a table that is computed.
pub fn find(db: &str, table_name: &str) -> Option<Arc<dd::Table>> {
    TABLES.get()?.get(&(db.into(), table_name.into())).cloned()
}

/// `Dictionary::is_dd_table_name`
pub fn is_dd_table(db: &str, table_name: &str) -> bool {
    db == MYSQL_SCHEMA_NAME && find(db, table_name).is_some()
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

/// Reads the definitions; with `initialize` the views of `information_schema` are made, too, which stay in the dictionary.
pub fn init(initialize: bool) -> Result<(), Logged> {
    let _ = item::item_create::INTERNAL_FUNCTIONS.set(functions::make);
    let mut thd = new_bootstrap_session(initialize);
    let made = make_tables(&mut thd);
    let made = made.map_err(|Reported { .. }| {
        let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
        log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &String::from_utf8_lossy(&text)[..]);
        Logged
    });
    if made.is_ok() && initialize {
        create_system_views(&mut thd);
    }
    error_log::set_thread_id(0);
    made
}

fn make_tables(thd: &mut Thd) -> Result<(), Reported> {
    let hton: Arc<dyn Handlerton> = Arc::new(engine::ComputedHton);
    handler::ha_install_engine(hton.clone());
    let mut tables = Tables::new();
    for statement in statements(dd::raw::TABLES).filter(|s| s.starts_with("CREATE")) {
        // Foreign keys between them need no check: nobody writes them.
        let kept: Vec<&str> = statement
            .lines()
            .filter(|l| !l.trim_start().starts_with("FOREIGN KEY"))
            .collect();
        let text = kept.join("\n").replace(",\n) ", "\n) ") + "DEFAULT CHARSET=utf8mb3 COLLATE=utf8mb3_bin";
        let (db, def) = definition_of(thd, &text, &hton)?;
        tables.insert((db, def.name.clone()), Arc::new(def));
    }
    for text in state::DEFINITIONS {
        let (db, def) = definition_of(thd, text, &hton)?;
        tables.insert((db, def.name.clone()), Arc::new(def));
    }
    let _ = TABLES.set(tables);
    Ok(())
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
