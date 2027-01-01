// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/variables/system_variables.cc.

//! The variables `mysqlx_…`, which `session` defines: what setting one of them does.

use crate::status_variables::client_of;
use session::set_var::{SetVar, VarType};
use session::sys_vars_hooks::register_update;
use session::{GLOBAL, Reported, Str, Thd};
use std::sync::atomic::Ordering::Relaxed;

/// `update_thd_system_variable`: the client that sets a timeout gets it at once, in whatever scope.
fn update_timeout(thd: &mut Thd, set: &SetVar, _: VarType) -> Result<(), Reported> {
    if let Some(client) = client_of(thd) {
        let timeout = match set.var.name {
            "mysqlx_wait_timeout" => &client.wait_timeout,
            "mysqlx_read_timeout" => &client.read_timeout,
            _ => &client.write_timeout,
        };
        timeout.store(set.save.as_u64() as u32, Relaxed);
    }
    Ok(())
}

/// `Plugin_system_variables::initialize`
pub fn initialize() {
    register_update("mysqlx_timeout", update_timeout);
    if GLOBAL.mysqlx_socket.get().is_none() {
        let socket = std::env::var("MYSQLX_UNIX_PORT").unwrap_or("/tmp/mysqlx.sock".into());
        GLOBAL.mysqlx_socket.set(Some(Str::Shared(socket.into_bytes().into())));
    }
}
