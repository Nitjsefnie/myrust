// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/conn_handler/socket_connection.cc, sql/mysqld.cc (network_init, check_bind_address_has_valid_value),
// sql/net_ns.cc, vio/viosocket.cc.

//! The sockets that the server listens on, and `Vio` on a socket.

use crate::sys;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use protocol::{Vio, VioType};
use session::GLOBAL;
use session::mysqld_options::OPT;
use session::status_vars::GLOBAL_STATUS;
use session::sys_vars_hooks::text_of;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::time::Duration;

const MAX_ACCEPT_RETRY: u32 = 10;
const MYSQL_ADMIN_PORT: u32 = 33062;

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// `Bind_address_info`
struct BindAddress {
    address: String,
    /// Empty: the one the server was started in.
    network_namespace: String,
}

fn check_address_is_wildcard(address: &str) -> bool {
    // The C++ compares as many characters as the address has.
    ["*", "::", "0.0.0.0"].iter().any(|w| w.starts_with(address))
}

/// `parse_address_string`: `ADDRESS` or `ADDRESS/NAMESPACE`.
fn parse_address_string(text: &str) -> Option<BindAddress> {
    let (address, namespace) = text.split_once('/').unwrap_or((text, "-"));
    if address.is_empty() || namespace.is_empty() {
        return None;
    }
    let namespace = if text.contains('/') { namespace } else { "" };
    if !namespace.is_empty() && check_address_is_wildcard(address) {
        log_err!(ERROR_LEVEL, ER_NETWORK_NAMESPACE_NOT_ALLOWED_FOR_WILDCARD_ADDRESS);
        return None;
    }
    Some(BindAddress {
        address: address.into(),
        network_namespace: namespace.into(),
    })
}

/// `check_bind_address_has_valid_value`: a list, in which no address stands for all of them.
fn bind_addresses(list: &str) -> Option<Vec<BindAddress>> {
    let parts: Vec<&str> = list.split(',').collect();
    if let [first, .., _] = parts[..]
        && !first.is_empty()
        && parts[..parts.len() - 1].iter().any(|p| check_address_is_wildcard(p))
    {
        log_err!(ERROR_LEVEL, ER_WILDCARD_NOT_ALLOWED_FOR_MULTIADDRESS_BIND);
        return None;
    }
    if parts.len() > 1 && check_address_is_wildcard(parts[parts.len() - 1]) {
        return None;
    }
    parts.into_iter().map(parse_address_string).collect()
}

enum Socket {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> i32 {
        match self {
            Socket::Tcp(s) => s.as_raw_fd(),
            Socket::Unix(s) => s.as_raw_fd(),
        }
    }
}

/// `check_admin_address_has_valid_value`: one address, which does not stand for all of them.
fn admin_address(text: &str) -> Option<BindAddress> {
    parse_address_string(text).filter(|at| !check_address_is_wildcard(&at.address))
}

/// `Mysqld_socket_listener`
pub struct MysqldSocketListener {
    /// The admin interface is first, unless it has a thread of its own.
    sockets: Vec<Socket>,
    admin_interface: Option<Socket>,
    admin_is_first: bool,
    unix_sockname: Option<String>,
    /// Whoever writes to the other end stops the server.
    abort: UnixStream,
    pub abort_handle: Arc<UnixStream>,
}

/// `Unix_socket::create_lockfile`: the file holds the number of the process that listens.
fn create_lockfile(sockname: &str) -> Result<(), Logged> {
    let path = format!("{sockname}.lock");
    let fail = |code: u32| {
        log_err!(ERROR_LEVEL, code, &path);
        Logged
    };
    let own = std::process::id();
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut file) => {
                let written = writeln!(file, "{own}").map_err(|e| (ER_CONN_UNIX_LOCK_FILE_CANT_WRITE, e));
                let synced = written.and_then(|()| file.sync_all().map_err(|e| (ER_CONN_UNIX_LOCK_FILE_CANT_SYNC, e)));
                return synced.map_err(|(code, e)| {
                    log_err!(ERROR_LEVEL, code, &path, errno(&e));
                    let _ = fs::remove_file(&path);
                    Logged
                });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(fail(ER_CONN_UNIX_LOCK_FILE_CANT_CREATE)),
        }
        let mut file = fs::File::open(&path).map_err(|_| fail(ER_CONN_UNIX_LOCK_FILE_CANT_OPEN))?;
        let mut holder = [0; 7];
        let len = file
            .read(&mut holder)
            .map_err(|_| fail(ER_CONN_UNIX_LOCK_FILE_CANT_READ))?;
        if len == 0 {
            return Err(fail(ER_CONN_UNIX_LOCK_FILE_EMPTY));
        }
        let digits = holder.iter().take_while(|c| c.is_ascii_digit()).count();
        let pid = std::str::from_utf8(&holder[..digits]).ok().and_then(|t| t.parse().ok());
        let Some(pid) = pid.filter(|&p| p > 0) else {
            return Err(fail(ER_CONN_UNIX_LOCK_FILE_PIDLESS));
        };
        if pid != own && pid != std::os::unix::process::parent_id() && sys::process_exists(pid) {
            log_err!(ERROR_LEVEL, ER_CONN_UNIX_PID_CLAIMED_SOCKET_FILE, pid);
            return Err(Logged);
        }
        // Its process is gone.
        fs::remove_file(&path).map_err(|e| {
            log_err!(ERROR_LEVEL, ER_CONN_UNIX_LOCK_FILE_CANT_DELETE, &path, errno(&e));
            Logged
        })?;
    }
    Err(fail(ER_CONN_UNIX_LOCK_FILE_GIVING_UP))
}

