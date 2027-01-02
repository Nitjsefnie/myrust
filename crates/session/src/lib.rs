// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_class.h.

//! A session: `Thd`, its diagnostics area, its variables. It knows no table and no statement.

pub mod auth_acls;
pub mod charset;
pub mod command;
mod innodb_sys_vars;
pub mod io_cache;
pub mod keycaches;
mod locale_tables;
mod my_decimal;
#[rustfmt::skip]
pub mod mysqld_options;
pub mod persisted_variable;
mod psi_statement;
pub mod query_options;
pub mod security_ctx;
pub mod services;
pub mod set_var;
pub mod sql_command;
mod sql_error;
pub mod sql_locale;
pub mod sql_mode;
pub mod sql_plugin;
pub mod sql_time;
mod stack;
pub mod stages;
pub mod status_vars;
mod status_vars_def;
pub mod sys_str;
pub mod sys_vars;
#[rustfmt::skip]
mod sys_vars_def;
pub mod sys_vars_hooks;
pub mod system_variables;
mod thd;
pub mod thd_manager;
pub mod uuid;

pub use command::EnumServerCommand;
pub use errors;
pub use psi_statement::*;
pub use security_ctx::SecurityContext;
pub use sql_command::Sqlcom;
pub use sql_error::{DiagnosticsArea, DiagnosticsStatus, OkStatus, Reported, Severity, SqlCondition};
pub use sql_mode::*;
pub use sys_str::{Str, SysStr};
pub use sys_vars::Value;
pub use system_variables::{GLOBAL, SystemVariables, find_sys_var};
pub use thd::*;

/// The names of the values of the enumerated variables, and of the bits of the sets.
pub mod sys_var_names {
    pub use crate::sys_vars_def::*;
}
pub use stack::{STACK_MIN_SIZE, stack_overrun, thread_stack_size};
pub use sys_vars_def::SQL_MODE_NAMES;
