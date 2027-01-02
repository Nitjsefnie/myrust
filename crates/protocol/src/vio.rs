// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/violite.h.

use std::io;
use std::sync::Arc;
use std::time::Duration;

/// `enum_vio_type`, with the names of `performance_schema.threads.CONNECTION_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VioType {
    TcpIp,
    Socket,
    Ssl,
}

impl VioType {
    /// `get_vio_type_name`
    pub fn name(self) -> &'static str {
        match self {
            VioType::TcpIp => "TCP/IP",
            VioType::Socket => "Socket",
            VioType::Ssl => "SSL/TLS",
        }
    }
}

/// `Vio`: the way to the client, a socket or TLS on one. The program makes them; a session of the server itself has none.
pub trait Vio: Send {
    /// 0 is the end. A read that waited too long is an error of kind `WouldBlock` or `TimedOut`.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&mut self, buf: &[u8]) -> io::Result<usize>;
    /// `None` waits for ever.
    fn set_read_timeout(&mut self, timeout: Option<Duration>);
    fn set_write_timeout(&mut self, timeout: Option<Duration>);
    fn vio_type(&self) -> VioType;
    /// `vio_shutdown`, from any thread: a read or write that waits then ends.
    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync>;
    /// `vio_is_connected`, while nobody reads.
    fn is_connected_fn(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(|| true)
    }
    /// `mysql_socket_set_thread_owner`
    fn set_thread_owner(&self) {}
    /// `MYSQL_SOCKET_SET_STATE`
    fn set_idle(&self, _on: bool) {}
    /// The protocol version and the cipher of TLS (`Ssl_version`, `Ssl_cipher`).
    fn ssl_info(&self) -> Option<(&str, &str)> {
        None
    }
}

pub fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}
