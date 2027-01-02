// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc.

//! Statements: from the text that a client sends to its answer.
//!
//! [`Sql`] is the `protocol::Dispatcher` of the server. A statement is parsed, its command is found by its tree, and each command has its
//! function in the module named after MySQL's file.

pub mod auth;
mod dd_sql_view;
mod decide_logging_format;
mod error_handler;
mod event_queue;
mod event_scheduler;
pub mod events;
mod global_read_lock;
pub mod handler;
pub mod lock;
mod lock_tables;
mod locked_tables;
mod log_tables;
pub mod mdl;
mod opt_explain;
mod partition_info;
mod prelocking;
pub mod query_logger;
mod query_text;
pub mod scripts;
mod select_into;
mod set_var;
pub mod sql_alter;
pub mod sql_base;
pub mod sql_cmd_ddl;
mod sql_cmd_srs;
pub mod sql_db;

pub mod rpl_async_conn_failover_table_operations;
mod rpl_gtid_persist;
pub mod rpl_replica;
pub mod rpl_source;
pub mod rpl_sys_table_access;
mod sp;
mod sp_check;
mod sp_head;
mod sp_instr;
mod sp_rcontext;
mod sql_admin;
mod sql_component;
mod sql_create_select;
mod sql_cursor;
mod sql_data_change;
mod sql_delete;
mod sql_error;
mod sql_foreign_key_constraint;
mod sql_get_diagnostics;
mod sql_handler;
mod sql_insert;
mod sql_load;
mod sql_parse;
mod sql_partition;
mod sql_partition_alter;
mod sql_prepare;
pub mod sql_reload;
mod sql_rewrite;
mod sql_select;
pub mod sql_show;
mod sql_show_program;
mod sql_signal;
pub mod sql_table;
pub mod sql_tablespace;
pub mod sql_timer;
pub mod sql_trigger;
mod sql_update;
mod sql_view;
mod statement_digest;
mod statement_log;
mod status_readers;
pub mod system_tables;
pub mod table;
mod table_generators;
mod thread_tables;
pub mod transaction;
pub mod tztime;
pub mod value_generator;
mod xa;

/// Tells the lower crates what they ask of this one. Called once, at the start of the server.
pub fn init() {
    item::item_func_sp::set_stored_functions(&sp::Functions);
    let _ = ::handler::UNPACK_TABLE.set(table_generators::unpack_table);
    let _ = item::item_geofunc::ACQUIRE_SRS.set(sql_cmd_srs::acquire);
    let _ = item::item_create::INTERNAL_FUNCTIONS.set(system_tables::make_function);
    binlog::sys_vars::init();
    binlog::session_log::init();
    sql_foreign_key_constraint::init();
    let _ = binlog::binlog::FLUSH_ENGINES.set(rpl_source::ha_flush_logs);
    let _ = binlog::rpl_gtid_state::GTID_TABLE_PERSISTOR.set(&rpl_gtid_persist::Persistor);
    auth::init();
    session::sys_vars_hooks::register_update("event_scheduler_update", events::event_scheduler_update);
    status_readers::register();
    query_logger::register();
}

/// The statements of all sessions are answered by it.
pub struct Sql;

pub use lock_tables::is_under_lock_tables;
pub use sql_parse::{Command, execute_query, execute_query_bytes};

/// Wakes the plugins and components that were installed when the server stopped, and those of `--plugin-load`.
pub fn init_components(plugin_load: &[Vec<u8>], skip_plugin_table: bool) {
    let mut thd = dd::bootstrapper::new_bootstrap_session(false);
    let lists: Vec<String> = plugin_load
        .iter()
        .map(|list| String::from_utf8_lossy(list).into_owned())
        .collect();
    sql_component::init(&mut thd, &lists, skip_plugin_table);
    error_log::set_thread_id(0);
}
