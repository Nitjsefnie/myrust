// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/server/server.cc, plugin/x/src/module_mysqlx.cc, plugin/x/src/ngs/server_client_timeout.cc,
// plugin/x/src/ngs/scheduler.cc.

//! The server of the X protocol: who accepts clients, all clients, and the end of both.
//!
//! Each client has a thread of its own, as every session has. MySQL keeps some threads for the next ones; the status variables show as many
//! as it would have.

use crate::client::{Client, ClientShared, SessionShared, State};
use crate::document_id::DocumentIdGenerator;
use crate::listener::{Listeners, show_startup_log};
use crate::status_variables::{self, GLOBALS};
use crate::xpl_error::*;
use crate::{SessionService, log_plugin};
use error_log::{ERROR_LEVEL, WARNING_LEVEL};
use errors::*;
use parking_lot::{Mutex, MutexGuard, RwLock};
use protocol::Vio;
use protocol::viosocket::{SocketVio, poll_readable};
use session::GLOBAL;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const PROPERTY_NOT_CONFIGURED: &str = "UNDEFINED";

/// `Server_properties`; `None` is not configured.
#[derive(Clone, Debug, Default)]
pub struct Properties {
    pub tcp_bind_address: Option<String>,
    pub tcp_port: Option<String>,
    pub unix_socket: Option<String>,
}

pub struct Server {
    pub service: OnceLock<Box<dyn SessionService>>,
    clients: RwLock<Vec<Arc<ClientShared>>>,
    last_client_id: AtomicU64,
    properties: Mutex<Properties>,
    pub document_ids: RwLock<DocumentIdGenerator>,
    is_running: AtomicBool,
    /// Until it starts
    listeners: Mutex<Option<Listeners>>,
    acceptor: Mutex<Option<(JoinHandle<()>, UnixStream)>>,
    /// The most threads that were needed at once, and when they last were
    workers: Mutex<(i64, Instant)>,
}

static INSTANCE: RwLock<Option<Arc<Server>>> = RwLock::new(None);

/// `get_instance_server`
pub fn instance() -> Option<Arc<Server>> {
    INSTANCE.read().clone()
}

/// `Module_mysqlx::initialize`: opens the sockets; nobody is served yet.
pub fn prepare() {
    let mut properties = Properties::default();
    let listeners = Listeners::prepare(&mut properties);
    let server = Server {
        service: OnceLock::new(),
        clients: RwLock::default(),
        last_client_id: AtomicU64::new(0),
        properties: Mutex::new(properties),
        document_ids: RwLock::default(),
        is_running: AtomicBool::new(false),
        listeners: Mutex::new(listeners),
        acceptor: Mutex::new(None),
        workers: Mutex::new((0, Instant::now())),
    };
    *INSTANCE.write() = Some(Arc::new(server));
}

/// `start_tasks`: the server is ready.
pub fn start(service: Box<dyn SessionService>) {
    let Some(server) = instance() else { return };
    let _ = server.service.set(service);
    let Some(listeners) = server.listeners.lock().take() else {
        return;
    };
    let started = UnixStream::pair().and_then(|(stop, stopper)| {
        server.is_running.store(true, Relaxed);
        let own = server.clone();
        let accept = move || {
            psi::run_thread("thread/mysqlx/acceptor_network", || {
                own.accept_clients(&listeners, &stop)
            });
        };
        let thread = thread::Builder::new().name("xpl_accept".into()).spawn(accept)?;
        *server.acceptor.lock() = Some((thread, stopper));
        Ok(())
    });
    if let Err(e) = started {
        server.is_running.store(false, Relaxed);
        log_plugin!(ERROR_LEVEL, ER_XPLUGIN_STARTUP_FAILED, &e.to_string());
    }
}

/// `gracefull_shutdown`: nobody comes any more, and those that are there are told once their statement ends.
pub fn shut_down() {
    let Some(server) = instance() else { return };
    server.is_running.store(false, Relaxed);
    server.listeners.lock().take();
    if let Some((thread, mut stopper)) = server.acceptor.lock().take() {
        let _ = stopper.write_all(b"x");
        let _ = thread.join();
    }
    for client in server.clients() {
        client.on_server_shutdown();
    }
}

