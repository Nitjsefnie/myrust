// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/xpl_plugin.cc, plugin/x/src/module_mysqlx.cc.

//! The plugin `mysqlx`: a second protocol, on a port and a Unix socket of its own.
//!
//! [`client`] reads the messages and does the login, [`session`] runs them: the server runs a statement ([`SessionService`]) and
//! [`streaming_command_delegate`] writes its result as messages.

mod admin_cmd_arguments;
mod admin_cmd_collection_handler;
mod admin_cmd_handler;
mod admin_cmd_index;
mod auth;
mod capabilities;
mod client;
mod command_delegate;
mod compression;
mod crud_cmd_handler;
mod document_id;
mod encoder;
mod expect;
mod expr_generator;
mod getter_any;
mod global_status_reset;
mod listener;
mod messages;
mod meta_schema_validator;
mod mysql_function_names;
mod notices;
mod prepare_command_handler;
mod protobuf;
mod query_string_builder;
mod scheduler;
mod server;
mod session;
mod sql_commands;
mod sql_data_context;
mod sql_statement_builder;
mod ssl_context;
mod statement_builder;
mod status_variables;
mod streaming_command_delegate;
mod system_variables;
mod udf;
mod xpl_error;
mod xpl_regex;

pub use global_status_reset::COMPONENT;
pub use notices::{NoticeType, publish};
pub use server::{reset, shut_down, start, stop};

use ::session::{EnumServerCommand, Thd};
use protocol::{ComData, CommandCallbacks};

/// What the server does for a plugin that has sessions.
pub trait SessionService: Send + Sync {
    /// `srv_session_open`: without an account.
    fn open(&self, client_port: u16) -> Result<Thd, (u32, Vec<u8>)>;

    /// `command_service_run_command`. `true`: the session has to end.
    fn run_command(
        &self,
        thd: &mut Thd,
        command: EnumServerCommand,
        data: ComData<'_>,
        callbacks: Box<dyn CommandCallbacks>,
    ) -> (bool, Box<dyn CommandCallbacks>);

    /// `srv_session_close`
    fn close(&self, thd: Thd);
}

/// When plugins start: the options are read, no session exists.
pub fn prepare() {
    system_variables::initialize();
    status_variables::register();
    auth::initialize();
    udf::register();
    server::prepare();
}

/// `LogPluginErr`
macro_rules! log_plugin {
    ($level:expr, $code:expr $(, $arg:expr)* $(,)?) => {{
        let text = ::errors::error!($code $(, $arg)*);
        let text = [b"Plugin mysqlx reported: '", &text[..], b"'"].concat();
        ::error_log::log_text($level, $code, "Server", text)
    }};
}
pub(crate) use log_plugin;
