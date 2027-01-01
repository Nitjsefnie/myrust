// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/variables/status_variables.cc, plugin/x/src/ngs/common_status_variables.h,
// plugin/x/src/protocol_monitor.cc.

//! The status variables `Mysqlx_…`. In a session of the X protocol those of the first list are the session's own, in whatever scope they are
//! asked for; everywhere else they are the sums since the start.

use crate::client::{ClientShared, CompressionAlgorithm};
use crate::server::{PROPERTY_NOT_CONFIGURED, instance};
use protocol::VioType;
use session::status_vars::register_status;
use session::{Str, Thd, Value};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

/// `Common_status_variables::Variable`
#[derive(Debug, Default)]
pub struct Variable(AtomicI64);

impl Variable {
    pub fn add(&self, n: i64) {
        self.0.fetch_add(n, Relaxed);
    }
    pub fn load(&self) -> i64 {
        self.0.load(Relaxed)
    }
}

macro_rules! counters {
    (common { $($common:ident: $common_name:literal,)* } global { $($global:ident: $global_name:literal,)* }) => {
        /// `Common_status_variables`: of a session, and of all
        #[derive(Debug, Default)]
        pub struct CommonStatusVariables {
            $(pub $common: Variable,)*
        }

        /// `Global_status_variables`
        #[derive(Debug)]
        pub struct GlobalStatusVariables {
            pub common: CommonStatusVariables,
            $(pub $global: Variable,)*
        }

        pub static GLOBALS: GlobalStatusVariables = GlobalStatusVariables {
            common: CommonStatusVariables { $($common: Variable(AtomicI64::new(0)),)* },
            $($global: Variable(AtomicI64::new(0)),)*
        };

        /// `Global_status_variables::initialize`: everything from 0 again.
        pub fn reset() {
            $(GLOBALS.common.$common.0.store(0, Relaxed);)*
            $(GLOBALS.$global.0.store(0, Relaxed);)*
        }

        fn register_counters() {
            $(register_status(concat!("Mysqlx_", $common_name), |thd| {
                let own = client_of(thd).map(|client| client.session().map(|session| session.status.$common.load()));
                Value::Int(match own {
                    Some(Some(own)) => own,
                    _ => GLOBALS.common.$common.load(),
                })
            });)*
            $(register_status(concat!("Mysqlx_", $global_name), |_| Value::Int(GLOBALS.$global.load()));)*
        }
    };
}

counters! {
    common {
        stmt_execute_sql: "stmt_execute_sql",
        stmt_execute_xplugin: "stmt_execute_xplugin",
        stmt_execute_mysqlx: "stmt_execute_mysqlx",
        crud_update: "crud_update",
        crud_delete: "crud_delete",
        crud_find: "crud_find",
        crud_insert: "crud_insert",
        crud_create_view: "crud_create_view",
        crud_modify_view: "crud_modify_view",
        crud_drop_view: "crud_drop_view",
        prep_prepare: "prep_prepare",
        prep_execute: "prep_execute",
        prep_deallocate: "prep_deallocate",
        cursor_open: "cursor_open",
        cursor_close: "cursor_close",
        cursor_fetch: "cursor_fetch",
        expect_open: "expect_open",
        expect_close: "expect_close",
        stmt_create_collection: "stmt_create_collection",
        stmt_create_collection_index: "stmt_create_collection_index",
        stmt_drop_collection: "stmt_drop_collection",
        stmt_ensure_collection: "stmt_ensure_collection",
        stmt_modify_collection_options: "stmt_modify_collection_options",
        stmt_get_collection_options: "stmt_get_collection_options",
        stmt_drop_collection_index: "stmt_drop_collection_index",
        stmt_list_objects: "stmt_list_objects",
        stmt_enable_notices: "stmt_enable_notices",
        stmt_disable_notices: "stmt_disable_notices",
        stmt_list_notices: "stmt_list_notices",
        stmt_list_clients: "stmt_list_clients",
        stmt_kill_client: "stmt_kill_client",
        stmt_ping: "stmt_ping",
        bytes_sent: "bytes_sent",
        bytes_received: "bytes_received",
        bytes_sent_compressed_payload: "bytes_sent_compressed_payload",
        bytes_sent_uncompressed_frame: "bytes_sent_uncompressed_frame",
        bytes_received_compressed_payload: "bytes_received_compressed_payload",
        bytes_received_uncompressed_frame: "bytes_received_uncompressed_frame",
        errors_sent: "errors_sent",
        rows_sent: "rows_sent",
        messages_sent: "messages_sent",
        notice_warning_sent: "notice_warning_sent",
        notice_other_sent: "notice_other_sent",
        notice_global_sent: "notice_global_sent",
        errors_unknown_message_type: "errors_unknown_message_type",
    }
    global {
        sessions_count: "sessions",
        closed_sessions_count: "sessions_closed",
        sessions_fatal_errors_count: "sessions_fatal_error",
        init_errors_count: "init_error",
        accepted_sessions_count: "sessions_accepted",
        rejected_sessions_count: "sessions_rejected",
        killed_sessions_count: "sessions_killed",
        closed_connections_count: "connections_closed",
        accepted_connections_count: "connections_accepted",
        rejected_connections_count: "connections_rejected",
        connection_accept_errors_count: "connection_accept_errors",
        connection_errors_count: "connection_errors",
        active_worker_thread_count: "worker_threads_active",
        aborted_clients: "aborted_clients",
        notified_by_group_replication: "notified_by_group_replication",
    }
}