/// `stop`, `wait_for_clients_closure`
pub fn stop() {
    let Some(server) = INSTANCE.write().take() else { return };
    for _ in 0..50 {
        if server.clients.read().is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let left = server.clients.read().len() as u32;
    log_plugin!(ERROR_LEVEL, ER_XPLUGIN_DETECTED_HANGING_CLIENTS, left);
}

/// `Module_mysqlx::reset`: counts from 0 again, if no client is there.
pub fn reset() -> bool {
    let Some(server) = instance() else { return false };
    let clients = server.clients.write();
    if !clients.is_empty() {
        return false;
    }
    *server.document_ids.write() = DocumentIdGenerator::default();
    server.last_client_id.store(0, Relaxed);
    status_variables::reset();
    true
}

impl Server {
    pub fn is_running(&self) -> bool {
        self.is_running.load(Relaxed)
    }

    pub fn service(&self) -> &dyn SessionService {
        &**self
            .service
            .get()
            .expect("the server has started before a client comes")
    }

    pub fn properties(&self) -> MutexGuard<'_, Properties> {
        self.properties.lock()
    }

    pub fn clients(&self) -> Vec<Arc<ClientShared>> {
        self.clients.read().clone()
    }

    pub fn find_client(&self, is_it: impl Fn(&ClientShared) -> bool) -> Option<Arc<ClientShared>> {
        self.clients.read().iter().find(|client| is_it(client)).cloned()
    }

    /// `m_worker_thread_count`: those that serve, or that would wait for the next client.
    pub fn worker_threads(&self) -> i64 {
        let active = GLOBALS.active_worker_thread_count.load();
        let (most, when) = *self.workers.lock();
        let timeout = GLOBAL.mysqlx_idle_worker_thread_timeout.get();
        let waiting = if when.elapsed().as_secs() < timeout.into() {
            most
        } else {
            0
        };
        active.max(waiting).max(GLOBAL.mysqlx_min_worker_threads.get().into())
    }

    /// How many threads there are changes when a client comes or goes.
    fn note_workers(&self, change: i64) {
        let before = self.worker_threads();
        GLOBALS.active_worker_thread_count.add(change);
        let active = GLOBALS.active_worker_thread_count.load();
        *self.workers.lock() = (before.max(active), Instant::now());
    }

    /// `Socket_acceptors_task`, and the timer that ends a login that takes too long
    fn accept_clients(self: &Arc<Server>, listeners: &Listeners, stop: &UnixStream) {
        show_startup_log(&self.properties());
        let mut fds = vec![stop.as_raw_fd()];
        fds.extend(listeners.sockets.iter().map(AsRawFd::as_raw_fd));
        let mut errors: u32 = 0;
        while self.is_running() {
            let ready = poll_readable(&fds, self.end_slow_logins()).unwrap_or_default();
            for i in ready {
                // The first one is the end.
                let Some(listener) = i.checked_sub(1).and_then(|i| listeners.sockets.get(i)) else {
                    return;
                };
                match listener.accept() {
                    Ok(vio) => self.on_accept(vio),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        GLOBALS.connection_errors_count.add(1);
                        GLOBALS.connection_accept_errors_count.add(1);
                        if errors & 255 == 0 {
                            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_ACCEPT_CLIENT);
                        }
                        errors = errors.wrapping_add(1);
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    }

    /// `timeout_for_clients_validation`: when the next login is too slow.
    fn end_slow_logins(&self) -> Option<Duration> {
        let timeout = Duration::from_secs(GLOBAL.mysqlx_connect_timeout.get().into());
        let mut next = None;
        for client in self.clients() {
            if !matches!(
                client.state(),
                State::Invalid | State::Accepted | State::AuthenticatingFirst
            ) {
                continue;
            }
            let left = timeout.saturating_sub(client.accept_time.elapsed());
            if left.is_zero() {
                client.on_auth_timeout();
                continue;
            }
            next = Some(next.map_or(left, |next: Duration| next.min(left)));
        }
        // A variable that changed is seen after a second.
        Some(next.map_or(Duration::from_secs(1), |next| next.min(Duration::from_secs(1))))
    }

    fn on_accept(self: &Arc<Server>, vio: SocketVio) {
        let peer = match vio.peer_addr() {
            None => None,
            Some(Ok(peer)) => Some(peer),
            // It has left.
            Some(Err(_)) => return,
        };
        let id = self.last_client_id.fetch_add(1, Relaxed) + 1;
        let shared = Arc::new(ClientShared::new(id, &vio));
        {
            let mut clients = self.clients.write();
            if clients.len() as i64 >= i64::from(GLOBAL.mysqlx_max_connections.get()) {
                log_plugin!(WARNING_LEVEL, ER_XPLUGIN_UNABLE_TO_ACCEPT_CONNECTION);
                GLOBALS.rejected_connections_count.add(1);
                return;
            }
            clients.push(shared.clone());
        }
        GLOBALS.accepted_connections_count.add(1);
        let server = self.clone();
        let own = shared.clone();
        let run = move || {
            server.note_workers(1);
            let client = Client::new(server.clone(), own.clone(), Box::new(vio), peer);
            // One client that fails unforeseen ends its session, not the server.
            if catch_unwind(AssertUnwindSafe(|| client.run())).is_err() {
                let id = own.id.to_string();
                log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FORCE_STOP_CLIENT, &id, "panic");
                server.on_client_closed(&own);
                own.close_vio();
            }
            server.note_workers(-1);
        };
        let thread = thread::Builder::new()
            .name("xpl_worker".into())
            .stack_size(GLOBAL.thread_stack.get() as usize);
        if thread.spawn(run).is_err() {
            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_SCHEDULE_CLIENT);
            self.clients.write().retain(|client| !Arc::ptr_eq(client, &shared));
        }
    }

    pub fn on_client_closed(&self, client: &Arc<ClientShared>) {
        let mut clients = self.clients.write();
        let before = clients.len();
        clients.retain(|other| !Arc::ptr_eq(other, client));
        if clients.len() < before {
            GLOBALS.closed_connections_count.add(1);
        }
    }

    /// `kill_client`. `kill`: lets the asking session kill the one of a number.
    pub fn kill_client(&self, id: u64, own_id: u64, kill: impl FnOnce(u32) -> Result) -> Result {
        let found = self
            .find_client(|client| client.id == id)
            .filter(|client| client.state() != State::Closed);
        let Some(client) = found else {
            let text = format!("Unknown MySQLx client id {id}");
            return Err(ErrorCode::new(ER_NO_SUCH_THREAD, text));
        };
        if id == own_id {
            client.kill();
            return Ok(());
        }
        if let Some(session) = client.session() {
            kill(session.thd.thread_id)?;
            if client
                .session()
                .is_some_and(|session| SessionShared::is_killed(&session))
            {
                client.kill();
                return Ok(());
            }
        }
        let text = format!("Cannot kill client {id}");
        Err(ErrorCode::new(ER_KILL_DENIED_ERROR, text))
    }
}
