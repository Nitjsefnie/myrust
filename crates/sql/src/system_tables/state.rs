// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_show.cc (what fills schema_tables).

//! The tables of `information_schema` whose rows are the state of the server.

use super::functions::{TableStatistics, names_of_column_acls};
use crate::mdl::MdlType;
use crate::sql_base::{OpenedTable, close_table, open_table};
use crate::sql_show::create::{current_timestamp, has_generated_invisible_primary_key, print_default_clause};
use crate::table::TableName;
use handler::*;
use item::item_udf_func::{UdfCall, UdfFunc, all_udfs};
use perfschema::{Row, StateTable, Value, register, text};
use session::auth_acls::COL_ACLS;
use session::sql_plugin::LoadOption;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, KilledState, Reported, Severity, Thd};
use strings::{SqlString, my_charset_utf8mb3_general_ci};

pub fn init() {
    type Rows = fn(&mut Thd) -> Result<Vec<Row>, Reported>;
    let tables: [(&str, Rows); 12] = [
        ("metadata_locks", |_| Ok(metadata_locks())),
        ("user_defined_functions", |_| Ok(user_defined_functions())),
        ("USER_PRIVILEGES", |thd| Ok(privileges(thd, "USER_PRIVILEGES"))),
        ("SCHEMA_PRIVILEGES", |thd| Ok(privileges(thd, "SCHEMA_PRIVILEGES"))),
        ("TABLE_PRIVILEGES", |thd| Ok(privileges(thd, "TABLE_PRIVILEGES"))),
        ("COLUMN_PRIVILEGES", |thd| Ok(privileges(thd, "COLUMN_PRIVILEGES"))),
        ("ENGINES", |thd| Ok(engines(thd))),
        ("PROCESSLIST", |thd| {
            warn_processlist(thd);
            Ok(processlist(thd, PROCESS_LIST_INFO_WIDTH, false))
        }),
        ("PLUGINS", |_| Ok(plugins())),
        ("OPEN_TABLES", |thd| Ok(open_tables(thd))),
        ("TMP_TABLE_COLUMNS", |thd| of_temporary(thd, tmp_table_columns)),
        ("TMP_TABLE_KEYS", |thd| of_temporary(thd, tmp_table_keys)),
    ];
    for (name, rows) in tables {
        register(name, StateTable::readonly(rows));
    }
}

/// `table_user_defined_functions`
fn user_defined_functions() -> Vec<Row> {
    let row = |udf: UdfFunc| {
        let return_type = match udf.func {
            UdfCall::Text(..) => "char",
            UdfCall::Int(_) => "integer",
        };
        let type_ = text("function");
        vec![text(udf.name), text(return_type), type_, Value::Null, Value::Int(1)]
    };
    all_udfs().into_iter().map(row).collect()
}

fn privileges(thd: &Thd, table: &str) -> Vec<Row> {
    crate::auth::privilege_rows(thd, table).unwrap_or_default()
}

/// `table_metadata_locks`
fn metadata_locks() -> Vec<Row> {
    use crate::mdl::{MdlDuration, MdlType as T, Namespace as N, metadata_locks};
    let threads = psi::threads();
    let row = |(key, type_, granted, session, duration): (crate::mdl::MdlKey, T, bool, u32, MdlDuration)| {
        let owner = threads.iter().find(|t| t.processlist_id() == Some(session.into()));
        let (kind, with_schema) = match key.namespace {
            N::Global => ("GLOBAL", false),
            N::BackupLock => ("BACKUP LOCK", false),
            N::Tablespace => ("TABLESPACE", false),
            N::Schema => ("SCHEMA", true),
            N::Table => ("TABLE", true),
            N::Function => ("FUNCTION", true),
            N::Procedure => ("PROCEDURE", true),
            N::Library => ("LIBRARY", true),
            N::Trigger => ("TRIGGER", true),
            N::Event => ("EVENT", true),
            N::Commit => ("COMMIT", false),
            N::UserLevelLock => ("USER LEVEL LOCK", false),
            N::LockingService => ("LOCKING SERVICE", true),
            N::Srid => ("SRID", false),
            N::AclCache => ("ACL CACHE", false),
            N::ColumnStatistics => ("COLUMN STATISTICS", true),
            N::ResourceGroups => ("RESOURCE_GROUPS", false),
            N::ForeignKey => ("FOREIGN KEY", true),
            N::CheckConstraint => ("CHECK CONSTRAINT", true),
        };
        let name = |name: &str| if name.is_empty() { Value::Null } else { text(name) };
        vec![
            text(kind),
            if with_schema { name(&key.db) } else { Value::Null },
            name(&key.name),
            Value::Null,
            Value::Uint(0),
            text(match type_ {
                T::IntentionExclusive => "INTENTION_EXCLUSIVE",
                T::Shared => "SHARED",
                T::SharedHighPrio => "SHARED_HIGH_PRIO",
                T::SharedRead => "SHARED_READ",
                T::SharedWrite => "SHARED_WRITE",
                T::SharedWriteLowPrio => "SHARED_WRITE_LOW_PRIO",
                T::SharedUpgradable => "SHARED_UPGRADABLE",
                T::SharedReadOnly => "SHARED_READ_ONLY",
                T::SharedNoWrite => "SHARED_NO_WRITE",
                T::SharedNoReadWrite => "SHARED_NO_READ_WRITE",
                T::Exclusive => "EXCLUSIVE",
            }),
            text(match duration {
                MdlDuration::Statement => "STATEMENT",
                MdlDuration::Transaction => "TRANSACTION",
                MdlDuration::Explicit => "EXPLICIT",
            }),
            text(if granted { "GRANTED" } else { "PENDING" }),
            Value::Null,
            owner.map_or(Value::Null, |t| Value::Uint(t.thread_internal_id)),
            owner.map_or(Value::Null, |t| Value::Uint(t.events.lock().current_event_id())),
        ]
    };
    metadata_locks().into_iter().map(row).collect()
}

