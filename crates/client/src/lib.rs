// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/client.cc, sql-common/client_authentication.cc.

//! A connection to another server: what a replica needs of `libmysqlclient`. Of the plugins for authentication it has `caching_sha2_password`. A password
//! goes over the wire as a proof of it, or inside TLS, or under the server's public key.

mod errmsg;
mod vio;

pub use errmsg::*;

use errors::{ER_CLIENT_INTERACTION_TIMEOUT, ER_NET_PACKET_TOO_LARGE, ER_NET_READ_INTERRUPTED};
use protocol::mysql_com::*;
use protocol::{CompressContext, CompressionAlgorithm, Net, NetError};
use session::{EnumServerCommand, ThdShared};
use sha2::{Digest, Sha256};
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::Duration;
pub use tls::Parameters as SslParameters;

const CACHING_SHA2: &[u8] = b"caching_sha2_password";

/// `mysql_options`, and the arguments of `mysql_real_connect`
#[derive(Clone, Debug)]
pub struct Options {
    pub host: String,
    pub port: u16,
    pub user: Vec<u8>,
    pub password: Vec<u8>,
    /// Seconds
    pub connect_timeout: u64,
    pub read_timeout: u64,
    pub max_allowed_packet: usize,
    /// `MYSQL_SERVER_PUBLIC_KEY`, the text of the file, and `MYSQL_OPT_GET_SERVER_PUBLIC_KEY`
    pub public_key: Option<Vec<u8>>,
    pub get_public_key: bool,
    /// `MYSQL_OPT_SSL_MODE`; `None` is `SSL_MODE_DISABLED`.
    pub ssl: Option<Ssl>,
    /// The number of the collation that the session begins with
    pub charset: u32,
    /// `MYSQL_OPT_COMPRESSION_ALGORITHMS`, in order, and the level of zstd
    pub compression_algorithms: Vec<String>,
    pub zstd_compression_level: u32,
    /// `MYSQL_OPT_CONNECT_ATTR_ADD`
    pub attributes: Vec<(&'static str, Vec<u8>)>,
}

/// `SSL_MODE_REQUIRED`; the certificate of the server is checked if there are authorities (`SSL_MODE_VERIFY_CA`).
#[derive(Clone, Debug, Default)]
pub struct Ssl {
    pub parameters: SslParameters,
    /// `SSL_MODE_VERIFY_IDENTITY`
    pub verify_identity: bool,
}

/// A row of an answer: each value as text, or NULL
pub type Row = Vec<Option<Vec<u8>>>;

/// `MYSQL`
pub struct Mysql {
    net: Net,
    shared: Arc<ThdShared>,
    pub server_version: String,
    capabilities: u32,
}

type Answer<T> = Result<T, ClientError>;

fn malformed() -> ClientError {
    ClientError::new(CR_MALFORMED_PACKET, &[])
}

/// Instead of `CR_SERVER_LOST`, where the connection has not come about yet
fn lost_at(what: &'static str) -> impl Fn(ClientError) -> ClientError {
    move |e| match e.errno {
        CR_SERVER_LOST => ClientError {
            errno: CR_SERVER_LOST,
            ..ClientError::new(CR_SERVER_LOST_EXTENDED, &[what.into(), 0.into()])
        },
        _ => e,
    }
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    parts.iter().for_each(|p| hash.update(p));
    hash.finalize().into()
}

/// `generate_sha256_scramble`: XOR(SHA256(password), SHA256(SHA256(SHA256(password)), scramble))
fn sha256_scramble(password: &[u8], scramble: &[u8]) -> Vec<u8> {
    let stage1 = sha256(&[password]);
    let mask = sha256(&[&sha256(&[&stage1]), scramble]);
    stage1.iter().zip(mask).map(|(a, b)| a ^ b).collect()
}

/// What the first packet of the server says
struct Greeting {
    version: String,
    capabilities: u32,
    scramble: Vec<u8>,
    plugin: Vec<u8>,
}

fn parse_greeting(packet: &[u8]) -> Answer<Greeting> {
    let mut r = PacketReader::new(packet);
    let protocol = r.u8().ok_or_else(malformed)?;
    if protocol != PROTOCOL_VERSION {
        let args = [u32::from(protocol).into(), u32::from(PROTOCOL_VERSION).into()];
        return Err(ClientError::new(CR_VERSION_ERROR, &args));
    }
    let parse = |r: &mut PacketReader| {
        let version = String::from_utf8_lossy(r.c_string()?).into_owned();
        r.u32()?;
        let mut scramble = r.bytes(AUTH_PLUGIN_DATA_PART_1_LENGTH)?.to_vec();
        r.u8()?;
        let low = r.u16()?;
        r.bytes(3)?;
        let high = r.u16()?;
        let length = usize::from(r.u8()?);
        r.bytes(10)?;
        let rest = length.saturating_sub(AUTH_PLUGIN_DATA_PART_1_LENGTH).max(13);
        scramble.extend(r.bytes(rest)?);
        scramble.truncate(SCRAMBLE_LENGTH);
        Some(Greeting {
            version,
            capabilities: u32::from(low) | u32::from(high) << 16,
            scramble,
            plugin: r.c_string().unwrap_or_default().to_vec(),
        })
    };
    parse(&mut r).ok_or_else(malformed)
}

/// `protocol_41` of an error: number, state and text
fn error_of(packet: &[u8]) -> ClientError {
    let mut r = PacketReader::new(&packet[1..]);
    let errno = r.u16().map_or(CR_UNKNOWN_ERROR, u32::from);
    let text = match r.left {
        [b'#', _, _, _, _, _, text @ ..] => text,
        text => text,
    };
    ClientError {
        errno,
        text: text.to_vec(),
    }
}

impl Mysql {
    /// `mysql_real_connect`. The bytes are counted for the session of the thread, which gets the way to end the connection from elsewhere.
    pub fn connect(options: &Options, shared: &Arc<ThdShared>) -> Answer<Mysql> {
        let timeout = Duration::from_secs(options.connect_timeout.max(1));
        let addresses = (options.host.as_str(), options.port).to_socket_addrs();
        let addresses = addresses.map_err(|e| {
            let args = [(&options.host).into(), e.raw_os_error().unwrap_or(-2).into()];
            ClientError::new(CR_UNKNOWN_HOST, &args)
        })?;
        let (mut vio, mut errno) = (None, 0);
        for address in addresses {
            match vio::TcpVio::connect(&address, timeout) {
                Ok(connected) => {
                    vio = Some(connected);
                    break;
                }
                // ETIMEDOUT
                Err(e) => errno = e.raw_os_error().unwrap_or(110),
            }
        }
        let Some(vio) = vio else {
            let args = [(&options.host).into(), options.port.into(), errno.into()];
            return Err(ClientError::new(CR_CONN_HOST_ERROR, &args));
        };
        shared.data().active_vio = Some(protocol::Vio::shutdown_fn(&vio));
        let mut net = Net::new(Some(Box::new(vio)), shared.clone());
        net.max_packet_size = options.max_allowed_packet;
        net.set_read_timeout(options.connect_timeout);
        let mut mysql = Mysql {
            net,
            shared: shared.clone(),
            server_version: String::new(),
            capabilities: 0,
        };
        let packet = mysql.read().map_err(lost_at("reading initial communication packet"))?;
        let greeting = parse_greeting(&packet)?;
        mysql.server_version.clone_from(&greeting.version);
        let compress = mysql.login(options, &greeting)?;
        mysql.net.set_compress(compress);
        mysql.net.set_read_timeout(options.read_timeout);
        Ok(mysql)
    }