/// `Unix_socket::get_listener_socket`
fn listen_unix(name: &str, backlog: i32) -> Result<UnixListener, Logged> {
    const LONGEST: usize = 107;
    if name.len() > LONGEST {
        log_err!(ERROR_LEVEL, ER_CONN_UNIX_PATH_TOO_LONG, LONGEST, name);
        return Err(Logged);
    }
    create_lockfile(name).inspect_err(|_| log_err!(ERROR_LEVEL, ER_CONN_UNIX_LOCK_FILE_FAIL))?;
    let _ = fs::remove_file(name);
    let bound =
        UnixListener::bind(name).and_then(|s| fs::set_permissions(name, Permissions::from_mode(0o777)).map(|()| s));
    let socket = bound.map_err(|e| {
        log_err!(ERROR_LEVEL, ER_CONN_UNIX_NO_BIND_NO_START, &my_strerror(&e));
        log_err!(ERROR_LEVEL, ER_CONN_UNIX_IS_THERE_ANOTHER_USING_SOCKET, name);
        let _ = fs::remove_file(format!("{name}.lock"));
        Logged
    })?;
    if let Err(e) = sys::listen(&socket, backlog) {
        log_err!(WARNING_LEVEL, ER_CONN_UNIX_LISTEN_FAILED, errno(&e));
    }
    Ok(socket)
}

/// Does something in another network namespace.
fn in_namespace<T>(namespace: &str, what: impl FnOnce() -> T) -> Result<T, Logged> {
    if namespace.is_empty() {
        return Ok(what());
    }
    let fail = |e: io::Error| {
        let error = my_strerror(&e);
        log_err!(ERROR_LEVEL, ER_SETNS_FAILED, &error);
        Logged
    };
    let own = fs::File::open("/proc/self/ns/net").map_err(fail)?;
    let path = format!("/var/run/netns/{namespace}");
    let other = fs::File::open(&path).map_err(|_| {
        log_err!(ERROR_LEVEL, ER_UNKNOWN_NETWORK_NAMESPACE, namespace);
        Logged
    })?;
    sys::set_network_namespace(&other).map_err(fail)?;
    let done = what();
    sys::set_network_namespace(&own).map_err(fail)?;
    Ok(done)
}

/// `TCP_socket::get_listener_socket`
fn listen_tcp(at: &BindAddress, port: u32, backlog: i32) -> Result<TcpListener, Logged> {
    log_err!(INFORMATION_LEVEL, ER_CONN_TCP_ADDRESS, &at.address, port);
    let resolve = |address: &str| {
        (address, port as u16)
            .to_socket_addrs()
            .map(Iterator::collect::<Vec<_>>)
    };
    let mut address = at.address.as_str();
    if address == "*" {
        // The standard library does not make a socket without binding it; port 0 is any free one.
        address = match TcpListener::bind(("::", 0)) {
            Ok(_) => {
                log_err!(INFORMATION_LEVEL, ER_CONN_TCP_IPV6_AVAILABLE);
                "::"
            }
            Err(_) => {
                log_err!(INFORMATION_LEVEL, ER_CONN_TCP_IPV6_UNAVAILABLE);
                "0.0.0.0"
            }
        };
    }
    let found = in_namespace(&at.network_namespace, || resolve(address))?.map_err(|e| {
        log_err!(ERROR_LEVEL, ER_CONN_TCP_ERROR_WITH_STRERROR, &my_strerror(&e));
        log_err!(ERROR_LEVEL, ER_CONN_TCP_CANT_RESOLVE_HOSTNAME);
        Logged
    })?;
    for ip in &found {
        log_err!(
            INFORMATION_LEVEL,
            ER_CONN_TCP_RESOLVE_INFO,
            address,
            &ip.ip().to_string()
        );
    }
    let first = found.iter().find(|a| a.is_ipv4()).or(found.first()).ok_or(Logged)?;
    log_err!(INFORMATION_LEVEL, ER_CONN_TCP_CREATED, &first.ip().to_string());
    let socket = bind_with_retries(at, *first)?;
    sys::listen(&socket, backlog).map_err(|e| {
        log_err!(ERROR_LEVEL, ER_CONN_TCP_START_FAIL, &my_strerror(&e));
        log_err!(ERROR_LEVEL, ER_CONN_TCP_LISTEN_FAIL, errno(&e));
        Logged
    })?;
    Ok(socket)
}

