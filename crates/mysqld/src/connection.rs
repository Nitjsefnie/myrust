// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_connect.cc, sql/conn_handler/connection_handler_manager.cc,
// sql/conn_handler/connection_handler_per_thread.cc, sql/mysqld.cc (signal_hand, close_connections).

//! From an accepted socket to a session with a thread of its own, and its end.

use crate::Server;
use crate::auth::acl_authenticate;
use crate::socket_connection::MysqldSocketListener;
use crate::sql_parse::do_command;
use crate::sys::wait_for_signal;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, SYSTEM_LEVEL, log_err, my_strerror, reopen_error_log};
use errors::*;
use protocol::mysql_com::*;
use protocol::viosocket::SocketVio;
use protocol::{CompressContext, CompressionAlgorithm, Net, NetErrorState, Protocol, Vio};
use session::status_vars::GLOBAL_STATUS;
use session::sys_vars_hooks::text_of;
use session::thd_manager::{CONNECTION_EVENTS_LOOP_ABORTED, THD_MANAGER};
use session::{EnumServerCommand, GLOBAL, KilledState, SecurityContext, Thd, ThdShared};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

static ABORT: OnceLock<Arc<UnixStream>> = OnceLock::new();

/// `kill_mysql`: the server stops, as after SIGTERM. For the statement SHUTDOWN.
pub fn kill_mysql() {
    CONNECTION_EVENTS_LOOP_ABORTED.store(true, Relaxed);
    sql::query_logger::use_files_only();
    if let Some(abort) = ABORT.get() {
        let _ = (&mut &**abort).write_all(b"x");
    }
}

/// `Connection_acceptor::connection_event_loop`, then `close_connections`. Returns when the last session has ended.
pub fn connection_event_loop(listener: MysqldSocketListener, server: &Arc<Server>) {
    let _ = ABORT.set(listener.abort_handle.clone());
    let signal_hand = || {
        loop {
            match wait_for_signal() {
                // SIGUSR2 is a restart, for which nothing starts the server again yet.
                (libc::SIGTERM | libc::SIGQUIT | libc::SIGUSR2, from_outside) => {
                    if from_outside {
                        let (version, comment) = (text_of(GLOBAL.version.get()), text_of(GLOBAL.version_comment.get()));
                        let user = "<via user signal>";
                        log_err!(SYSTEM_LEVEL, ER_SERVER_SHUTDOWN_INFO, user, &version, &comment);
                    }
                    kill_mysql();
                }
                // shortcut: SIGHUP should flush the tables and the privileges, too; they need a session to do it.
                (libc::SIGHUP | libc::SIGUSR1, _) => {
                    if let Err((name, e)) = reopen_error_log() {
                        log_err!(ERROR_LEVEL, ER_CANT_OPEN_ERROR_LOG, &name, ": ", &my_strerror(&e));
                    }
                    sql::sql_reload::reopen_query_logs(sql::sql_reload::REFRESH_LOG);
                }
                _ => {}
            }
        }
    };
    if let Err(e) = thread::Builder::new()
        .name("signal_hand".into())
        .spawn(move || psi::run_thread("thread/sql/signal_handler", signal_hand))
    {
        let errno = e.raw_os_error().unwrap_or(0);
        log_err!(ERROR_LEVEL, ER_CANT_CREATE_INTERRUPT_THREAD, errno, errno);
        return;
    }
    sql::sql_timer::start();
    thread::scope(|scope| {
        if listener.has_separate_admin_interface() {
            let admin = || {
                while let Some(vio) = listener.accept_admin() {
                    process_new_connection(vio, server);
                }
            };
            let admin = move || psi::run_thread("thread/sql/admin_interface", admin);
            if let Err(e) = thread::Builder::new()
                .name("con_admin".into())
                .spawn_scoped(scope, admin)
            {
                log_err!(ERROR_LEVEL, ER_CANT_CREATE_ADMIN_THREAD, e.raw_os_error().unwrap_or(0));
                return;
            }
        }
        while let Some(vio) = listener.accept() {
            process_new_connection(vio, server);
        }
    });
    log_err!(INFORMATION_LEVEL, ER_CONNECTIONS_SHUTDOWN_START);
    drop(listener);
    server.hooks.shut_down_plugins();
    log_err!(INFORMATION_LEVEL, ER_DEPART_WITH_GRACE, THD_MANAGER.get_thd_count());
    THD_MANAGER.all_thds().iter().for_each(|thd| thd.wind_up());
    server.hooks.end_background_sessions();
    // "Give threads time to die"
    let until = Instant::now() + Duration::from_secs(2);
    while THD_MANAGER.get_thd_count() > 0 && Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
    THD_MANAGER.all_thds().iter().for_each(|thd| thd.disconnect());
    THD_MANAGER.wait_till_no_thd();
    log_err!(INFORMATION_LEVEL, ER_CONNECTIONS_SHUTDOWN_END);
}

