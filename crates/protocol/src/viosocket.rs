// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viosocket.cc, sql/net_ns.cc, sql/conn_handler/socket_connection.cc.

//! Sockets: [`Vio`] on one, and what a server needs to listen on several. The server and the X plugin have listeners of their own on this.

use crate::{Vio, VioType};
use error_log::{ERROR_LEVEL, Logged, log_err, my_strerror};
use errors::*;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::time::Duration;

const MAX_ACCEPT_RETRY: u32 = 10;

/// A socket that clients come to. It does not block.
pub enum Socket {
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

impl Socket {
    /// `accept_connection`. `WouldBlock`: the client was faster to leave.
    pub fn accept(&self) -> io::Result<SocketVio> {
        let mut last = io::Error::from(io::ErrorKind::WouldBlock);
        for _ in 0..MAX_ACCEPT_RETRY {
            let accepted = match self {
                Socket::Tcp(s) => s.accept().map(|(s, _)| Stream::Tcp(s)),
                Socket::Unix(s) => s.accept().map(|(s, _)| Stream::Unix(s)),
            };
            match accepted {
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => last = e,
                done => return done.and_then(SocketVio::new),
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
