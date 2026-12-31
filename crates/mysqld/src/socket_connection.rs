// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/conn_handler/socket_connection.cc, vio/viosocket.cc.

//! The sockets that the server listens on, and `Vio` on a socket.

use crate::sys::poll_readable;
use errors::*;
use protocol::{Vio, VioType};
use session::GLOBAL;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::time::Duration;

fn message(code: u32, args: &[Arg]) -> String {
    String::from_utf8_lossy(&format(text(code), args)).into_owned()
}

enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

/// `Mysqld_socket_listener`
pub struct MysqldSocketListener {
    sockets: Vec<Listener>,
    unix_sockname: Option<String>,
    /// Whoever writes to the other end stops the server.
    abort: UnixStream,
    pub abort_handle: Arc<UnixStream>,
}

/// `Unix_socket::create_lockfile`: the file holds the number of the process that listens.
fn create_lockfile(sockname: &str) -> Result<(), String> {
    let path = format!("{sockname}.lock");
    let own = std::process::id();
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut file) => {
                let written = writeln!(file, "{own}").and_then(|()| file.sync_all());
                return written.map_err(|_| message(ER_CONN_UNIX_LOCK_FILE_CANT_WRITE, &[(&path).into()]));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(message(ER_CONN_UNIX_LOCK_FILE_CANT_CREATE, &[(&path).into()])),
        }
        let holder =
            fs::read_to_string(&path).map_err(|_| message(ER_CONN_UNIX_LOCK_FILE_CANT_READ, &[(&path).into()]))?;
        let Ok(pid) = holder.trim().parse::<u32>() else {
            return Err(message(ER_CONN_UNIX_LOCK_FILE_EMPTY, &[(&path).into()]));
        };
        if pid != own && fs::exists(format!("/proc/{pid}")).unwrap_or(true) {
            return Err(message(ER_CONN_UNIX_PID_CLAIMED_SOCKET_FILE, &[pid.into()]));
        }
        // Its process is gone.
        fs::remove_file(&path).map_err(|_| message(ER_CONN_UNIX_LOCK_FILE_CANT_DELETE, &[(&path).into()]))?;
    }
    Err(message(ER_CONN_UNIX_LOCK_FILE_GIVING_UP, &[(&path).into()]))
}

fn listen_tcp(address: &str, port: u16) -> io::Result<TcpListener> {
    if address == "*" {
        // Both families on one socket, or IPv4 where there is no IPv6.
        return TcpListener::bind(("::", port)).or_else(|_| TcpListener::bind(("0.0.0.0", port)));
    }
    TcpListener::bind((address, port))
}

impl MysqldSocketListener {
    /// `setup_listener`: opens the sockets that the variables name.
    pub fn setup() -> Result<MysqldSocketListener, String> {
        let mut sockets = Vec::new();
        let port = GLOBAL.port.get() as u16;
        if !GLOBAL.skip_networking.get() {
            let addresses = GLOBAL.bind_address.get();
            let addresses = String::from_utf8_lossy(addresses.as_deref().unwrap_or(b"*")).into_owned();
            for address in addresses.split(',').map(str::trim) {
                let socket = listen_tcp(address, port).map_err(|e| {
                    let fail = message(ER_CONN_TCP_BIND_FAIL, &[(&e.to_string()).into()]);
                    let again = message(ER_CONN_TCP_IS_THERE_ANOTHER_USING_PORT, &[u32::from(port).into()]);
                    format!("{fail}\n{again}")
                })?;
                sockets.push(Listener::Tcp(socket));
            }
        }
        let mut unix_sockname = None;
        if let Some(name) = GLOBAL.socket.get().filter(|s| !s.is_empty()) {
            let name = String::from_utf8_lossy(&name).into_owned();
            create_lockfile(&name).map_err(|e| format!("{e}\n{}", text(ER_CONN_UNIX_LOCK_FILE_FAIL)))?;
            let _ = fs::remove_file(&name);
            let socket = UnixListener::bind(&name)
                .and_then(|s| fs::set_permissions(&name, Permissions::from_mode(0o777)).map(|()| s))
                .map_err(|e| message(ER_CONN_UNIX_NO_BIND_NO_START, &[(&e.to_string()).into()]))?;
            sockets.push(Listener::Unix(socket));
            unix_sockname = Some(name);
        }
        for socket in &sockets {
            let _ = match socket {
                Listener::Tcp(s) => s.set_nonblocking(true),
                Listener::Unix(s) => s.set_nonblocking(true),
            };
        }
        let (abort, handle) = UnixStream::pair().map_err(|e| e.to_string())?;
        Ok(MysqldSocketListener {
            sockets,
            unix_sockname,
            abort,
            abort_handle: Arc::new(handle),
        })
    }

