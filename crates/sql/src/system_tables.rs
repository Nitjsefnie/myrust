// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/bootstrap/bootstrapper.cc (create_system_views), sql/dd/info_schema/metadata.cc (store_in_dd),
// sql/dd/performance_schema/init.cc.

//! What the server itself puts into the dictionary when it initializes: the views of `information_schema`, and the tables of it and of
//! `performance_schema` that are computed when somebody reads them (crate `perfschema`).

mod functions;
pub mod state;

pub use functions::TableStatistics;

use crate::sql_table::definition_of;
use crate::sql_view::create_system_view;
use dd::bootstrapper::{INFORMATION_SCHEMA_NAME, MYSQL_SCHEMA_NAME, new_bootstrap_session};
use dd::properties::Properties;
use dd::utils::my_time_t_to_ull_datetime;
use dd::{DictionaryClient, dd_table};
use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err};
use errors::ER_LOG_PRINTF_MSG;
use handler::{FieldType, Handlerton};
use parking_lot::Mutex;
use perfschema::{ComputedHton, StFieldInfo, StSchemaTable, schema_tables};
use session::charset::UTF8MB3_GENERAL_CI;
use session::{GLOBAL, Reported, Thd};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// A table of `information_schema` that is no view, with its description, made when somebody asks for the table first: most servers
/// never need most of them.
struct Definition {
    schema_table: StSchemaTable,
    table: OnceLock<Option<Arc<dd::Table>>>,
}

static TABLES: LazyLock<HashMap<&'static str, Definition>> = LazyLock::new(|| {
    let definition = |schema_table: StSchemaTable| {
        let table = OnceLock::new();
        (schema_table.table_name, Definition { schema_table, table })
    };
    schema_tables().into_iter().map(definition).collect()
});

/// The description of a table of `information_schema` that is computed. Its name is in upper case.
pub fn find(db: &str, table_name: &str) -> Option<Arc<dd::Table>> {
    if let Some(table) = perfschema::loaded_table(db, table_name) {
        return loaded_table(table);
    }
    if db != INFORMATION_SCHEMA_NAME {
        return None;
    }
    let definition = TABLES.get(table_name)?;
    let define = || define(&definition.schema_table.get_ddl(), perfschema::INFORMATION_SCHEMA);
    definition.table.get_or_init(define).clone()
}

/// A table of a component or plugin, whose description is made when somebody asks for it first
fn loaded_table(table: &'static perfschema::LoadableTable) -> Option<Arc<dd::Table>> {
    static DEFINED: Mutex<Vec<(&str, Arc<dd::Table>)>> = Mutex::new(Vec::new());
    let mut defined = DEFINED.lock();
    if let Some((_, known)) = defined.iter().find(|(name, _)| *name == table.name) {
        return Some(known.clone());
    }
    let statement = format!("CREATE TABLE {}.{} {}", table.schema, table.name, table.definition);
    let hton = match table.schema {
        INFORMATION_SCHEMA_NAME => perfschema::INFORMATION_SCHEMA,
        _ => perfschema::PERFORMANCE_SCHEMA,
    };
    let new = define(&statement, hton)?;
    defined.push((table.name, new.clone()));
    Some(new)
}

fn define(statement: &str, hton: ComputedHton) -> Option<Arc<dd::Table>> {
    let caller = error_log::set_thread_id(0);
    let mut thd = new_bootstrap_session(false);
    let hton: Arc<dyn Handlerton> = Arc::new(hton);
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
    // `DDSE_PROTECTED`: everybody may read and change InnoDB's statistics.
    let is_open = matches!(table_name, "innodb_table_stats" | "innodb_index_stats");
    db == MYSQL_SCHEMA_NAME && !is_open && dd::tables::find_table(table_name).is_some()
}

/// The statements of a file of definitions, with the names' collation for `lower_case_table_names`.
fn statements(text: &str) -> impl Iterator<Item = String> {
    let is_exact = GLOBAL.lower_case_table_names.get() == 0;
    let of_names = if is_exact { "utf8mb3_bin" } else { "utf8mb3_tolower_ci" };
    let (fs, fs_utf8mb4) = match is_exact {
        true => ("", " COLLATE utf8mb4_bin"),
        false => (" COLLATE utf8mb3_tolower_ci", " COLLATE utf8mb4_0900_as_ci"),
    };
    text.split("\n\n").map(move |statement| {
        statement
            .replace("{fs_collation}", of_names)
            .replace("{fs_utf8mb4}", fs_utf8mb4)
            .replace("{fs}", fs)
    })
}

/// `create_native` asks here for a function that `item` does not have.
pub(crate) fn make_function(name: &str) -> Option<Box<dyn item::FuncImpl>> {
    crate::statement_digest::make(name).or_else(|| functions::make(name))
}

/// With `initialize` the tables and views are made, which stay in the dictionary.
pub fn init(initialize: bool) {
    handler::ha_install_engine(Arc::new(perfschema::INFORMATION_SCHEMA));
    perfschema::init();
    state::init();
    if initialize {
        create_pfs_tables();
        store_schema_tables();
        create_system_views(false);
    }
}

fn log_error(thd: &mut Thd, name: &str) {
    let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
    let text = format!("{name}: {}", String::from_utf8_lossy(&text));
    log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &text[..]);
}