    /// `get_connect_capabilities`: the first algorithm of the list that the server knows, too; `Err` if there is none.
    fn compression(options: &Options, server: u32) -> Answer<(u32, Option<CompressContext>)> {
        for name in &options.compression_algorithms {
            let (flag, algorithm, level) = match name.to_ascii_lowercase().as_str() {
                "zlib" => (CLIENT_COMPRESS, CompressionAlgorithm::Zlib, 6),
                "zstd" => (
                    CLIENT_ZSTD_COMPRESSION_ALGORITHM,
                    CompressionAlgorithm::Zstd,
                    options.zstd_compression_level,
                ),
                _ => return Ok((0, None)),
            };
            if server & flag != 0 {
                return Ok((flag, Some(CompressContext { algorithm, level })));
            }
        }
        match options.compression_algorithms.is_empty() {
            true => Ok((0, None)),
            false => Err(ClientError::new(CR_COMPRESSION_WRONGLY_CONFIGURED, &[])),
        }
    }

    /// `cli_establish_ssl`. `request`: what the answer to the greeting begins with
    fn establish_ssl(&mut self, options: &Options, ssl: &Ssl, greeting: &Greeting, request: &[u8]) -> Answer<()> {
        let error = |text: &str| ClientError::new(CR_SSL_CONNECTION_ERROR, &[text.into()]);
        if greeting.capabilities & CLIENT_SSL == 0 {
            return Err(error("SSL is required but the server doesn't support it"));
        }
        if ssl.verify_identity && ssl.parameters.ca.is_none() && ssl.parameters.capath.is_none() {
            return Err(error(
                "CA certificate is required if ssl-mode is VERIFY_CA or VERIFY_IDENTITY",
            ));
        }
        self.write(request)?;
        let vio = self.net.end().ok_or_else(|| ClientError::new(CR_SERVER_LOST, &[]))?;
        let host = ssl.verify_identity.then_some(&options.host[..]);
        let vio = tls::connect(vio, &ssl.parameters, host).map_err(|text| error(&text))?;
        self.net.set_vio(Box::new(vio));
        Ok(())
    }

