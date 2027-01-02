// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_show.cc.

//! The SHOW statements.

pub mod binlog_events;
pub(crate) mod create;
mod engine;
mod info;
pub mod replication;

pub use create::{ha_row_type, show_create, show_create_database, store_create_info};

use crate::sql_error;
use crate::sql_parse::Command;
use crate::system_tables::state::PROCESS_LIST_WIDTH;
use crate::{rpl_source, sp, sql_trigger};
use errors::ER_NOT_SUPPORTED_YET;
use handler::{FieldType, HaStatType};
use item::{Items, Printer, QT_ORDINARY, string_field_type};
use parser::EnumSpType;
use parser::{PtShow, WildOrWhere};
use protocol::SendField;
use session::{Reported, Sqlcom, Thd};
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info};

/// `lex->sql_command` of each
pub fn sql_command(show: &PtShow) -> Sqlcom {
    match show {
        PtShow::BinaryLogStatus => Sqlcom::ShowBinlogStatus,
        PtShow::BinlogEvents { .. } => Sqlcom::ShowBinlogEvents,
        PtShow::Binlogs => Sqlcom::ShowBinlogs,
        PtShow::Charsets(_) => Sqlcom::ShowCharsets,
        PtShow::Collations(_) => Sqlcom::ShowCollations,
        PtShow::CountErrors | PtShow::CountWarnings => Sqlcom::Select,
        PtShow::CreateDatabase { .. } => Sqlcom::ShowCreateDb,
        PtShow::CreateEvent(_) => Sqlcom::ShowCreateEvent,
        PtShow::CreateFunction(_) => Sqlcom::ShowCreateFunc,
        PtShow::CreateLibrary(_) => Sqlcom::ShowCreateLibrary,
        PtShow::CreateMaskingPolicy { .. } => Sqlcom::ShowCreateMaskingPolicy,
        PtShow::CreateProcedure(_) => Sqlcom::ShowCreateProc,
        PtShow::CreateTable(_) | PtShow::CreateView(_) => Sqlcom::ShowCreate,
        PtShow::CreateTrigger(_) => Sqlcom::ShowCreateTrigger,
        PtShow::CreateUser(_) => Sqlcom::ShowCreateUser,
        PtShow::Databases(_) => Sqlcom::ShowDatabases,
        PtShow::EngineLogs { .. } => Sqlcom::ShowEngineLogs,
        PtShow::EngineMutex { .. } => Sqlcom::ShowEngineMutex,
        PtShow::EngineStatus { .. } => Sqlcom::ShowEngineStatus,
        PtShow::Engines => Sqlcom::ShowStorageEngines,
        PtShow::Errors { .. } => Sqlcom::ShowErrors,
        PtShow::Events { .. } => Sqlcom::ShowEvents,
        PtShow::Fields { .. } => Sqlcom::ShowFields,
        PtShow::FunctionCode(_) => Sqlcom::ShowFuncCode,
        PtShow::Grants { .. } => Sqlcom::ShowGrants,
        PtShow::Keys { .. } => Sqlcom::ShowKeys,
        PtShow::OpenTables { .. } => Sqlcom::ShowOpenTables,
        PtShow::Plugins => Sqlcom::ShowPlugins,
        PtShow::Privileges => Sqlcom::ShowPrivileges,
        PtShow::ProcedureCode(_) => Sqlcom::ShowProcCode,
        PtShow::Processlist { .. } => Sqlcom::ShowProcesslist,
        PtShow::Profile { .. } => Sqlcom::ShowProfile,
        PtShow::Profiles => Sqlcom::ShowProfiles,
        PtShow::RelaylogEvents { .. } => Sqlcom::ShowRelaylogEvents,
        PtShow::ReplicaStatus { .. } => Sqlcom::ShowReplicaStatus,
        PtShow::Replicas => Sqlcom::ShowReplicas,
        PtShow::Status { .. } => Sqlcom::ShowStatus,
        PtShow::StatusFunc(_) => Sqlcom::ShowStatusFunc,
        PtShow::StatusLibrary(_) => Sqlcom::ShowStatusLibrary,
        PtShow::StatusProc(_) => Sqlcom::ShowStatusProc,
        PtShow::TableStatus { .. } => Sqlcom::ShowTableStatus,
        PtShow::Tables { .. } => Sqlcom::ShowTables,
        PtShow::Triggers { .. } => Sqlcom::ShowTriggers,
        PtShow::Variables { .. } => Sqlcom::ShowVariables,
        PtShow::Warnings { .. } => Sqlcom::ShowWarns,
    }
}

/// The statement is a query on views, which PREPARE resolves.
pub fn is_query(show: &PtShow) -> bool {
    matches!(
        show,
        PtShow::Charsets(_)
            | PtShow::Collations(_)
            | PtShow::Databases(_)
            | PtShow::Tables { .. }
            | PtShow::TableStatus { .. }
            | PtShow::Fields { .. }
            | PtShow::Keys { .. }
            | PtShow::Triggers { .. }
            | PtShow::Events { .. }
            | PtShow::StatusProc(_)
            | PtShow::StatusFunc(_)
            | PtShow::StatusLibrary(_)
            | PtShow::Variables { .. }
            | PtShow::Status { .. }
            | PtShow::Engines
            | PtShow::Plugins
            | PtShow::OpenTables { .. }
    )
}

