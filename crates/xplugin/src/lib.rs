// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/xpl_plugin.cc, plugin/x/src/module_mysqlx.cc.

//! The plugin `mysqlx`: a second protocol beside the classic one, with messages of Protocol Buffers, on a port and a Unix socket of its own.
//!
//! A frame is its length, its kind and a message. [`client`] reads one after the other; until the client has logged in it answers itself,
//! then [`session`] does. A message becomes a statement, which the server runs as any other ([`SessionService`]), and whose result comes
//! back in calls (`protocol::CommandCallbacks`) that [`streaming_command_delegate`] writes as messages.
//!
//! The program calls [`prepare`] when plugins start, [`start`] when the server is ready, [`shut_down`] when it stops
//! and [`stop`] once the sessions have been told.

mod admin_cmd_arguments;
mod admin_cmd_handler;
mod auth;
mod capabilities;
mod client;
mod command_delegate;
mod crud_cmd_handler;
mod document_id;
mod encoder;
mod expect;
mod expr_generator;
mod getter_any;
mod listener;
mod messages;
mod mysql_function_names;
mod notices;
mod prepare_command_handler;
mod protobuf;
mod query_string_builder;
mod server;
mod session;
mod sql_data_context;
mod sql_statement_builder;
mod statement_builder;
mod status_variables;
mod streaming_command_delegate;
mod system_variables;
mod xpl_error;

pub use notices::{NoticeType, publish};
pub use server::{reset, shut_down, start, stop};

use ::session::{EnumServerCommand, Thd};
use protocol::{ComData, CommandCallbacks};

/// What the server does for a plugin that has sessions: `srv_session_…` and `command_service_run_command`.
pub trait SessionService: Send + Sync {
    /// `srv_session_open`: a session without an account. The error is its number and text.
    fn open(&self, client_port: u16) -> Result<Thd, (u32, Vec<u8>)>;

    /// `command_service_run_command`: gives the callbacks back. `true`: the session has to end.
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

/// The variables, and the sockets. The options are read, and no session exists.
pub fn prepare() {
    system_variables::initialize();
    status_variables::register();
    auth::initialize();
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
