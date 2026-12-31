// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_show.cc (schema_tables and what fills them), storage/perfschema/table_{global,session}_{status,variables}.cc.

//! The tables of `information_schema` and `performance_schema` whose rows are the state of the server.

use dd::raw::{Row, Value};
use handler::{HTON_HIDDEN, HTON_TEMPORARY_NOT_SUPPORTED, installed_engines};
use session::sql_plugin::LoadOption;
use session::system_variables::enumerate_sys_vars;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, Thd, status_vars};

/// The definitions, as `Plugin_table` and `ST_FIELD_INFO` have them.
pub const DEFINITIONS: [&str; 8] = [
    "CREATE TABLE performance_schema.global_status (VARIABLE_NAME VARCHAR(64) NOT NULL, VARIABLE_VALUE VARCHAR(1024), \
     PRIMARY KEY (VARIABLE_NAME)) CHARSET=utf8mb4",
    "CREATE TABLE performance_schema.session_status (VARIABLE_NAME VARCHAR(64) NOT NULL, VARIABLE_VALUE VARCHAR(1024), \
     PRIMARY KEY (VARIABLE_NAME)) CHARSET=utf8mb4",
    "CREATE TABLE performance_schema.global_variables (VARIABLE_NAME VARCHAR(64) NOT NULL, VARIABLE_VALUE VARCHAR(1024), \
     PRIMARY KEY (VARIABLE_NAME)) CHARSET=utf8mb4",
    "CREATE TABLE performance_schema.session_variables (VARIABLE_NAME VARCHAR(64) NOT NULL, VARIABLE_VALUE VARCHAR(1024), \
     PRIMARY KEY (VARIABLE_NAME)) CHARSET=utf8mb4",
    "CREATE TABLE information_schema.ENGINES (ENGINE VARCHAR(64) NOT NULL, SUPPORT VARCHAR(8) NOT NULL, \
     COMMENT VARCHAR(80) NOT NULL, TRANSACTIONS VARCHAR(3), XA VARCHAR(3), SAVEPOINTS VARCHAR(3)) CHARSET=utf8mb3",
    "CREATE TABLE information_schema.PROCESSLIST (ID BIGINT UNSIGNED NOT NULL, USER VARCHAR(32) NOT NULL, \
     HOST VARCHAR(261) NOT NULL, DB VARCHAR(64), COMMAND VARCHAR(16) NOT NULL, TIME INT NOT NULL, STATE VARCHAR(64), \
     INFO LONGTEXT) CHARSET=utf8mb3",
    "CREATE TABLE information_schema.PLUGINS (PLUGIN_NAME VARCHAR(64) NOT NULL, PLUGIN_VERSION VARCHAR(20) NOT NULL, \
     PLUGIN_STATUS VARCHAR(10) NOT NULL, PLUGIN_TYPE VARCHAR(80) NOT NULL, PLUGIN_TYPE_VERSION VARCHAR(20) NOT NULL, \
     PLUGIN_LIBRARY VARCHAR(64), PLUGIN_LIBRARY_VERSION VARCHAR(20), PLUGIN_AUTHOR VARCHAR(64), \
     PLUGIN_DESCRIPTION LONGTEXT, PLUGIN_LICENSE VARCHAR(80), LOAD_OPTION VARCHAR(64) NOT NULL) CHARSET=utf8mb3",
    "CREATE TABLE information_schema.OPEN_TABLES (`Database` VARCHAR(64) NOT NULL, `Table` VARCHAR(64) NOT NULL, \
     In_use INT NOT NULL, Name_locked INT NOT NULL) CHARSET=utf8mb3",
];

fn text(s: impl AsRef<[u8]>) -> Value {
    Value::Text(s.as_ref().to_vec())
}

/// The rows of a table, for the session that reads it.
pub fn rows(thd: &mut Thd, table: &str) -> Option<Vec<Row>> {
    Some(match table {
        "global_status" | "session_status" => {
            let sum = (table == "global_status").then(|| THD_MANAGER.sum_of_all_status());
            let rows = status_vars::show_status(thd, sum.as_ref()).into_iter();
            rows.map(|(name, value)| vec![text(name), text(status_text(value))])
                .collect()
        }
        "global_variables" | "session_variables" => {
            let is_global = table == "global_variables";
            let row = |var: &'static session::sys_vars::SysVar| {
                let raw = if is_global {
                    var.global_value(thd)
                } else {
                    var.session_value(thd)
                };
                vec![text(var.name), text(var.to_text(raw))]
            };
            enumerate_sys_vars(is_global).map(row).collect()
        }
        "ENGINES" => engines(thd),
        "PROCESSLIST" => processlist(thd, false),
        "PLUGINS" => plugins(),
        "OPEN_TABLES" => crate::sql_base::list_open_tables()
            .into_iter()
            .map(|(db, table, used)| vec![text(db), text(table), Value::Uint(used), Value::Uint(0)])
            .collect(),
        _ => return None,
    })
}

