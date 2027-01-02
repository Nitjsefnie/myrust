// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viossl.cc.

//! TLS for the connections of clients, on the port of MySQL's protocol and on any other ([`accept`]). `rustls` speaks the protocol, and `graviola` has
//! the algorithms; the key exchange that is offered first is X25519MLKEM768. What OpenSSL offers and rustls does not: cipher suites of TLS 1.2
//! without an ephemeral elliptic curve, and CCM.

mod certificates;
mod channel;
mod init;

pub use certificates::{About, RsaKeys, encrypt_password};
pub use channel::{Channel, Parameters};
use channel::{cipher_name, version_name};
pub use init::{caching_sha2_rsa_keys, channel_of, channel_status, init, main_channel, reload, sha256_rsa_keys};
use protocol::{Vio, VioType};
use rustls::{HandshakeKind, ServerConnection, StreamOwned};
use session::SslInfo;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Duration;

/// A connection as the protocol below TLS sees it
struct Plain(Box<dyn Vio>);

impl Read for Plain {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Plain {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `VIO_TYPE_SSL`
pub struct TlsVio {
    stream: StreamOwned<ServerConnection, Plain>,
    version: &'static str,
    cipher: String,
    /// `SSL_session_reused`
    is_reused: bool,
    /// Of the certificate that the client has shown, and that was checked
    peer: Option<About>,
}

/// `sslaccept`: the client has said that it wants TLS. Without an answer that fits the connection is over.
pub fn accept(vio: Box<dyn Vio>, channel: &Channel) -> io::Result<TlsVio> {
    let context = channel.context().ok_or(io::ErrorKind::Unsupported)?;
    channel.count_accept();
    let mut connection = ServerConnection::new(context.config.clone()).map_err(io::Error::other)?;
    let mut plain = Plain(vio);
    while connection.is_handshaking() {
        connection.complete_io(&mut plain)?;
    }
    let is_reused = connection.handshake_kind() == Some(HandshakeKind::Resumed);
    channel.count_finished(is_reused);
    let version = connection.protocol_version().map_or("", version_name);
    let cipher = connection
        .negotiated_cipher_suite()
        .map(|suite| cipher_name(suite.suite()));
    let peer = connection
        .peer_certificates()
        .and_then(|chain| certificates::about(chain.first()?));
    Ok(TlsVio {
        stream: StreamOwned::new(connection, plain),
        version,
        cipher: cipher.unwrap_or_default(),
        is_reused,
        peer,
    })
}

impl TlsVio {
    /// What the session keeps of it (`ThdData::ssl`)
    pub fn info(&self) -> SslInfo {
        let peer = self.peer.as_ref();
        SslInfo {
            version: self.version.into(),
            cipher: self.cipher.clone(),
            is_reused: self.is_reused,
            peer: peer.map(|peer| (peer.issuer.clone(), peer.subject.clone())),
        }
    }
}

impl Vio for TlsVio {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.stream.read(buf) {
            // The client has closed the connection without saying so.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
            read => read,
        }
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.stream.write(buf)?;
        self.stream.flush()?;
        Ok(written)
    }
    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.stream.sock.0.set_read_timeout(timeout);
    }
    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.stream.sock.0.set_write_timeout(timeout);
    }
    fn vio_type(&self) -> VioType {
        VioType::Ssl
    }
    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.stream.sock.0.shutdown_fn()
    }
    fn ssl_info(&self) -> Option<(&str, &str)> {
        Some((self.version, &self.cipher))
    }
}

#[cfg(test)]
mod tests;
