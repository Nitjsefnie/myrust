// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/io/xpl_listener_tcp.cc, plugin/x/src/io/xpl_listener_unix_socket.cc,
// plugin/x/src/ngs/socket_acceptors_task.cc.

//! The sockets of the X protocol. One that cannot be opened is told in the log, and the server goes on with the others.

use crate::server::Properties;
use crate::{log_plugin, xpl_error};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, SYSTEM_LEVEL, WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use protocol::viosocket::{Socket, in_namespace, listen};
use psi::Key;
use session::GLOBAL;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

static CLIENT_CONNECTION: Key = Key::new("wait/io/socket/mysqlx/client_connection");
static TCPIP_SOCKET: Key = Key::new("wait/io/socket/mysqlx/tcpip_socket");
static UNIX_SOCKET: Key = Key::new("wait/io/socket/mysqlx/unix_socket");

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// An address of `mysqlx_bind_address`, which may name a network namespace
struct BindAddress {
    host: String,
    network_namespace: String,
}

impl BindAddress {
    fn name(&self) -> String {
        match self.network_namespace.is_empty() {
            true => self.host.clone(),
            false => format!("{}/{}", self.host, self.network_namespace),
        }
    }
}

/// `is_address_valid`
fn parse_address(address: &str, is_multi_address: bool) -> Option<BindAddress> {
    let fail = |why: &str| {
        log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_VALIDATE_ADDRESS, address, why);
        None
    };
    let (host, namespace) = match address.split_once('/') {
        Some((host, namespace)) if host.is_empty() || namespace.is_empty() => {
            return fail("can't be parsed as an address");
        }
        Some(parts) => parts,
        None => (address, ""),
    };
    // `check_address_is_wildcard` compares as many characters as the address has.
    let is_wildcard = ["*", "::", "0.0.0.0"].iter().any(|w| w.starts_with(host));
    if is_wildcard && !namespace.is_empty() {
        return fail("network namespace are not allowed for wildcards");
    }
    if is_wildcard && is_multi_address {
        return fail("wildcards are not allowed when there are more than one address");
    }
    Some(BindAddress {
        host: host.into(),
        network_namespace: namespace.into(),
    })
}

/// `Tcp_creator::resolve_bind_address`: of several addresses the first one of IPv4.
fn resolve(host: &str, port: u16) -> Option<SocketAddr> {
    let of = |host: &str| {
        let found: Vec<SocketAddr> = (host, port).to_socket_addrs().ok()?.collect();
        found.iter().find(|a| a.is_ipv4()).or(found.first()).copied()
    };
    if host != "*" {
        return of(host);
    }
    if TcpListener::bind(("::", 0)).is_ok() {
        log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_IPv6_AVAILABLE);
        return of("::");
    }
    of("0.0.0.0")
}

/// `Listener_tcp::create_socket`. The error is the text for the log.
fn listen_tcp(at: &BindAddress, port: u16, backlog: i32) -> Result<(TcpListener, IpAddr), String> {
    let in_it = in_namespace(&at.network_namespace, || {
        let address = resolve(&at.host, port).ok_or("can't resolve `hostname`")?;
        let (mut waited, mut retry) = (0, 1);
        let socket = loop {
            let error = match TcpListener::bind(address) {
                Ok(socket) => break socket,
                Err(error) => error,
            };
            let is_over = waited > GLOBAL.mysqlx_port_open_timeout.get();
            if error.kind() != io::ErrorKind::AddrInUse || is_over {
                return Err(format!(
                    "`bind()` failed with error: {} ({}). Do you already have another mysqld server running with Mysqlx ?",
                    my_strerror(&error),
                    errno(&error)
                ));
            }
            log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_RETRYING_BIND_ON_PORT, i32::from(port));
            let wait = retry * retry / 3 + 1;
            sleep(Duration::from_secs(wait.into()));
            waited += wait;
            retry += 1;
        };
        listen(&socket, backlog)
            .map_err(|e| format!("`listen()` failed with error: {}({})", my_strerror(&e), errno(&e)))?;
        Ok((socket, address.ip()))
    });
    in_it.unwrap_or_else(|_| Err(String::new()))
}

/// `create_unixsocket_lockfile`: the file holds the number of the process that listens.
fn create_unixsocket_lockfile(socket: &str) -> Result<(), String> {
    let path = format!("{socket}.lock");
    let own = std::process::id();
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut file) => {
                let failed = |what: &str, e: io::Error| {
                    format!("can't {what} UNIX socket lock file {path}, errno: {}", errno(&e))
                };
                writeln!(file, "{own}").map_err(|e| failed("write", e))?;
                return file.sync_all().map_err(|e| failed("sync", e));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(format!("can't create lock file {path}")),
        }
        let mut holder = String::new();
        let mut file = fs::File::open(&path).map_err(|_| format!("can't open lock file {path}"))?;
        file.read_to_string(&mut holder)
            .map_err(|_| format!("can't read lock file {path}"))?;
        if holder.is_empty() {
            return Err("lock file is empty".into());
        }
        let digits = holder.strip_prefix('X').unwrap_or(&holder);
        let pid = digits.trim().parse().ok().filter(|pid| *pid > 0);
        let pid: u32 = pid.ok_or_else(|| format!("invalid PID in UNIX socket lock file {path}"))?;
        let is_other = pid != own && pid != std::os::unix::process::parent_id();
        if is_other && Path::new(&format!("/proc/{pid}")).exists() {
            return Err(format!("another process with PID {pid} is using UNIX socket file"));
        }
        fs::remove_file(&path).map_err(|_| format!("can't remove UNIX socket lock file {path}"))?;
    }
    Err(format!(
        "unable to create UNIX socket lock file {path} after -1 retries"
    ))
}