fn status_text(value: session::Value) -> Vec<u8> {
    match value {
        session::Value::Double(v) => format!("{v:.6}").into_bytes(),
        session::Value::Uint(v) => v.to_string().into_bytes(),
        session::Value::Int(v) => v.to_string().into_bytes(),
        session::Value::Bool(v) => if v { "ON" } else { "OFF" }.into(),
        other => other.as_bytes().unwrap_or_default().to_vec(),
    }
}

/// `iter_schema_engines`. MySQL lists the engines in the order of a hash table.
fn engines(thd: &Thd) -> Vec<Row> {
    let default = thd
        .variables
        .default_storage_engine
        .as_ref()
        .map(|n| n.to_vec())
        .unwrap_or_default();
    let shown = installed_engines().into_iter().filter(|e| e.flags() & HTON_HIDDEN == 0);
    shown
        .map(|engine| {
            let is_default = engine.name().as_bytes().eq_ignore_ascii_case(&default);
            let is_transactional = engine.flags() & HTON_TEMPORARY_NOT_SUPPORTED == 0 && engine.name() == "InnoDB";
            let yes = |on: bool| text(if on { "YES" } else { "NO" });
            vec![
                text(engine.name()),
                text(if is_default { "DEFAULT" } else { "YES" }),
                text(engine.comment()),
                yes(is_transactional),
                yes(is_transactional),
                yes(is_transactional),
            ]
        })
        .collect()
}

/// `fill_schema_processlist`. `Info` of all of a statement, or of its first 100 characters.
pub fn processlist(thd: &Thd, full: bool) -> Vec<Row> {
    let now = session::my_micro_time() / 1_000_000;
    let ctx = &thd.security_ctx;
    // PROCESS_ACL
    let sees_all = ctx.check_access(1 << 10);
    let user = ctx.priv_user.clone();
    let mut threads = THD_MANAGER.all_thds();
    threads.sort_by_key(|t| t.thread_id);
    let mut rows = Vec::new();
    for thread in threads {
        let data = thread.data();
        if !sees_all && data.user != user {
            continue;
        }
        let command = thread.command();
        let host = match data.peer_port {
            0 => data.host.clone(),
            port => [&data.host[..], format!(":{port}").as_bytes()].concat(),
        };
        let start = thread.start_time() / 1_000_000;
        let info = data.query.as_ref().map(|query| match full {
            true => query.to_vec(),
            false => query[..query.len().min(PROCESS_LIST_WIDTH)].to_vec(),
        });
        let state = thread.stage().name();
        rows.push(vec![
            Value::Uint(thread.thread_id.into()),
            text(&data.user),
            text(host),
            data.db.as_ref().map_or(Value::Null, text),
            text(command.name(false)),
            if start == 0 {
                Value::Null
            } else {
                Value::Int(now as i64 - start as i64)
            },
            if command == EnumServerCommand::Sleep {
                text("")
            } else {
                state.map_or(Value::Null, text)
            },
            info.map_or(Value::Null, Value::Text),
        ]);
    }
    rows
}

/// `PROCESS_LIST_WIDTH`
pub const PROCESS_LIST_WIDTH: usize = 100;

/// `fill_plugins`
fn plugins() -> Vec<Row> {
    let shown = session::sql_plugin::PLUGINS.iter();
    shown
        .map(|p| {
            vec![
                text(p.name),
                text(p.version),
                text(if p.is_active() { "ACTIVE" } else { "DISABLED" }),
                text(p.plugin_type),
                text(p.type_version),
                Value::Null,
                Value::Null,
                text(p.author),
                text(p.descr),
                text("GPL"),
                text(match p.load_option() {
                    LoadOption::Off => "OFF",
                    LoadOption::On => "ON",
                    _ => "FORCE",
                }),
            ]
        })
        .collect()
}
