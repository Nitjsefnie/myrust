// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viossl.cc.

//! TLS for the connections of clients, on the port of MySQL's protocol and on any other ([`accept`]), and to other servers ([`connect`]). `rustls` speaks the protocol, and `graviola` has
//! the algorithms; the key exchange that is offered first is X25519MLKEM768. What OpenSSL offers and rustls does not: cipher suites of TLS 1.2
//! without an ephemeral elliptic curve, and CCM.

mod certificates;
mod channel;
mod connector;
mod init;
mod verifier;

pub use certificates::{About, RsaKeys, encrypt_password};
pub use channel::{Channel, Parameters};
use channel::{cipher_name, version_name};
pub use connector::connect;
pub use init::{
    caching_sha2_rsa_keys, channel_of, channel_status, init, main_channel, main_parameters, reload, sha256_rsa_keys,
};
use protocol::{Vio, VioType};
use rustls::{ConnectionCommon, HandshakeKind, ServerConnection, SideData, StreamOwned};
use session::SslInfo;
use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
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
pub struct TlsVio<C = ServerConnection> {
    stream: StreamOwned<C, Plain>,
    version: &'static str,
    cipher: String,
    /// `SSL_session_reused`
    is_reused: bool,
    /// Of the certificate that the other side has shown
    peer: Option<About>,
}

/// `ssl_do`
fn shake_hands<C, S: SideData>(mut connection: C, mut plain: Plain) -> io::Result<TlsVio<C>>
where
    C: DerefMut + Deref<Target = ConnectionCommon<S>>,
{
    while connection.is_handshaking() {
        if let Err(e) = connection.complete_io(&mut plain) {
            // The alert that tells the other side why goes out whole.
            while connection.wants_write() && connection.write_tls(&mut plain).is_ok_and(|n| n > 0) {}
            return Err(e);
        }
    }
    let cipher = connection
        .negotiated_cipher_suite()
        .map(|suite| cipher_name(suite.suite()));
    let peer = connection
        .peer_certificates()
        .and_then(|chain| certificates::about(chain.first()?));
    Ok(TlsVio {
        version: connection.protocol_version().map_or("", version_name),
        cipher: cipher.unwrap_or_default(),
        is_reused: connection.handshake_kind() == Some(HandshakeKind::Resumed),
        peer,
        stream: StreamOwned::new(connection, plain),
    })
}

/// `sslaccept`: the client has said that it wants TLS. Without an answer that fits the connection is over.
pub fn accept(vio: Box<dyn Vio>, channel: &Channel) -> io::Result<TlsVio> {
    let context = channel.context().ok_or(io::ErrorKind::Unsupported)?;
    channel.count_accept();
    let connection = ServerConnection::new(context.config.clone()).map_err(io::Error::other)?;
    let vio = shake_hands(connection, Plain(vio))?;
    channel.count_finished(vio.is_reused);
    Ok(vio)
}

impl<C> TlsVio<C> {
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

impl<C, S: SideData> Vio for TlsVio<C>
where
    C: DerefMut + Deref<Target = ConnectionCommon<S>> + Send + 'static,
{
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
    fn is_connected_fn(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        self.stream.sock.0.is_connected_fn()
    }
    fn set_thread_owner(&self) {
        self.stream.sock.0.set_thread_owner();
    }
    fn set_idle(&self, on: bool) {
        self.stream.sock.0.set_idle(on);
    }
    fn ssl_info(&self) -> Option<(&str, &str)> {
        Some((self.version, &self.cipher))
    }
}

#[cfg(test)]
mod tests;