    /// `run_plugin_auth`
    fn login(&mut self, options: &Options, greeting: &Greeting) -> Answer<Option<CompressContext>> {
        let (flag, compress) = Self::compression(options, greeting.capabilities)?;
        const CAPABILITIES: u32 = CLIENT_LONG_PASSWORD
            | CLIENT_LONG_FLAG
            | CLIENT_TRANSACTIONS
            | CLIENT_PROTOCOL_41
            | CLIENT_RESERVED2
            | CLIENT_MULTI_RESULTS
            | CLIENT_PLUGIN_AUTH
            | CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA
            | CLIENT_CONNECT_ATTRS
            | CLIENT_DEPRECATE_EOF;
        self.capabilities = CAPABILITIES & greeting.capabilities | CLIENT_PROTOCOL_41 | flag;
        if options.ssl.is_some() {
            self.capabilities |= CLIENT_SSL;
        }
        let mut reply = self.capabilities.to_le_bytes().to_vec();
        reply.extend((options.max_allowed_packet as u32).to_le_bytes());
        reply.push(options.charset as u8);
        reply.extend([0; 23]);
        if let Some(ssl) = &options.ssl {
            self.establish_ssl(options, ssl, greeting, &reply)?;
        }
        reply.extend(&options.user);
        reply.push(0);
        let mut scramble = greeting.scramble.clone();
        // Another plugin of the server is asked for by its next packet.
        let proof = |scramble: &[u8]| match options.password.is_empty() {
            true => Vec::new(),
            false => sha256_scramble(&options.password, scramble),
        };
        let knows_plugin = greeting.plugin == CACHING_SHA2 || greeting.plugin.is_empty();
        let first = if knows_plugin {
            proof(&greeting.scramble)
        } else {
            Vec::new()
        };
        net_store_data(&mut reply, &first);
        if self.capabilities & CLIENT_PLUGIN_AUTH != 0 {
            reply.extend(CACHING_SHA2);
            reply.push(0);
        }
        if self.capabilities & CLIENT_CONNECT_ATTRS != 0 {
            let mut attributes = Vec::new();
            for (name, value) in &options.attributes {
                net_store_data(&mut attributes, name.as_bytes());
                net_store_data(&mut attributes, value);
            }
            net_store_data(&mut reply, &attributes);
        }
        if flag == CLIENT_ZSTD_COMPRESSION_ALGORITHM {
            reply.push(options.zstd_compression_level as u8);
        }
        self.write(&reply)?;
        let mut stage = "reading authorization packet";
        loop {
            let packet = self.read().map_err(lost_at(stage))?;
            match packet[..] {
                // OK
                [0, ..] => return Ok(compress),
                // `caching_sha2_password`: it knows the password
                [1, 3] => {}
                // The password itself is asked for.
                [1, 4] if options.ssl.is_some() => self.write(&[&options.password[..], b"\0"].concat())?,
                [1, 4] => {
                    let key = match &options.public_key {
                        Some(key) => key.clone(),
                        None if options.get_public_key => {
                            self.write(&[2])?;
                            self.read()?.strip_prefix(&[1]).ok_or_else(malformed)?.to_vec()
                        }
                        None => {
                            let args = [CACHING_SHA2.into(), "Authentication requires secure connection.".into()];
                            return Err(ClientError::new(CR_AUTH_PLUGIN_ERR, &args));
                        }
                    };
                    let secret = tls::encrypt_password(&key, &options.password, &scramble);
                    self.write(&secret.ok_or_else(|| ClientError::new(CR_UNKNOWN_ERROR, &[]))?)?;
                }
                // Another plugin
                [254, ref rest @ ..] => {
                    let mut r = PacketReader::new(rest);
                    let plugin = r.c_string().unwrap_or_default().to_vec();
                    if plugin != CACHING_SHA2 {
                        let args = [(&plugin).into(), "not available in this server".into()];
                        return Err(ClientError::new(CR_AUTH_PLUGIN_CANNOT_LOAD, &args));
                    }
                    stage = "reading final connect information";
                    scramble = r.left.strip_suffix(b"\0").unwrap_or(r.left).to_vec();
                    self.write(&proof(&scramble))?;
                }
                _ => return Err(malformed()),
            }
        }
    }

    fn write(&mut self, packet: &[u8]) -> Answer<()> {
        let done = self.net.write(packet).and_then(|()| self.net.flush());
        done.map_err(|_| ClientError::new(CR_SERVER_GONE_ERROR, &[]))
    }