/// `create_and_bind_unixsocket`
fn listen_unix(name: &str, backlog: i32) -> Result<UnixListener, String> {
    const LONGEST: usize = 107;
    if name.is_empty() {
        return Err("the socket file path is empty".into());
    }
    if name.len() > LONGEST {
        return Err(format!("the socket file path is too long (> {LONGEST})"));
    }
    create_unixsocket_lockfile(name)?;
    let _ = fs::remove_file(name);
    let bound = UnixListener::bind(name).and_then(|socket| {
        fs::set_permissions(name, Permissions::from_mode(0o777))?;
        Ok(socket)
    });
    let socket = bound.map_err(|e| {
        format!(
            "`bind()` on UNIX socket failed with error: {} ({}).  Do you already have another mysqld server running with \
             Mysqlx ?",
            my_strerror(&e),
            errno(&e)
        )
    })?;
    listen(&socket, backlog).map_err(|e| {
        format!(
            "`listen()` on UNIX socket failed with error: {}({})",
            my_strerror(&e),
            errno(&e)
        )
    })?;
    Ok(socket)
}

/// The sockets, and the file of the one that is a file
pub struct Listeners {
    pub sockets: Vec<Socket>,
    unix_socket: Option<String>,
}

fn global_text(value: session::SysStr) -> String {
    value.map_or(String::new(), |text| xpl_error::lossy(&text))
}

fn setup_failed(what: &str, why: &str, variables: &mut Vec<&'static str>, variable: &'static str) {
    log_plugin!(ERROR_LEVEL, ER_XPLUGIN_LISTENER_SETUP_FAILED, what, why);
    if !variables.contains(&variable) {
        variables.push(variable);
    }
}

impl Listeners {
    /// `Socket_acceptors_task::prepare`. `None`: nobody can come.
    pub fn prepare(properties: &mut Properties) -> Option<Listeners> {
        let backlog = (50 + GLOBAL.mysqlx_max_connections.get() / 5).min(900);
        let port = GLOBAL.mysqlx_port.get() as u16;
        let mut all = Listeners {
            sockets: Vec::new(),
            unix_socket: None,
        };
        let (mut tried, mut variables, mut addresses) = (0, Vec::new(), Vec::new());
        if !GLOBAL.skip_networking.get() {
            let list = global_text(GLOBAL.mysqlx_bind_address.get());
            let parts: Vec<&str> = list.split(',').map(str::trim).collect();
            for at in parts.iter().filter_map(|part| parse_address(part, parts.len() > 1)) {
                tried += 1;
                let describe = |name: &str| format!("bind-address: '{name}' port: {port}");
                match listen_tcp(&at, port, backlog) {
                    Ok((socket, ip)) => {
                        let used = BindAddress {
                            host: ip.to_string(),
                            ..at
                        };
                        let what = describe(&used.name());
                        log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_LISTENER_STATUS_MSG, &what);
                        all.sockets
                            .push(Socket::tcp(socket, [&TCPIP_SOCKET, &CLIENT_CONNECTION]));
                        addresses.push(used.host);
                    }
                    Err(why) => {
                        setup_failed(
                            &describe(&at.name()),
                            &why,
                            &mut variables,
                            "mysqlx_port,mysqlx_bind_address",
                        );
                        log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_BIND_INTERFACE_ADDRESS, &at.name());
                    }
                }
            }
        }
        if !addresses.is_empty() {
            properties.tcp_bind_address = Some(addresses.join(","));
            properties.tcp_port = Some(port.to_string());
        }
        let name = global_text(GLOBAL.mysqlx_socket.get());
        if global_text(GLOBAL.socket.get()) == name {
            log_plugin!(WARNING_LEVEL, ER_INVALID_XPLUGIN_SOCKET_SAME_AS_SERVER);
        } else {
            tried += 1;
            let what = format!("socket: '{name}'");
            match listen_unix(&name, backlog) {
                Ok(socket) => {
                    log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_LISTENER_STATUS_MSG, &what);
                    all.sockets
                        .push(Socket::unix(socket, [&UNIX_SOCKET, &CLIENT_CONNECTION]));
                    properties.unix_socket = Some(name.clone());
                    all.unix_socket = Some(name);
                }
                Err(why) => setup_failed(&what, &why, &mut variables, "mysqlx_socket"),
            }
        }
        if tried == 0 {
            log_plugin!(WARNING_LEVEL, ER_XPLUGIN_ALL_IO_INTERFACES_DISABLED);
            return None;
        }
        let some = !all.sockets.is_empty();
        if !some {
            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_PREPARE_IO_INTERFACES);
        }
        variables.sort_unstable();
        for variable in variables {
            log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_LISTENER_SYS_VARIABLE_ERROR, variable);
        }
        some.then_some(all)
    }
}

/// `show_startup_log`
pub fn show_startup_log(properties: &Properties) {
    let mut status = String::new();
    if let (Some(address), Some(port)) = (&properties.tcp_bind_address, &properties.tcp_port) {
        status = format!("Bind-address: '{address}' port: {port}");
    }
    if let Some(socket) = &properties.unix_socket {
        status += if status.is_empty() { "Socket: " } else { ", socket: " };
        status += socket;
    }
    log_err!(SYSTEM_LEVEL, ER_XPLUGIN_LISTENER_STATUS_MSG, &status);
}

/// `close_listener`
impl Drop for Listeners {
    fn drop(&mut self) {
        if let Some(name) = &self.unix_socket {
            let _ = fs::remove_file(name);
            let _ = fs::remove_file(format!("{name}.lock"));
        }
    }
}