/// Waits up to `port_open_timeout` for another server to leave the port, longer each time.
fn bind_with_retries(at: &BindAddress, address: SocketAddr) -> Result<TcpListener, Logged> {
    let (mut waited, mut retry) = (0, 1);
    loop {
        let e = match in_namespace(&at.network_namespace, || TcpListener::bind(address))? {
            Ok(socket) => return Ok(socket),
            Err(e) => e,
        };
        if e.kind() != io::ErrorKind::AddrInUse || waited >= OPT.port_open_timeout.get() {
            log_err!(ERROR_LEVEL, ER_CONN_TCP_BIND_FAIL, &my_strerror(&e));
            log_err!(
                ERROR_LEVEL,
                ER_CONN_TCP_IS_THERE_ANOTHER_USING_PORT,
                u32::from(address.port())
            );
            return Err(Logged);
        }
        log_err!(INFORMATION_LEVEL, ER_CONN_TCP_BIND_RETRY, GLOBAL.port.get());
        let wait = retry * retry / 3 + 1;
        std::thread::sleep(Duration::from_secs(wait.into()));
        waited += wait;
        retry += 1;
    }
}

impl MysqldSocketListener {
    /// `network_init`, `setup_listener`: opens the sockets that the variables name.
    pub fn setup() -> Result<MysqldSocketListener, Logged> {
        let mut sockets = Vec::new();
        let backlog = GLOBAL.back_log.get() as i32;
        let networking = !GLOBAL.skip_networking.get();
        let list = GLOBAL.bind_address.get().map_or("*".into(), |a| text_of(Some(a)));
        let Some(addresses) = bind_addresses(&list) else {
            log_err!(ERROR_LEVEL, ER_INVALID_VALUE_OF_BIND_ADDRESSES, &list);
            return Err(Logged);
        };
        let (mut admin_interface, mut admin_is_first) = (None, false);
        if networking {
            if let Some(text) = GLOBAL.admin_address.get() {
                let text = text_of(Some(text));
                let Some(at) = admin_address(&text) else {
                    log_err!(ERROR_LEVEL, ER_INVALID_ADMIN_ADDRESS, &text);
                    return Err(Logged);
                };
                if GLOBAL.admin_port.get() == 0 {
                    GLOBAL.admin_port.set(MYSQL_ADMIN_PORT);
                }
                let socket = Socket::Tcp(listen_tcp(&at, GLOBAL.admin_port.get(), backlog)?);
                admin_is_first = !GLOBAL.create_admin_listener_thread.get();
                if admin_is_first {
                    sockets.push(socket);
                } else {
                    admin_interface = Some(socket);
                }
            }
            let port = GLOBAL.port.get();
            if port != 0 {
                for at in addresses {
                    sockets.push(Socket::Tcp(listen_tcp(&at, port, backlog)?));
                }
            }
        }
        let mut unix_sockname = None;
        if let Some(name) = GLOBAL.socket.get().filter(|s| !s.is_empty()) {
            let name = text_of(Some(name));
            sockets.push(Socket::Unix(listen_unix(&name, backlog)?));
            unix_sockname = Some(name);
        }
        for socket in sockets.iter().chain(&admin_interface) {
            let _ = match socket {
                Socket::Tcp(s) => s.set_nonblocking(true),
                Socket::Unix(s) => s.set_nonblocking(true),
            };
        }
        let (abort, handle) = UnixStream::pair().map_err(|e| {
            log_err!(ERROR_LEVEL, ER_CONN_SOCKET_SELECT_FAILED, errno(&e));
            Logged
        })?;
        Ok(MysqldSocketListener {
            sockets,
            admin_interface,
            admin_is_first,
            unix_sockname,
            abort,
            abort_handle: Arc::new(handle),
        })
    }

    /// Whether the admin interface waits for a thread of its own (`--create-admin-listener-thread`).
    pub fn has_separate_admin_interface(&self) -> bool {
        self.admin_interface.is_some()
    }

    /// `listen_for_connection_event`: the next client; `None` when the server stops.
    pub fn accept(&self) -> Option<SocketVio> {
        self.accept_from(&self.sockets, self.admin_is_first)
    }