/// `check_and_incr_conn_count`: one more than `max_connections` may come in, which has to be an administrator, and all by the
/// admin interface.
pub(crate) fn check_and_incr_conn_count(is_admin_connection: bool) -> bool {
    let count = &GLOBAL_STATUS.connection_count;
    if count.get() > GLOBAL.max_connections.get() && !is_admin_connection {
        return false;
    }
    count.add(1);
    GLOBAL_STATUS.max_used_connections.raise_to(count.get());
    true
}

fn process_new_connection(vio: SocketVio, server: &Arc<Server>) {
    let thread_id = THD_MANAGER.get_new_thread_id();
    let shared = Arc::new(ThdShared::new(thread_id));
    let (peer, is_admin_connection) = (vio.peer_addr(), vio.is_admin_connection);
    shared.data().active_vio = Some(vio.shutdown_fn());
    shared.data().is_connected = Some(vio.is_connected_fn());
    let mut protocol = Protocol::new(Net::new(Some(Box::new(vio)), shared.clone()));
    let refuse = |protocol: &mut Protocol, code: u32, text: &[u8]| {
        let _ = protocol.net.send_error(code, text);
        THD_MANAGER.release_thread_id(thread_id);
    };
    if !check_and_incr_conn_count(is_admin_connection) {
        GLOBAL_STATUS.connection_errors_max_connection.add(1);
        return refuse(&mut protocol, ER_CON_COUNT_ERROR, &error!(ER_CON_COUNT_ERROR));
    }
    let own_server = server.clone();
    THD_MANAGER.add_thd(shared.clone());
    let own_shared = shared.clone();
    let pfs = psi::new_thread("thread/sql/one_connection", Some(thread_id.into()));
    let own_pfs = pfs.clone();
    let run = move || {
        psi::set_thread(own_pfs.clone());
        protocol.net.vio().iter().for_each(|vio| vio.set_thread_owner());
        // One statement that fails unforeseen ends its session, not the server.
        let done = catch_unwind(AssertUnwindSafe(|| {
            let mut thd = Thd::from_shared(own_shared.clone());
            thd.is_admin_connection = is_admin_connection;
            handle_connection(&mut thd, &mut protocol, peer, &own_server);
        }));
        if done.is_err() {
            GLOBAL_STATUS.aborted_threads.add(1);
        }
        drop(protocol);
        GLOBAL_STATUS.connection_count.sub(1);
        THD_MANAGER.release_thread_id(thread_id);
        THD_MANAGER.remove_thd(&own_shared);
        psi::set_thread(None);
        own_pfs.iter().for_each(|thread| thread.delete());
    };
    let builder = thread::Builder::new()
        .name("connection".into())
        .stack_size(session::thread_stack_size());
    match builder.spawn(run) {
        Ok(_) => THD_MANAGER.inc_thread_created(),
        Err(_) => {
            // The connection went with the closure: the client sees it closed.
            GLOBAL_STATUS.connection_errors_internal.add(1);
            GLOBAL_STATUS.connection_count.sub(1);
            THD_MANAGER.release_thread_id(thread_id);
            THD_MANAGER.remove_thd(&shared);
            pfs.iter().for_each(|thread| thread.delete());
        }
    }
}

type Peer = Option<std::io::Result<(String, u16)>>;

/// `handle_connection`. Profiles and `benchmarks/instructions.py` know the threads that serve a client by it.
#[inline(never)]
fn handle_connection(thd: &mut Thd, protocol: &mut Protocol, peer: Peer, server: &Server) {
    thd.variables.pseudo_thread_id = thd.shared.thread_id;
    if thd_prepare_connection(thd, protocol, peer, server) {
        while protocol.net.error == NetErrorState::Unset
            && protocol.connection_alive()
            && thd.shared.killed() != KilledState::KillConnection
        {
            if do_command(thd, protocol, server) {
                break;
            }
        }
        server.dispatcher.cleanup(thd);
    }
    // end_connection
    if thd.shared.killed() != KilledState::NotKilled || protocol.net.error != NetErrorState::Unset {
        GLOBAL_STATUS.aborted_threads.add(1);
    }
    thd.shared.data().active_vio = None;
    thd.shared.data().is_connected = None;
    protocol.net.end();
}