    /// `listen_for_connection_event`: the next client; `None` when the server stops.
    pub fn accept(&self) -> Option<SocketVio> {
        loop {
            let mut fds = vec![self.abort.as_raw_fd()];
            fds.extend(self.sockets.iter().map(|s| match s {
                Listener::Tcp(s) => s.as_raw_fd(),
                Listener::Unix(s) => s.as_raw_fd(),
            }));
            for i in poll_readable(&fds) {
                let i = i.checked_sub(1)?;
                let stream = match &self.sockets[i] {
                    Listener::Tcp(s) => s.accept().map(|(s, _)| Stream::Tcp(s)),
                    Listener::Unix(s) => s.accept().map(|(s, _)| Stream::Unix(s)),
                };
                // Another client may have been faster to leave than we to accept: MySQL counts it and goes on, too.
                match stream.and_then(SocketVio::new) {
                    Ok(vio) => return Some(vio),
                    Err(_) => continue,
                }
            }
        }
    }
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
pub struct SocketVio(Arc<Stream>);

impl SocketVio {
    fn new(stream: Stream) -> io::Result<SocketVio> {
        match &stream {
            Stream::Tcp(s) => {
                s.set_nonblocking(false)?;
                s.set_nodelay(true)?;
            }
            Stream::Unix(s) => s.set_nonblocking(false)?,
        }
        Ok(SocketVio(Arc::new(stream)))
    }

    /// `vio_peer_addr`: address and port of the client; `None` for the Unix socket.
    pub fn peer_addr(&self) -> Option<io::Result<(String, u16)>> {
        match &*self.0 {
            Stream::Tcp(s) => Some(s.peer_addr().map(|a| (a.ip().to_canonical().to_string(), a.port()))),
            Stream::Unix(_) => None,
        }
    }
}

impl Vio for SocketVio {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &*self.0 {
            Stream::Tcp(s) => (&mut &*s).read(buf),
            Stream::Unix(s) => (&mut &*s).read(buf),
        }
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &*self.0 {
            Stream::Tcp(s) => (&mut &*s).write(buf),
            Stream::Unix(s) => (&mut &*s).write(buf),
        }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        let _ = match &*self.0 {
            Stream::Tcp(s) => s.set_read_timeout(timeout),
            Stream::Unix(s) => s.set_read_timeout(timeout),
        };
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        let _ = match &*self.0 {
            Stream::Tcp(s) => s.set_write_timeout(timeout),
            Stream::Unix(s) => s.set_write_timeout(timeout),
        };
    }

    fn vio_type(&self) -> VioType {
        match &*self.0 {
            Stream::Tcp(_) => VioType::TcpIp,
            Stream::Unix(_) => VioType::Socket,
        }
    }

    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        let stream = self.0.clone();
        Arc::new(move || {
            let _ = match &*stream {
                Stream::Tcp(s) => s.shutdown(Shutdown::Both),
                Stream::Unix(s) => s.shutdown(Shutdown::Both),
            };
        })
    }
}
