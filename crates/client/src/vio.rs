// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viosocket.cc (vio_socket_connect).

use protocol::{Vio, VioType};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// The way to a server, by TCP
pub(crate) struct TcpVio(Arc<TcpStream>);

impl TcpVio {
    pub(crate) fn connect(address: &SocketAddr, timeout: Duration) -> io::Result<TcpVio> {
        let stream = TcpStream::connect_timeout(address, timeout)?;
        stream.set_nodelay(true)?;
        Ok(TcpVio(Arc::new(stream)))
    }
}

impl Vio for TcpVio {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&mut &*self.0).read(buf)
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&mut &*self.0).write(buf)
    }
    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        let _ = self.0.set_read_timeout(timeout);
    }
    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        let _ = self.0.set_write_timeout(timeout);
    }
    fn vio_type(&self) -> VioType {
        VioType::TcpIp
    }
    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        let stream = self.0.clone();
        Arc::new(move || drop(stream.shutdown(Shutdown::Both)))
    }
}
