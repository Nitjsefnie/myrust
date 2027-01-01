// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_show.cc (what fills schema_tables).

//! The tables of `information_schema` whose rows are the state of the server.

use handler::{HTON_HIDDEN, HTON_TEMPORARY_NOT_SUPPORTED, installed_engines};
use perfschema::{Row, StateTable, Value, register, text};
use session::sql_plugin::LoadOption;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, Reported, Severity, Thd};

pub fn init() {
    type Rows = fn(&mut Thd) -> Result<Vec<Row>, Reported>;
    let tables: [(&str, Rows); 4] = [
        ("ENGINES", |thd| Ok(engines(thd))),
        ("PROCESSLIST", |thd| {
            warn_processlist(thd);
            Ok(processlist(thd, false))
        }),
        ("PLUGINS", |_| Ok(plugins())),
        ("OPEN_TABLES", |_| Ok(open_tables())),
    ];
    for (name, rows) in tables {
        register(name, StateTable::readonly(rows));
    }
}

/// `fill_open_tables`
fn open_tables() -> Vec<Row> {
    let tables = crate::sql_base::list_open_tables().into_iter();
    tables
        .map(|(db, table, used)| vec![text(db), text(table), Value::Uint(used), Value::Uint(0)])
        .collect()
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

/// What `List_process_list` and `Fill_process_list` say first.
pub fn warn_processlist(thd: &mut Thd) {
    let args = [
        "INFORMATION_SCHEMA.PROCESSLIST".into(),
        "performance_schema.processlist".into(),
    ];
    thd.push_warning(Severity::Warning, errors::ER_WARN_DEPRECATED_SYNTAX, &args);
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
                // `stage_init`: what the session that asks is in
                let own = (thread.thread_id == thd.shared.thread_id).then_some("init");
                state.or(own).map_or(Value::Null, text)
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