/// `fill_open_tables`
fn open_tables(thd: &Thd) -> Vec<Row> {
    use session::auth_acls::SELECT_ACL;
    let sees = |db: &str, table: &str| ::auth::may_access_table(thd, SELECT_ACL, db.as_bytes(), table.as_bytes(), true);
    let tables = crate::sql_base::list_open_tables().into_iter();
    tables
        .filter(|(db, table, _)| sees(db, table).is_some())
        .map(|(db, table, used)| vec![text(db), text(table), Value::Uint(used), Value::Uint(0)])
        .collect()
}

/// The rows that `make` gives for the temporary table of SHOW COLUMNS or SHOW INDEX
fn of_temporary(
    thd: &mut Thd,
    make: fn(&mut Thd, &TableName, &mut Table) -> Result<Vec<Row>, Reported>,
) -> Result<Vec<Row>, Reported> {
    let Some(name) = thd.slot::<TableStatistics>().temporary.clone() else {
        return Ok(Vec::new());
    };
    let OpenedTable::Table(mut table) = open_table(thd, &name, MdlType::SharedRead)? else {
        return Ok(Vec::new());
    };
    let rows = make(thd, &name, &mut table);
    close_table(thd, table);
    rows
}

/// Whether the key that the server has made itself is left out
fn hides_gipk(thd: &Thd, share: &TableShare) -> bool {
    !thd.variables.show_gipk_in_create_table_and_information_schema && has_generated_invisible_primary_key(share)
}

/// `get_schema_tmp_table_columns_record`; the pattern of LIKE is looked at later.
fn tmp_table_columns(thd: &mut Thd, name: &TableName, table: &mut Table) -> Result<Vec<Row>, Reported> {
    let share = table.share.clone();
    let (db, table_name) = (name.db.as_bytes(), name.table_name.as_bytes());
    let grant = ::auth::fill_effective_table_privileges(&thd.security_ctx, db, table_name);
    let mut rows = Vec::new();
    for field in share.fields.iter().skip(hides_gipk(thd, &share).into()) {
        let column = field.field_name.as_bytes();
        let rights = ::auth::get_column_grant(&thd.security_ctx, grant, db, table_name, column) & COL_ACLS;
        if rights == 0 {
            continue;
        }
        let mut sql_type = SqlString::new(my_charset_utf8mb3_general_ci);
        field.sql_type(&mut sql_type);
        let has = |flag: u32| field.flags & flag != 0;
        let default = print_default_clause(thd, field, &share.default_values, false)?;
        let mut extra = Vec::new();
        if field.has_update_default_datetime_value_expression() {
            extra.push(format!("on update {}", current_timestamp(field)));
        }
        if field.auto_flags & NEXT_NUMBER != 0 {
            extra.push("auto_increment".to_owned());
        } else if field.is_gcol() {
            extra.push(
                if field.is_virtual_gcol() {
                    "VIRTUAL GENERATED"
                } else {
                    "STORED GENERATED"
                }
                .to_owned(),
            );
        }
        if field.hidden == HiddenType::HiddenUser {
            extra.push("INVISIBLE".to_owned());
        }
        rows.push(vec![
            text(&*field.field_name),
            text(sql_type.as_bytes()),
            if field.has_charset() {
                text(field.charset.m_coll_name)
            } else {
                Value::Null
            },
            text(if has(NOT_NULL_FLAG) { "NO" } else { "YES" }),
            text(match () {
                () if has(PRI_KEY_FLAG) => "PRI",
                () if has(UNIQUE_KEY_FLAG) => "UNI",
                () if has(MULTIPLE_KEY_FLAG) => "MUL",
                () => "",
            }),
            default.map_or(Value::Null, |(value, _)| text(value)),
            // MySQL writes this word, not the value NULL.
            text(if extra.is_empty() {
                "NULL".to_owned()
            } else {
                extra.join(" ")
            }),
            text(names_of_column_acls(rights)),
            text(&field.comment),
            field.gcol_info.as_ref().map_or(Value::Null, |g| text(&g.expr)),
        ]);
    }
    Ok(rows)
}

