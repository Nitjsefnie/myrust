// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viosocket.cc, sql/net_ns.cc, sql/conn_handler/socket_connection.cc.

//! Sockets: [`Vio`] on one, and what a server needs to listen on several. The server and the X plugin have listeners of their own on this.

use crate::{Vio, VioType};
use error_log::{ERROR_LEVEL, Logged, log_err, my_strerror};
use errors::*;
use psi::{Key, SocketInstr, SocketOperation};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::time::Duration;

const MAX_ACCEPT_RETRY: u32 = 10;

/// What the socket that listens and those of its clients are called
pub type SocketKeys = [&'static Key; 2];

/// A socket that clients come to. It does not block.
pub struct Socket {
    listener: Listener,
    instr: SocketInstr,
    client_key: &'static Key,
}

enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl AsRawFd for Listener {
    fn as_raw_fd(&self) -> i32 {
        match self {
            Listener::Tcp(s) => s.as_raw_fd(),
            Listener::Unix(s) => s.as_raw_fd(),
        }
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> i32 {
        self.listener.as_raw_fd()
    }
}

impl Socket {
    pub fn tcp(listener: TcpListener, keys: SocketKeys) -> Socket {
        let _ = listener.set_nonblocking(true);
        let address = listener.local_addr().ok();
        Socket::new(Listener::Tcp(listener), address, keys)
    }

    pub fn unix(listener: UnixListener, keys: SocketKeys) -> Socket {
        let _ = listener.set_nonblocking(true);
        Socket::new(Listener::Unix(listener), None, keys)
    }

    fn new(listener: Listener, address: Option<SocketAddr>, [key, client_key]: SocketKeys) -> Socket {
        let instr = SocketInstr::new(key, listener.as_raw_fd(), address);
        instr.set_thread_owner();
        Socket {
            listener,
            instr,
            client_key,
        }
    }

    /// The thread that runs is the one that accepts.
    pub fn set_thread_owner(&self) {
        self.instr.set_thread_owner();
    }

    /// `accept_connection`. `WouldBlock`: the client was faster to leave.
    pub fn accept(&self) -> io::Result<SocketVio> {
        let mut last = io::Error::from(io::ErrorKind::WouldBlock);
        for _ in 0..MAX_ACCEPT_RETRY {
            let accept = || match &self.listener {
                Listener::Tcp(s) => s.accept().map(|(s, _)| Stream::Tcp(s)),
                Listener::Unix(s) => s.accept().map(|(s, _)| Stream::Unix(s)),
            };
            let accepted = self.instr.measure(SocketOperation::Connect, accept, |_| 0);
            match accepted {
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => last = e,
                done => return done.and_then(|stream| SocketVio::new(stream, self.client_key)),
            }
        }
        Err(last)
    }
}

enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

/// `Vio` on a socket.
pub struct SocketVio {
    stream: Arc<Stream>,
    instr: SocketInstr,
    /// `Channel_info::is_admin_connection`: the client came in by the admin interface.
    pub is_admin_connection: bool,
}

impl SocketVio {
    fn new(stream: Stream, key: &Key) -> io::Result<SocketVio> {
        let instr = match &stream {
            Stream::Tcp(s) => {
                s.set_nonblocking(false)?;
                s.set_nodelay(true)?;
                SocketInstr::new(key, s.as_raw_fd(), s.peer_addr().ok())
            }
            Stream::Unix(s) => {
                s.set_nonblocking(false)?;
                SocketInstr::new(key, s.as_raw_fd(), None)
            }
        };
        Ok(SocketVio {
            stream: Arc::new(stream),
            instr,
            is_admin_connection: false,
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
        let read = || match &*self.stream {
            Stream::Tcp(s) => (&mut &*s).read(buf),
            Stream::Unix(s) => (&mut &*s).read(buf),
        };
        self.instr.measure(SocketOperation::Recv, read, transferred)
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let write = || match &*self.stream {
            Stream::Tcp(s) => (&mut &*s).write(buf),
            Stream::Unix(s) => (&mut &*s).write(buf),
        };
        self.instr.measure(SocketOperation::Send, write, transferred)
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

    fn set_thread_owner(&self) {
        self.instr.set_thread_owner();
    }

    fn set_idle(&self, on: bool) {
        self.instr.set_idle(on);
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

    fn is_connected_fn(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let stream = self.stream.clone();
        Arc::new(move || sys::is_connected(&*stream))
    }
}

impl AsRawFd for Stream {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Stream::Tcp(s) => s.as_raw_fd(),
            Stream::Unix(s) => s.as_raw_fd(),
        }
    }
}

fn transferred(done: &io::Result<usize>) -> usize {
    *done.as_ref().unwrap_or(&0)
}

/// Does something in another network namespace.
pub fn in_namespace<T>(namespace: &str, what: impl FnOnce() -> T) -> Result<T, Logged> {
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

/// System calls that the standard library does not have. Each call gets numbers, or a pointer to values on the stack that live as long as it
/// runs.
#[allow(unsafe_code)]
mod sys {
    use super::*;

    /// Waits until one of the sockets has something to accept or read; returns their places: none when the time is over.
    pub fn poll_readable(fds: &[RawFd], timeout: Option<Duration>) -> io::Result<Vec<usize>> {
        let mut polled: Vec<libc::pollfd> = fds
            .iter()
            .map(|&fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let millis = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
        // SAFETY: the pointer and the length are those of the vector.
        if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, millis) } < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(Vec::new())
            } else {
                Err(e)
            };
        }
        let ready = polled.iter().enumerate().filter(|(_, p)| p.revents != 0);
        Ok(ready.map(|(i, _)| i).collect())
    }

    /// Nobody has closed the connection, as far as can be told without waiting.
    pub fn is_connected(socket: &impl AsRawFd) -> bool {
        let mut byte = 0u8;
        let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
        // SAFETY: the pointer is that of one byte; the socket is open as long as it is borrowed.
        match unsafe { libc::recv(socket.as_raw_fd(), (&raw mut byte).cast(), 1, flags) } {
            0 => false,
            1.. => true,
            _ => matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ),
        }
    }

    /// Sets how many clients may wait to be accepted: the standard library listens with a number of its own, and Linux takes
    /// the last one.
    pub fn listen(socket: &impl AsRawFd, backlog: i32) -> io::Result<()> {
        // SAFETY: takes numbers only; the socket is open as long as it is borrowed.
        match unsafe { libc::listen(socket.as_raw_fd(), backlog) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// `setns`: this thread's sockets are made in that network namespace from now on.
    pub fn set_network_namespace(namespace: &fs::File) -> io::Result<()> {
        // SAFETY: takes numbers only; the file is open as long as it is borrowed.
        match unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
pub use sys::{listen, poll_readable};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_that_has_gone_is_noticed() {
        static KEY: Key = Key::new("test");
        let path = std::env::temp_dir().join(format!("gone-{}", std::process::id()));
        let socket = Socket::unix(UnixListener::bind(&path).unwrap(), [&KEY, &KEY]);
        let mut client = UnixStream::connect(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let mut vio = socket.accept().unwrap();
        let is_connected = vio.is_connected_fn();
        assert!(is_connected());
        client.write_all(b"ab").unwrap();
        assert!(is_connected());
        drop(client);
        // What it has sent is there first.
        assert!(is_connected());
        assert_eq!(vio.read(&mut [0; 8]).unwrap(), 2);
        assert!(!is_connected());
    }
}