    /// `handle_admin_socket`: the same for the admin interface with a thread of its own.
    pub fn accept_admin(&self) -> Option<SocketVio> {
        self.accept_from(self.admin_interface.as_slice(), true)
    }

    fn accept_from(&self, sockets: &[Socket], admin_is_first: bool) -> Option<SocketVio> {
        loop {
            let mut fds = vec![self.abort.as_raw_fd()];
            fds.extend(sockets.iter().map(AsRawFd::as_raw_fd));
            let ready = match sys::poll_readable(&fds) {
                Ok(ready) => ready,
                Err(e) => {
                    if GLOBAL_STATUS.connection_errors_select.get() == 0 {
                        log_err!(ERROR_LEVEL, ER_CONN_SOCKET_SELECT_FAILED, errno(&e));
                    }
                    GLOBAL_STATUS.connection_errors_select.add(1);
                    continue;
                }
            };
            for i in ready {
                let i = i.checked_sub(1)?;
                let is_admin = admin_is_first && i == 0;
                match accept_connection(&sockets[i]).and_then(|s| SocketVio::new(s, is_admin)) {
                    Ok(vio) => return Some(vio),
                    // Another client may have been faster to leave than we to accept.
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        if GLOBAL_STATUS.connection_errors_accept.get() & 255 == 0 {
                            log_err!(ERROR_LEVEL, ER_CONN_SOCKET_ACCEPT_FAILED, &my_strerror(&e));
                        }
                        GLOBAL_STATUS.connection_errors_accept.add(1);
                        if matches!(e.raw_os_error(), Some(libc::ENFILE | libc::EMFILE)) {
                            // Until somebody has closed a file.
                            std::thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
            }
        }
    }
}

fn accept_connection(socket: &Socket) -> io::Result<Stream> {
    let mut last = io::Error::from(io::ErrorKind::WouldBlock);
    for _ in 0..MAX_ACCEPT_RETRY {
        let accepted = match socket {
            Socket::Tcp(s) => s.accept().map(|(s, _)| Stream::Tcp(s)),
            Socket::Unix(s) => s.accept().map(|(s, _)| Stream::Unix(s)),
        };
        match accepted {
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => last = e,
            done => return done,
        }
    }
    Err(last)
}

impl Drop for MysqldSocketListener {
    fn drop(&mut self) {
        if let Some(name) = &self.unix_sockname {
            let _ = fs::remove_file(name);
            let _ = fs::remove_file(format!("{name}.lock"));
        }
    }
}

enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

/// `Vio` on a socket.
pub struct SocketVio {
    stream: Arc<Stream>,
    /// `Channel_info::is_admin_connection`: the client came in by the admin interface.
    pub is_admin_connection: bool,
}

impl SocketVio {
    fn new(stream: Stream, is_admin_connection: bool) -> io::Result<SocketVio> {
        match &stream {
            Stream::Tcp(s) => {
                s.set_nonblocking(false)?;
                s.set_nodelay(true)?;
            }
            Stream::Unix(s) => s.set_nonblocking(false)?,
        }
        Ok(SocketVio {
            stream: Arc::new(stream),
            is_admin_connection,
        })
    }

    /// `vio_peer_addr`: address and port of the client; `None` for the Unix socket.
    pub fn peer_addr(&self) -> Option<io::Result<(String, u16)>> {
        match &*self.stream {
            Stream::Tcp(s) => Some(s.peer_addr().map(|a| (a.ip().to_canonical().to_string(), a.port()))),
            Stream::Unix(_) => None,
        }
    }
}

impl Vio for SocketVio {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &*self.stream {
            Stream::Tcp(s) => (&mut &*s).read(buf),
            Stream::Unix(s) => (&mut &*s).read(buf),
        }
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &*self.stream {
            Stream::Tcp(s) => (&mut &*s).write(buf),
            Stream::Unix(s) => (&mut &*s).write(buf),
        }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        let _ = match &*self.stream {
            Stream::Tcp(s) => s.set_read_timeout(timeout),
            Stream::Unix(s) => s.set_read_timeout(timeout),
        };
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        let _ = match &*self.stream {
            Stream::Tcp(s) => s.set_write_timeout(timeout),
            Stream::Unix(s) => s.set_write_timeout(timeout),
        };
    }

    fn vio_type(&self) -> VioType {
        match &*self.stream {
            Stream::Tcp(_) => VioType::TcpIp,
            Stream::Unix(_) => VioType::Socket,
        }
    }

    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        let stream = self.stream.clone();
        Arc::new(move || {
            let _ = match &*stream {
                Stream::Tcp(s) => s.shutdown(Shutdown::Both),
                Stream::Unix(s) => s.shutdown(Shutdown::Both),
            };
        })
    }
}
