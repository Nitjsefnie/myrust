// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc.

//! Statements: from the text that a client sends to its answer.
//!
//! [`Sql`] is the `protocol::Dispatcher` of the server. A statement is parsed, its command is found by its tree, and each command has its
//! function in the module named after MySQL's file.

mod dd_sql_view;
mod error_handler;
pub mod handler;
pub mod lock;
mod lock_tables;
pub mod mdl;
mod select_into;
mod set_var;
pub mod sql_alter;
pub mod sql_base;
pub mod sql_cmd_ddl;
pub mod sql_db;

mod sql_create_select;
mod sql_data_change;
mod sql_delete;
mod sql_error;
mod sql_insert;
mod sql_load;
mod sql_parse;
mod sql_prepare;
pub mod sql_reload;
mod sql_select;
pub mod sql_show;
pub mod sql_table;
mod sql_update;
mod sql_view;
pub mod system_tables;
pub mod table;
mod table_generators;
mod thread_tables;
pub mod value_generator;

/// The statements of all sessions are answered by it.
pub struct Sql;