/// `Server::get_client`: the client whose session asks
pub fn client_of(thd: &Thd) -> Option<Arc<ClientShared>> {
    instance()?.find_client(|client| {
        client
            .session()
            .is_some_and(|session| Arc::ptr_eq(&session.thd, &thd.shared))
    })
}

fn text(value: impl Into<Vec<u8>>) -> Value {
    Value::Str(Str::Shared(value.into().into()))
}

pub fn register() {
    register_counters();
    register_status("Mysqlx_worker_threads", |_| {
        Value::Int(instance().map_or(0, |server| server.worker_threads()))
    });
    // `SHOW_UNDEF` of who is no client of this protocol reads as an empty text.
    register_status("Mysqlx_compression_algorithm", |thd| {
        text(match client_of(thd).map(|client| client.compression().0) {
            Some(CompressionAlgorithm::Deflate) => "DEFLATE_STREAM",
            Some(CompressionAlgorithm::Lz4) => "LZ4_MESSAGE",
            Some(CompressionAlgorithm::Zstd) => "ZSTD_STREAM",
            Some(CompressionAlgorithm::None) | None => "",
        })
    });
    register_status("Mysqlx_compression_level", |thd| {
        text(match client_of(thd).map(|client| client.compression()) {
            Some((algorithm, level)) if algorithm != CompressionAlgorithm::None => level.to_string(),
            _ => String::new(),
        })
    });
    register_status("Mysqlx_ssl_active", |thd| match client_of(thd) {
        Some(client) => text(match client.vio_type() == VioType::Ssl {
            true => "ON",
            false => "OFF",
        }),
        None => text(""),
    });
    for name in ["Mysqlx_ssl_verify_depth", "Mysqlx_ssl_verify_mode"] {
        register_status(name, |thd| match client_of(thd) {
            Some(_) => Value::Int(0),
            None => text(""),
        });
    }
    for name in [
        "Mysqlx_ssl_cipher_list",
        "Mysqlx_ssl_cipher",
        "Mysqlx_ssl_version",
        "Mysqlx_ssl_server_not_after",
        "Mysqlx_ssl_server_not_before",
        "Mysqlx_ssl_ctx_verify_depth",
        "Mysqlx_ssl_ctx_verify_mode",
    ] {
        register_status(name, |_| text(""));
    }
    register_status("Mysqlx_socket", |_| property(|p| &p.unix_socket));
    register_status("Mysqlx_port", |_| property(|p| &p.tcp_port));
    register_status("Mysqlx_address", |_| property(|p| &p.tcp_bind_address));
}

/// `get_property`
fn property(of: fn(&crate::server::Properties) -> &Option<String>) -> Value {
    let Some(server) = instance() else { return text("") };
    let properties = server.properties();
    text(of(&properties).clone().unwrap_or(PROPERTY_NOT_CONFIGURED.into()))
}