/// `create_pfs_schema`, `initialize_pfs`
fn create_pfs_tables() {
    let mut thd = new_bootstrap_session(true);
    for table in perfschema::pfs_tables() {
        if crate::execute_query(&mut thd, &table.get_ddl()).is_err() {
            log_error(&mut thd, table.name);
        }
    }
    error_log::set_thread_id(0);
}

/// `store_in_dd`: the tables of `information_schema` that are no views are kept as views without a text.
fn store_schema_tables() {
    let mut thd = new_bootstrap_session(true);
    let stored = store_in_dd(&mut thd);
    let stored = stored.and_then(|()| DictionaryClient::commit_modified_objects(&mut thd));
    if stored.is_err() {
        log_error(&mut thd, INFORMATION_SCHEMA_NAME);
    }
    error_log::set_thread_id(0);
}

fn store_in_dd(thd: &mut Thd) -> Result<(), Reported> {
    let schema = DictionaryClient::acquire_schema(thd, INFORMATION_SCHEMA_NAME)?.expect("every server has it");
    let collation_id = system_charset_info.number.into();
    let now = my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    for table in TABLES.values().map(|d| &d.schema_table).filter(|t| !t.hidden) {
        let mut options = Properties::default();
        match table.table_name.starts_with("INNODB_") {
            // PLUGIN_VERSION_STRING: that of InnoDB is the server's.
            true => options.set("plugin_version", 9 << 8 | 7),
            false => options.set_bool("server_i_s_table", true),
        }
        let columns = table.fields_info.iter().zip(1..);
        let view = dd::View {
            name: table.table_name.into(),
            type_: dd::EnumTableType::SystemView,
            schema_id: schema.id,
            schema_ref: schema.name.clone(),
            created: now,
            last_altered: now,
            options,
            client_collation_id: schema.default_collation_id,
            connection_collation_id: schema.default_collation_id,
            columns: columns
                .map(|(field, ordinal_position)| dd::Column {
                    name: field.field_name.into(),
                    type_: dd_table::get_new_field_type(field.field_type),
                    ordinal_position,
                    char_length: field.field_length.into(),
                    is_nullable: field.maybe_null,
                    is_unsigned: field.is_unsigned,
                    collation_id,
                    column_type_utf8: sql_type_of(field),
                    default_value_utf8_null: false,
                    ..dd::Column::default()
                })
                .collect(),
            ..dd::View::default()
        };
        DictionaryClient::store(thd, Arc::new(view))?;
    }
    Ok(())
}

/// `get_sql_type_by_field_info`
fn sql_type_of(field: &StFieldInfo) -> String {
    let length = field.field_length;
    let kind = match field.field_type {
        FieldType::Tiny => "tinyint(1)".into(),
        FieldType::Long => "int".into(),
        FieldType::Longlong => "bigint".into(),
        FieldType::Float => format!("float({length},0)"),
        FieldType::Decimal => format!("decimal({length},0)"),
        FieldType::Datetime => "datetime".into(),
        FieldType::Blob => "text".into(),
        _ => format!("varchar({length})"),
    };
    kind + if field.is_unsigned { " unsigned" } else { "" }
}

/// `DD_INITIALIZE_NON_DD_BASED_SYSTEM_VIEWS`: the views that read the tables of accounts, when these are there
pub fn init_non_dd_based_views() {
    create_system_views(true);
}

const NON_DD_BASED: [&str; 7] = [
    "ENABLED_ROLES",
    "APPLICABLE_ROLES",
    "ADMINISTRABLE_ROLE_AUTHORIZATIONS",
    "ROLE_COLUMN_GRANTS",
    "ROLE_ROUTINE_GRANTS",
    "ROLE_TABLE_GRANTS",
    "USER_ATTRIBUTES",
];

/// `create_system_views`. A view that asks for something that is not ported is told of in the log.
fn create_system_views(non_dd_based: bool) {
    let mut thd = new_bootstrap_session(true);
    thd.variables.character_set_client = UTF8MB3_GENERAL_CI;
    thd.variables.collation_connection = UTF8MB3_GENERAL_CI;
    let name_of = |statement: &str| {
        let name = statement.split("VIEW information_schema.").nth(1);
        let name = name.and_then(|s| s.split(' ').next());
        name.unwrap_or_default().to_owned()
    };
    let mut all: Vec<(String, String)> = statements(dd::tables::SYSTEM_VIEWS).map(|s| (name_of(&s), s)).collect();
    // Others read these.
    all.sort_by_key(|(name, _)| !matches!(&name[..], "APPLICABLE_ROLES" | "ST_SPATIAL_REFERENCE_SYSTEMS"));
    for (name, statement) in all {
        if NON_DD_BASED.contains(&&name[..]) != non_dd_based {
            continue;
        }
        if create_system_view(&mut thd, &statement).is_err() {
            let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
            let text = format!("{name}: {}", String::from_utf8_lossy(&text));
            log_err!(WARNING_LEVEL, ER_LOG_PRINTF_MSG, &text[..]);
        }
        thd.da().reset_status();
        thd.da().reset_conditions();
    }
    error_log::set_thread_id(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_definition_can_be_read() {
        for (name, definition) in TABLES.iter() {
            let table = define(&definition.schema_table.get_ddl(), perfschema::INFORMATION_SCHEMA)
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!(table.name, *name);
        }
    }
}
