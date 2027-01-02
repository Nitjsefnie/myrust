// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (mysqld_main, init_server_components, close_connections, clean_up).

//! What the crates above do while the server starts and stops. The functions stand in the order in which they are called.

use crate::Server;
use crate::sql_initialize::SystemScript;
use error_log::Logged;
use std::sync::Arc;

/// Every function has a body that does nothing, so that each can be written when its time comes. `Err(Logged)` ends the
/// start: the reason is in the log then.
pub trait ServerHooks: Send + Sync {
    /// The storage engines and the data dictionary. The options are read, the data directory is there and is the current
    /// directory, the error log is open, `server_uuid` is known, no session exists.
    ///
    /// With `initialize` the data directory is empty: make InnoDB's files, the dictionary (`dd::init(DD_INITIALIZE)`,
    /// `DD_INITIALIZE_SYSTEM_VIEWS`) and the tables of the performance schema. Otherwise start on what is there: recovery,
    /// `dd::init(DD_RESTART_OR_UPGRADE)`, the upgrade of the system schemas, what `ha_init`, `tc_log->open`,
    /// `dd::reset_tables_and_tablespaces` and `ha_post_recover` do.
    fn init_server_components(&self, initialize: bool) -> Result<(), Logged> {
        let _ = initialize;
        Ok(())
    }

    /// The accounts and the rest that is read from tables in `mysql`: `acl_init`, `grant_init`, `my_tz_full_init`,
    /// `servers_init`, `udf_read_functions_table`, `Events::init`. With `no_acl` (`--skip-grant-tables`, `--initialize`)
    /// no accounts are read, and everybody may do everything.
    fn init_grant_tables(&self, no_acl: bool) -> Result<(), Logged> {
        let _ = no_acl;
        Ok(())
    }

    /// For `--initialize`, whose statements the `Dispatcher` gets one by one: the text of a script of MySQL's `scripts/`.
    /// Its lines end with `\n`. A statement may be a comment alone: such a one of a bootstrap session
    /// (`thd.is_bootstrap_system_thread()`) is no error `ER_EMPTY_QUERY`.
    fn script(&self, script: SystemScript) -> &'static [u8] {
        let _ = script;
        b""
    }

    /// The end of `--initialize`: `dd::init(DD_INITIALIZE_NON_DD_BASED_SYSTEM_VIEWS)`.
    fn init_system_views(&self) -> Result<(), Logged> {
        Ok(())
    }

    /// The server is ready: plugins that have clients of their own let them in.
    fn start_plugins(&self, server: &Arc<Server>) {
        let _ = server;
    }

    /// The server stops, and no session has been told yet: no more clients of plugins.
    fn shut_down_plugins(&self) {}

    /// The server stops, and the clients have been told: `end_slave`, `Events::stop`.
    fn end_background_sessions(&self) {}

    /// All sessions have ended: `ha_pre_dd_shutdown`, `dd::shutdown`, `ha_binlog_end`, closing the binary log.
    fn clean_up(&self) {}

    /// `plugin_deinitialize` of one built-in plugin, after the line that tells of it: a storage engine closes its files here.
    /// Not called when it was `--initialize`, which `clean_up` ends.
    fn plugin_deinitialize(&self, plugin: &'static str) {
        let _ = plugin;
    }
}