/// `Sql_cmd_show::execute`
pub fn execute(command: Command, show: PtShow) -> Result<(), Reported> {
    crate::auth::precheck::check_show(command.thd, &show)?;
    match show {
        PtShow::Warnings { opt_limit_clause } => sql_error::show_warnings(command, opt_limit_clause, false),
        PtShow::Errors { opt_limit_clause } => sql_error::show_warnings(command, opt_limit_clause, true),
        PtShow::EngineStatus {
            opt_engine: Some(engine),
        } if engine.eq_ignore_ascii_case(b"performance_schema") => show_performance_schema_status(command),
        PtShow::CreateTable(table) => show_create(command, &table, false),
        PtShow::CreateView(table) => show_create(command, &table, true),
        PtShow::CreateProcedure(name) => sp::show_create_routine(command, EnumSpType::Procedure, &name),
        PtShow::CreateFunction(name) => sp::show_create_routine(command, EnumSpType::Function, &name),
        PtShow::CreateLibrary(name) => sp::show_create_routine(command, EnumSpType::Library, &name),
        PtShow::CreateEvent(name) => crate::events::show_create_event(command, &name),
        PtShow::CreateTrigger(name) => sql_trigger::show_create_trigger(command, &name),
        PtShow::CreateDatabase { if_not_exists, name } => show_create_database(command, &name, if_not_exists),
        PtShow::Privileges => crate::auth::show_privileges(command),
        PtShow::CreateUser(user) => crate::auth::show_create_user(command, &user),
        PtShow::Grants {
            opt_for_user,
            opt_using_users,
        } => crate::auth::show_grants(command, opt_for_user.as_deref(), &opt_using_users),
        PtShow::Charsets(filter) => info::show_charsets(command, filter),
        PtShow::Collations(filter) => info::show_collations(command, filter),
        PtShow::Databases(filter) => info::show_databases(command, filter),
        PtShow::Tables {
            show_cmd_type,
            opt_db,
            wild_or_where,
        } => info::show_tables(command, Some(show_cmd_type), opt_db.as_ref(), *wild_or_where),
        PtShow::TableStatus { opt_db, wild_or_where } => {
            info::show_tables(command, None, opt_db.as_ref(), *wild_or_where)
        }
        PtShow::Fields {
            show_cmd_type,
            table_ident,
            wild_or_where,
        } => info::show_columns(command, show_cmd_type, &table_ident, *wild_or_where),
        PtShow::Keys {
            extended_show,
            table_ident,
            where_,
        } => info::show_keys(command, extended_show, &table_ident, where_),
        PtShow::Triggers {
            opt_db, wild_or_where, ..
        } => info::show_triggers(command, opt_db.as_ref(), *wild_or_where),
        PtShow::Events { opt_db, wild_or_where } => info::show_events(command, opt_db.as_ref(), *wild_or_where),
        PtShow::StatusProc(filter) => info::show_routines(command, Sqlcom::ShowStatusProc, "PROCEDURE", filter),
        PtShow::StatusFunc(filter) => info::show_routines(command, Sqlcom::ShowStatusFunc, "FUNCTION", filter),
        PtShow::StatusLibrary(filter) => info::show_libraries(command, filter),
        PtShow::Variables {
            var_type,
            wild_or_where,
        } => info::show_variables(command, false, var_type, *wild_or_where),
        PtShow::Status {
            var_type,
            wild_or_where,
        } => info::show_variables(command, true, var_type, *wild_or_where),
        PtShow::Engines => {
            let names = [
                ("ENGINE", "Engine"),
                ("SUPPORT", "Support"),
                ("COMMENT", "Comment"),
                ("TRANSACTIONS", "Transactions"),
                ("XA", "XA"),
                ("SAVEPOINTS", "Savepoints"),
            ];
            info::show_state(
                command,
                Sqlcom::ShowStorageEngines,
                "ENGINES",
                &names,
                Vec::new(),
                WildOrWhere::default(),
            )
        }
        PtShow::Plugins => {
            let names = [
                ("PLUGIN_NAME", "Name"),
                ("PLUGIN_STATUS", "Status"),
                ("PLUGIN_TYPE", "Type"),
                ("PLUGIN_LIBRARY", "Library"),
                ("PLUGIN_LICENSE", "License"),
            ];
            info::show_state(
                command,
                Sqlcom::ShowPlugins,
                "PLUGINS",
                &names,
                Vec::new(),
                WildOrWhere::default(),
            )
        }
        PtShow::OpenTables { opt_db, wild_or_where } => {
            let names = [
                ("`Database`", "Database"),
                ("`Table`", "Table"),
                ("In_use", "In_use"),
                ("Name_locked", "Name_locked"),
            ];
            let db = opt_db.map(|db| format!("`Database` = '{}'", String::from_utf8_lossy(&db).replace('\'', "''")));
            let conditions = db.into_iter().collect();
            info::show_state(
                command,
                Sqlcom::ShowOpenTables,
                "OPEN_TABLES",
                &names,
                conditions,
                *wild_or_where,
            )
        }
        PtShow::Processlist { verbose } => show_processlist(command, verbose),
        show @ (PtShow::ReplicaStatus { .. } | PtShow::Replicas | PtShow::RelaylogEvents { .. }) => {
            crate::rpl_replica::replication(command.thd)?.show(command, show)
        }
        PtShow::BinaryLogStatus => rpl_source::show_binary_log_status(command),
        PtShow::BinlogEvents {
            opt_log_file_name,
            pos,
            opt_limit_clause,
        } => binlog_events::show_binlog_events(command, opt_log_file_name.as_deref(), pos, opt_limit_clause),
        PtShow::Binlogs => rpl_source::show_binlogs(command),
        PtShow::CountWarnings | PtShow::CountErrors => {
            let count = if matches!(show, PtShow::CountErrors) {
                "errors"
            } else {
                "warnings"
            };
            info::show_count(command, count)
        }
        PtShow::EngineLogs { opt_engine } => engine::show_engine(command, opt_engine, HaStatType::EngineLogs),
        PtShow::EngineMutex { opt_engine } => engine::show_engine(command, opt_engine, HaStatType::EngineMutex),
        PtShow::EngineStatus { opt_engine } => engine::show_engine(command, opt_engine, HaStatType::EngineStatus),
        show => {
            // The name of the variant is the name of the statement.
            let name = format!("{show:?}");
            let end = name.find(|c: char| !c.is_alphanumeric()).unwrap_or(name.len());
            let what = format!("SHOW {}", &name[..end]);
            Err(command.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.as_str().into()]))
        }
    }
}