/// `login_connection`, `prepare_new_connection_state`: `false` when the client may not come in.
fn thd_prepare_connection(thd: &mut Thd, protocol: &mut Protocol, peer: Peer, server: &Server) -> bool {
    let timeout = GLOBAL.connect_timeout.get();
    protocol.net.timeout_on_full_packet = true;
    protocol.net.set_read_timeout(timeout);
    protocol.net.set_write_timeout(timeout);
    let compress = check_connection(thd, protocol, peer, server);
    protocol.send_statement_status(thd);
    let Ok(compress) = compress else { return false };
    protocol.net.timeout_on_full_packet = false;
    protocol.net.set_write_timeout(thd.variables.net_write_timeout);
    thd.shared.data().compression = compress.as_ref().map(|c| (c.algorithm.name(), c.level));
    protocol.net.set_compress(compress);
    thd.client_capabilities = protocol.get_client_capabilities();
    set_protocol_dependent_variables(thd, protocol);
    thd.leave_stage();
    thd.shared.set_command(EnumServerCommand::Sleep);
    true
}

/// `check_connection`: who the client is by its address, then by its password.
fn check_connection(
    thd: &mut Thd,
    protocol: &mut Protocol,
    peer: Peer,
    server: &Server,
) -> Result<Option<CompressContext>, session::Reported> {
    thd.security_ctx = SecurityContext::nobody();
    match peer {
        None => thd.security_ctx.host = b"localhost".to_vec(),
        Some(Err(_)) => {
            GLOBAL_STATUS.connection_errors_peer_addr.add(1);
            return Err(thd.my_error(ER_BAD_HOST_ERROR, &[]));
        }
        Some(Ok((ip, port))) => {
            // `ip_to_hostname` knows the loopback; asking the name service for others is not ported yet.
            if !GLOBAL.skip_name_resolve.get() && (ip == "127.0.0.1" || ip == "::1") {
                thd.security_ctx.host = b"localhost".to_vec();
            }
            thd.security_ctx.ip = ip.into_bytes();
            thd.shared.data().peer_port = port;
        }
    }
    acl_authenticate(thd, protocol, server, None)
}

/// The status variables that tell of the connection: `show_net_compression` and its like
pub(crate) fn register_status_readers() {
    use session::Value;
    use session::status_vars::register_status;
    register_status("Compression", |thd| {
        Value::Bool(thd.shared.data().compression.is_some())
    });
    register_status("Compression_algorithm", |thd| {
        Value::Str(session::Str::Static(
            thd.shared.data().compression.map_or("", |(name, _)| name),
        ))
    });
    register_status("Compression_level", |thd| {
        Value::Uint(thd.shared.data().compression.map_or(0, |(_, level)| level.into()))
    });
}

/// `set_protocol_dependent_variables`
pub(crate) fn set_protocol_dependent_variables(thd: &mut Thd, protocol: &Protocol) {
    if protocol.has_client_capability(CLIENT_INTERACTIVE) {
        thd.variables.wait_timeout = thd.variables.interactive_timeout;
    }
    if protocol.has_client_capability(CLIENT_IGNORE_SPACE) {
        thd.variables.sql_mode |= session::MODE_IGNORE_SPACE;
    }
}

/// The compression that both sides know, as `parse_client_handshake_packet` picks it.
pub(crate) fn default_zlib() -> CompressContext {
    CompressContext {
        algorithm: CompressionAlgorithm::Zlib,
        level: 6,
    }
}

#[test]
fn the_status_tells_of_the_compression() {
    register_status_readers();
    let mut thd = Thd::new(1);
    let mut values = |compression| {
        thd.shared.data().compression = compression;
        let rows = session::status_vars::show_status(&mut thd, None).into_iter();
        let rows = rows.filter(|(name, _)| name.starts_with("Compression"));
        rows.map(|(_, value)| format!("{value:?}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    // As MySQL: ON zlib 6, and OFF, an empty text and 0.
    let on = values(Some(("zlib", 6)));
    assert!(on.contains("Bool(true)") && on.contains("Uint(6)"), "{on}");
    let off = values(None);
    assert!(off.contains("Bool(false)") && off.contains("Uint(0)"), "{off}");
}