/// `get_schema_tmp_table_keys_record`
fn tmp_table_keys(thd: &mut Thd, name: &TableName, table: &mut Table) -> Result<Vec<Row>, Reported> {
    let share = table.share.clone();
    if let Err(error) = table.info(thd, HA_STATUS_VARIABLE | HA_STATUS_TIME) {
        return Err(table.print_error(thd, error));
    }
    let mut rows = Vec::new();
    for (i, key) in share.keys.iter().enumerate().skip(hides_gipk(thd, &share).into()) {
        for (j, part) in key.user_parts().iter().enumerate() {
            let field = &share.fields[part.field_index as usize];
            let is_ordered = table.file.index_flags(&share, i as u32, j as u32, false) & HA_READ_ORDER != 0;
            let stats = table.file.stats();
            let per_key = stats.rec_per_key.get(i).and_then(|k| k.get(j)).filter(|&&n| n >= 0.0);
            let is_part = key.flags & HA_FULLTEXT == 0 && u32::from(part.length) != field.key_length();
            let is_disabled = share.keys_in_use >> i & 1 == 0 && key.is_visible;
            let yes = |is: bool, no: &str| text(if is { "YES" } else { no });
            rows.push(vec![
                text(&name.table_name),
                Value::Int((key.flags & HA_NOSAME == 0).into()),
                text(""),
                text(&*key.name),
                Value::Int(j as i64 + 1),
                if field.is_hidden_by_system() {
                    Value::Null
                } else {
                    text(&*field.field_name)
                },
                match is_ordered {
                    true => text(if part.is_reverse() { "D" } else { "A" }),
                    false => Value::Null,
                },
                per_key.map_or(Value::Null, |&n| {
                    Value::Int((stats.records as f64 / f64::from(n)).round() as i64)
                }),
                match is_part {
                    true => Value::Int((u32::from(part.length) / field.charset.mbmaxlen).into()),
                    false => Value::Null,
                },
                Value::Null,
                yes(field.flags & NOT_NULL_FLAG == 0, ""),
                text(match key.algorithm {
                    _ if key.flags & HA_SPATIAL != 0 => "SPATIAL",
                    KeyAlgorithm::SeSpecific => "",
                    KeyAlgorithm::Btree => "BTREE",
                    KeyAlgorithm::Rtree => "RTREE",
                    KeyAlgorithm::Hash => "HASH",
                    KeyAlgorithm::Fulltext => "FULLTEXT",
                }),
                text(if is_disabled { "disabled" } else { "" }),
                text(&key.comment),
                yes(key.is_visible, "NO"),
                match field.is_field_for_functional_index() {
                    true => field.gcol_info.as_ref().map_or(Value::Null, |g| text(&g.expr)),
                    false => Value::Null,
                },
            ]);
        }
    }
    Ok(rows)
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

/// `fill_schema_processlist`, and `mysqld_list_processes` with `is_show`. `width`: how much of a statement is shown
pub fn processlist(thd: &Thd, width: usize, is_show: bool) -> Vec<Row> {
    let now = session::my_micro_time() / 1_000_000;
    let ctx = &thd.security_ctx;
    let sees_all = ctx.check_access(session::auth_acls::PROCESS_ACL);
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
            port if port != 0 && !data.host_or_ip().is_empty() => {
                [data.host_or_ip(), format!(":{port}").as_bytes()].concat()
            }
            _ if is_show => data.host.clone(),
            _ => data.host_or_ip().to_vec(),
        };
        let start = thread.start_time() / 1_000_000;
        let mut info = data.query.as_ref().map(|query| query.to_vec());
        if data.is_srv_session {
            info = Some(match info {
                Some(query) if !query.is_empty() => [b"PLUGIN: ", &query[..]].concat(),
                _ => b"PLUGIN".into(),
            });
        }
        info.iter_mut().for_each(|info| info.truncate(width));
        let state = thread.state_info();
        rows.push(vec![
            Value::Uint(thread.thread_id.into()),
            text(data.user_name()),
            text(host),
            data.db.as_ref().map_or(Value::Null, text),
            text(match thread.killed() {
                KilledState::KillConnection => "Killed",
                _ => command.name(false),
            }),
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

pub const PROCESS_LIST_WIDTH: usize = 100;
pub const PROCESS_LIST_INFO_WIDTH: usize = 65535;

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
        .chain(components::plugins::installed().into_iter().map(|p| {
            vec![
                text(p.name),
                text(p.version),
                text("ACTIVE"),
                text(p.plugin_type),
                text(p.type_version),
                text(p.soname),
                text(components::plugins::LIBRARY_VERSION),
                text(p.author),
                text(p.descr),
                text(p.license),
                text("ON"),
            ]
        }))
        .collect()
}
