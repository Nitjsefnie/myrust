// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/srv_session.cc, sql/command_service.cc.

//! Sessions of a plugin: they have no connection, and the plugin gets the results of each command as calls.

use crate::Server;
use crate::auth::thd_init_client_charset;
use crate::connection::check_and_incr_conn_count;
use crate::sql_parse::dispatch_command;
use errors::{ER_CON_COUNT_ERROR, error};
use protocol::{ComData, CommandCallbacks, Net, Protocol};
use session::charset::{CollationId, UTF8MB4_0900_AI_CI};
use session::status_vars::GLOBAL_STATUS;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, SecurityContext, Thd, ThdShared};
use sql::query_logger::general_log_write;
use std::sync::Arc;

/// `srv_session_open`: a session of nobody. The error is its number and text.
pub fn open(client_port: u16) -> Result<Thd, (u32, Vec<u8>)> {
    if !check_and_incr_conn_count(false) {
        return Err((ER_CON_COUNT_ERROR, error!(ER_CON_COUNT_ERROR)));
    }
    let thread_id = THD_MANAGER.get_new_thread_id();
    let shared = Arc::new(ThdShared::new(thread_id));
    shared.data().peer_port = client_port;
    shared.data().is_srv_session = true;
    shared.set_command(EnumServerCommand::Sleep);
    THD_MANAGER.add_thd(shared.clone());
    let mut thd = Thd::from_shared(shared);
    thd.security_ctx = SecurityContext::nobody();
    thd.is_classic_protocol = false;
    thd.variables.pseudo_thread_id = thread_id;
    general_log_write(&mut thd, EnumServerCommand::Connect, b"");
    Ok(thd)
}

/// `Srv_session::execute_command`. What the client sends is in `utf8mb4`, and what it gets, whatever the last command has set. `true`: the
/// session has to end.
pub fn execute_command(
    server: &Server,
    thd: &mut Thd,
    command: EnumServerCommand,
    data: ComData<'_>,
    callbacks: Box<dyn CommandCallbacks>,
) -> (bool, Box<dyn CommandCallbacks>) {
    const CLIENT_CS: CollationId = UTF8MB4_0900_AI_CI;
    thd.is_fatal_error = false;
    thd.da().reset_status();
    if thd.variables.character_set_results != CLIENT_CS && thd_init_client_charset(thd, CLIENT_CS.0).is_err() {
        return (true, callbacks);
    }
    let net = Net::new(None, thd.shared.clone());
    let mut protocol = Protocol::with_callbacks(net, callbacks);
    thd.client_capabilities = protocol.get_client_capabilities();
    if command != EnumServerCommand::Query {
        thd.reset_for_next_command();
    }
    let end = dispatch_command(thd, &mut protocol, server, command, data);
    (end, protocol.into_callbacks().expect("the protocol was made with them"))
}

/// `srv_session_close`
pub fn close(server: &Server, mut thd: Thd) {
    general_log_write(&mut thd, EnumServerCommand::Quit, b"");
    server.dispatcher.cleanup(&mut thd);
    GLOBAL_STATUS.connection_count.sub(1);
    THD_MANAGER.release_thread_id(thd.shared.thread_id);
    THD_MANAGER.remove_thd(&thd.shared);
    error_log::set_thread_id(0);
}