/// `mysqld_list_processes`
fn show_processlist(command: Command, verbose: bool) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    crate::system_tables::state::warn_processlist(thd);
    thd.enter_stage(session::stages::stage_init);
    let width = if verbose {
        thd.variables.max_allowed_packet as usize
    } else {
        PROCESS_LIST_WIDTH
    };
    let rows = crate::system_tables::state::processlist(thd, width, true);
    let number = |name| {
        let (field, cs) = empty_string(name, 0);
        let number = SendField {
            length: 22,
            flags: 1 | 128,
            decimals: 0,
            field_type: FieldType::Longlong,
            ..field
        };
        (number, cs)
    };
    let time = |name| {
        let (field, _) = number(name);
        let time = SendField {
            length: 8,
            flags: 1 | 128,
            field_type: FieldType::Long,
            ..field
        };
        (time, strings::my_charset_bin)
    };
    let nullable = |name, chars| {
        let (field, cs) = empty_string(name, chars);
        (SendField { flags: 0, ..field }, cs)
    };
    let width = if verbose { 65_536 } else { PROCESS_LIST_WIDTH as u32 };
    let (id, _) = number(b"Id");
    let columns = [
        (id, strings::my_charset_bin),
        empty_string(b"User", 32),
        empty_string(b"Host", 255),
        nullable(b"db", 64),
        empty_string(b"Command", 16),
        time(b"Time"),
        nullable(b"State", 30),
        nullable(b"Info", width),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), protocol::SEND_NUM_ROWS | protocol::SEND_EOF)?;
    for row in rows {
        protocol.start_row();
        for value in row {
            match value {
                perfschema::Value::Uint(v) => protocol.store_longlong(v as i64, true, 0),
                perfschema::Value::Int(v) => protocol.store_long(v, 0),
                perfschema::Value::Text(text) => protocol.store_string(&text, system_charset_info),
                _ => protocol.store_null(),
            }
        }
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}

/// `pfs_show_status`
fn show_performance_schema_status(command: Command) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let columns = [
        empty_string(b"Type", 10),
        empty_string(b"Name", 512),
        empty_string(b"Status", 10),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), protocol::SEND_NUM_ROWS | protocol::SEND_EOF)?;
    for (name, value) in perfschema::show_status() {
        protocol.start_row();
        protocol.store_string(b"performance_schema", system_charset_info);
        protocol.store_string(name.as_bytes(), system_charset_info);
        protocol.store_string(value.to_string().as_bytes(), system_charset_info);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}

/// `append_identifier`
pub fn append_identifier(thd: &Thd, out: &mut Vec<u8>, name: &[u8]) {
    Printer::new(&Items::default(), thd, out, QT_ORDINARY).identifier(name);
}

/// The metadata of an `Item_empty_string`: a text of so many characters, which is never NULL.
pub fn empty_string(name: &[u8], chars: u32) -> (SendField<'_>, &'static CharsetInfo) {
    const NOT_NULL_FLAG: u32 = 1;
    let length = chars * system_charset_info.mbmaxlen;
    let field = SendField {
        db_name: b"",
        table_name: b"",
        org_table_name: b"",
        col_name: name,
        org_col_name: b"",
        length,
        flags: NOT_NULL_FLAG,
        decimals: 31,
        field_type: string_field_type(length),
    };
    (field, system_charset_info)
}