    /// `cli_safe_read`: the next packet, or the error that it is
    fn read(&mut self) -> Answer<Vec<u8>> {
        match self.net.read() {
            Ok(packet) if packet.first() == Some(&255) => Err(error_of(&packet)),
            Ok(packet) if packet.is_empty() => Err(ClientError::new(CR_SERVER_LOST, &[])),
            Ok(packet) => Ok(packet),
            Err(NetError(ER_NET_PACKET_TOO_LARGE)) => Err(ClientError::new(CR_NET_PACKET_TOO_LARGE, &[])),
            // Nothing has come for `read_timeout`.
            Err(NetError(errno @ (ER_NET_READ_INTERRUPTED | ER_CLIENT_INTERACTION_TIMEOUT))) => Err(ClientError {
                errno: ER_NET_READ_INTERRUPTED,
                text: errors::error!(errno),
            }),
            Err(_) => Err(ClientError::new(CR_SERVER_LOST, &[])),
        }
    }

    /// `simple_command`, without an answer
    pub fn send_command(&mut self, command: EnumServerCommand, body: &[u8]) -> Answer<()> {
        self.net.new_transaction();
        let mut packet = Vec::with_capacity(body.len() + 1);
        packet.push(command as u8);
        packet.extend_from_slice(body);
        self.write(&packet)
    }

    /// `simple_command`, with the OK that it is answered with
    pub fn simple_command(&mut self, command: EnumServerCommand, body: &[u8]) -> Answer<()> {
        self.send_command(command, body)?;
        self.read().map(drop)
    }

    /// `mysql_real_query`, `mysql_store_result`: the rows of a statement; none if it has no result set.
    pub fn query(&mut self, query: &[u8]) -> Answer<Vec<Row>> {
        self.send_command(EnumServerCommand::Query, query)?;
        let packet = self.read()?;
        if packet[0] == 0 {
            return Ok(Vec::new());
        }
        let columns = PacketReader::new(&packet).length().ok_or_else(malformed)?;
        for _ in 0..columns {
            self.read()?;
        }
        let no_eof = self.capabilities & CLIENT_DEPRECATE_EOF != 0;
        if !no_eof {
            self.read()?;
        }
        let mut rows = Vec::new();
        loop {
            let packet = self.read()?;
            let most = if no_eof { MAX_PACKET_LENGTH } else { 9 };
            if packet[0] == 254 && packet.len() < most {
                return Ok(rows);
            }
            let mut r = PacketReader::new(&packet);
            let mut row = Vec::with_capacity(columns as usize);
            for _ in 0..columns {
                row.push(if r.left.first() == Some(&251) {
                    r.u8();
                    None
                } else {
                    Some(r.string().ok_or_else(malformed)?.to_vec())
                });
            }
            rows.push(row);
        }
    }

    /// `mysql_binlog_fetch`: the next event that the server sends; `None` when it has ended the stream.
    pub fn binlog_fetch(&mut self) -> Answer<Option<Vec<u8>>> {
        let packet = self.read()?;
        match packet[0] {
            254 if packet.len() < 9 => Ok(None),
            _ => Ok(Some(packet)),
        }
    }

    /// Gives the buffer of an event back for the next one.
    pub fn recycle(&mut self, packet: Vec<u8>) {
        self.net.recycle(packet);
    }
}

impl Drop for Mysql {
    /// `mysql_close`
    fn drop(&mut self) {
        let _ = self.send_command(EnumServerCommand::Quit, &[]);
        self.net.end();
        // The way to end the connection from elsewhere would keep it open.
        if let Some(shutdown) = self.shared.data().active_vio.take() {
            shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_greeting_and_the_proof_of_a_password() {
        // The first packet of a MySQL 9.7.4.
        let mut packet = b"\x0a9.7.4\0\x08\0\0\0abcdefgh\0\xff\xff\xff\x02\0\xff\xdf\x15".to_vec();
        packet.extend([0; 10]);
        packet.extend(b"ijklmnopqrst\0caching_sha2_password\0");
        let greeting = parse_greeting(&packet).unwrap();
        assert_eq!(greeting.version, "9.7.4");
        assert_eq!(greeting.scramble, b"abcdefghijklmnopqrst");
        assert_eq!(greeting.plugin, CACHING_SHA2);
        assert_ne!(greeting.capabilities & CLIENT_DEPRECATE_EOF, 0);
        // What the server does with the proof gives SHA256(password) again.
        let proof = sha256_scramble(b"secret", &greeting.scramble);
        let stored = sha256(&[&sha256(&[b"secret"])]);
        let mask = sha256(&[&stored, &greeting.scramble]);
        let stage1: Vec<u8> = proof.iter().zip(mask).map(|(a, b)| a ^ b).collect();
        assert_eq!(sha256(&[&stage1]), stored);
        assert!(parse_greeting(b"\x09").is_err());
    }
}
