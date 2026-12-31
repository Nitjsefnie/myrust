// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authentication.cc, sql/auth/sha2_password.cc, sql/sql_connect.cc
// (thd_init_client_charset).

//! The handshake, and the plugin `caching_sha2_password`. Missing: TLS and the RSA exchange (so a password that is not in
//! the cache passes on the Unix socket only), the other plugins, further factors, proxy users, resources of an account.

use crate::Server;
use crate::connection::default_zlib;
use crate::crypt_genhash::{CRYPT_SALT_LENGTH, my_crypt_genhash, sha256};
use errors::*;
use protocol::mysql_com::*;
use protocol::{CompressContext, CompressionAlgorithm, Protocol, VioType};
use session::charset::CollationId;
use session::security_ctx::SUPER_ACL;
use session::status_vars::GLOBAL_STATUS;
use session::system_variables::global_system_variables;
use session::{GLOBAL, Reported, SERVER_STATUS_AUTOCOMMIT, Thd};
use std::collections::HashMap;
use std::io::Read;
use std::sync::RwLock;

/// What the handshake needs of an `ACL_USER`.
#[derive(Clone, Debug)]
pub struct Account {
    pub user: Vec<u8>,
    /// The host as the account names it.
    pub host: Vec<u8>,
    pub plugin: String,
    /// `mysql.user.authentication_string`; empty is no password.
    pub auth_string: Vec<u8>,
    /// Global privileges, and dynamic ones in upper case, sorted.
    pub access: u64,
    pub dynamic: Vec<String>,
}

/// The accounts.
pub trait AclLookup: Send + Sync {
    /// `find_acl_user`: the first account in MySQL's order that fits. `host` is empty when the name is not known.
    fn find_acl_user(&self, user: &[u8], host: &[u8], ip: &[u8]) -> Option<Account>;
}

const CACHING_SHA2: &str = "caching_sha2_password";
const SHA2_DIGEST_LENGTH: usize = 32;
const FAST_AUTH_SUCCESS: u8 = 3;
const PERFORM_FULL_AUTHENTICATION: u8 = 4;

type Digest = [u8; SHA2_DIGEST_LENGTH];
/// `SHA2_password_cache`: SHA256(SHA256(password)) of the accounts that have proved it once.
static CACHE: RwLock<Option<HashMap<Vec<u8>, Digest>>> = RwLock::new(None);

/// Forgets an account, when its password changes or it is dropped; all of them for FLUSH PRIVILEGES (`None`).
pub fn forget_password(account: Option<(&[u8], &[u8])>) {
    let mut cache = CACHE.write().unwrap_or_else(|e| e.into_inner());
    match (account, cache.as_mut()) {
        (Some((user, host)), Some(cache)) => {
            cache.remove(&hash_key(user, host));
        }
        _ => *cache = None,
    }
}

fn hash_key(user: &[u8], host: &[u8]) -> Vec<u8> {
    [user, b"\0", host, b"\0"].concat()
}

/// `generate_user_salt`: 20 bytes, none of them zero or `$`.
fn generate_user_salt() -> std::io::Result<[u8; SCRAMBLE_LENGTH]> {
    let mut salt = [0; SCRAMBLE_LENGTH];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut salt)?;
    Ok(salt.map(|b| match b & 0x7F {
        b @ (0 | b'$') => b + 1,
        b => b,
    }))
}

/// `Validate_scramble`: the client sent XOR(SHA256(password), SHA256(SHA256(SHA256(password)), scramble)).
fn validate_scramble(reply: &Digest, stored: &Digest, scramble: &[u8]) -> bool {
    let mask = sha256(&[stored, scramble]);
    let mut stage1 = *reply;
    stage1.iter_mut().zip(mask).for_each(|(a, b)| *a ^= b);
    sha256(&[&stage1]) == *stored
}

/// `Caching_sha2_password::authenticate`: `$A$`, three hexadecimal digits of thousands of rounds, `$`, salt, digest.
fn password_fits(auth_string: &[u8], password: &[u8]) -> bool {
    let Some(rest) = auth_string.strip_prefix(b"$A$") else {
        return false;
    };
    let Some((rounds, rest)) = rest.split_at_checked(3) else {
        return false;
    };
    let rounds = std::str::from_utf8(rounds)
        .ok()
        .and_then(|r| u32::from_str_radix(r, 16).ok());
    let Some((Some(rounds), rest)) = rest.strip_prefix(b"$").map(|r| (rounds, r)) else {
        return false;
    };
    let Some((salt, digest)) = rest.split_at_checked(CRYPT_SALT_LENGTH) else {
        return false;
    };
    let given = my_crypt_genhash(password, salt, rounds * 1000);
    // No earlier end for a digest that begins right.
    given.len() == digest.len() && given.iter().zip(digest).fold(0, |d, (a, b)| d | a ^ b) == 0
}

/// How a handshake fails: with the error already reported, or refused (`login_failed_error`).
enum Failed {
    Reported(Reported),
    Denied { password_used: bool },
}

impl From<Reported> for Failed {
    fn from(r: Reported) -> Failed {
        Failed::Reported(r)
    }
}

struct Handshake<'a> {
    thd: &'a mut Thd,
    protocol: &'a mut Protocol,
    user: Vec<u8>,
    db: Vec<u8>,
    compress: Option<CompressContext>,
}

/// `acl_authenticate(COM_CONNECT)`: the session gets its account and database, or an error. Ends with the compression to
/// be used from then on; the caller sends the OK packet before.
pub fn acl_authenticate(
    thd: &mut Thd,
    protocol: &mut Protocol,
    server: &Server,
) -> Result<Option<CompressContext>, Reported> {
    let mut handshake = Handshake {
        thd,
        protocol,
        user: Vec::new(),
        db: Vec::new(),
        compress: None,
    };
    let account = handshake.authenticate(server);
    let Handshake { user, db, compress, .. } = handshake;
    thd.security_ctx.user = user;
    let account = match account {
        Ok(account) => account,
        Err(Failed::Reported(r)) => return Err(r),
        Err(Failed::Denied { password_used }) => {
            let ctx = &thd.security_ctx;
            let host = if ctx.host.is_empty() { &ctx.ip } else { &ctx.host }.clone();
            let user = ctx.user.clone();
            let used = text_in(if password_used { ER_YES } else { ER_NO }, thd.message_language);
            return Err(thd.my_error(ER_ACCESS_DENIED_ERROR, &[(&user).into(), (&host).into(), used.into()]));
        }
    };
    let ctx = &mut thd.security_ctx;
    ctx.priv_user = account.user;
    ctx.priv_host = account.host;
    ctx.master_access = account.access;
    ctx.dynamic = account.dynamic;
    let admin = ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CONNECTION_ADMIN");
    thd.publish_security_ctx();
    if GLOBAL.offline_mode.get() && !admin {
        return Err(thd.my_error(ER_SERVER_OFFLINE_MODE, &[]));
    }
    // check_restrictions_for_com_connect_command
    if !admin && GLOBAL_STATUS.connection_count.get() > GLOBAL.max_connections.get() {
        return Err(thd.my_error(ER_CON_COUNT_ERROR, &[]));
    }
    if !db.is_empty() {
        server.dispatcher.init_db(thd, &db)?;
    }
    thd.da().reset_status();
    thd.my_ok(0, 0, b"");
    Ok(compress)
}

impl Handshake<'_> {
    fn handshake_error(&mut self) -> Failed {
        self.thd.my_error(ER_HANDSHAKE_ERROR, &[]).into()
    }

    /// `caching_sha2_password_authenticate` with the first round of the handshake in it.
    fn authenticate(&mut self, server: &Server) -> Result<Account, Failed> {
        let Ok(scramble) = generate_user_salt() else {
            return Err(self.handshake_error());
        };
        self.send_server_handshake_packet(&scramble)?;
        let packet = self.read()?;
        let reply = self.parse_client_handshake_packet(&packet, &scramble)?;
        let ctx = &self.thd.security_ctx;
        let account = server.accounts.find_acl_user(&self.user, &ctx.host, &ctx.ip);
        let password_used = !matches!(reply[..], [] | [0]);
        let denied = Failed::Denied { password_used };
        if let Some(account) = &account
            && account.plugin != CACHING_SHA2
        {
            let args = [(&account.plugin).into()];
            return Err(self.thd.my_error(ER_PLUGIN_IS_NOT_LOADED, &args).into());
        }
        // An unknown user goes the same way as a known one, so that nobody learns which it is.
        let known = account.as_ref().map_or(&b""[..], |a| &a.auth_string);
        if !password_used {
            return account.filter(|a| a.auth_string.is_empty()).ok_or(denied);
        }
        let Ok(reply) = Digest::try_from(&reply[..]) else {
            return Err(denied);
        };
        let key = account.as_ref().map(|a| hash_key(&a.user, &a.host));
        let stored = key.as_ref().and_then(|k| {
            let cache = CACHE.read().unwrap_or_else(|e| e.into_inner());
            cache.as_ref()?.get(k).copied()
        });
        if stored.is_some_and(|s| validate_scramble(&reply, &s, &scramble)) {
            self.write(&[1, FAST_AUTH_SUCCESS])?;
            return account.ok_or(denied);
        }
        self.write(&[1, PERFORM_FULL_AUTHENTICATION])?;
        let answer = self.read()?;
        let secure = matches!(
            self.protocol.net.vio().map(|v| v.vio_type()),
            Some(VioType::Socket | VioType::Ssl)
        );
        // Over TCP the client asks for the RSA key now, which there is none of.
        if !secure {
            return Err(denied);
        }
        let password = answer.strip_suffix(b"\0").unwrap_or(&answer);
        if !password_fits(known, password) {
            return Err(denied);
        }
        if let Some(key) = key {
            let mut cache = CACHE.write().unwrap_or_else(|e| e.into_inner());
            cache
                .get_or_insert_default()
                .insert(key, sha256(&[&sha256(&[password])]));
        }
        account.ok_or(denied)
    }

    fn write(&mut self, packet: &[u8]) -> Result<(), Failed> {
        let done = self.protocol.net.write(packet).and_then(|()| self.protocol.net.flush());
        done.map_err(|e| Failed::Reported(e.report(self.thd)))
    }

    fn read(&mut self) -> Result<Vec<u8>, Failed> {
        self.protocol
            .net
            .read()
            .map_err(|e| Failed::Reported(e.report(self.thd)))
    }

    /// `send_server_handshake_packet`
    fn send_server_handshake_packet(&mut self, scramble: &[u8; SCRAMBLE_LENGTH]) -> Result<(), Failed> {
        let mut capabilities = CLIENT_BASIC_FLAGS;
        for name in self.server_compression() {
            match name.as_str() {
                "zlib" => capabilities |= CLIENT_COMPRESS,
                "zstd" => capabilities |= CLIENT_ZSTD_COMPRESSION_ALGORITHM,
                _ => {}
            }
        }
        self.protocol.set_client_capabilities(capabilities);
        let mut packet = vec![PROTOCOL_VERSION];
        packet.extend_from_slice(&GLOBAL.version.get().unwrap_or(session::Str::Static("")));
        packet.push(0);
        packet.extend_from_slice(&self.thd.shared.thread_id.to_le_bytes());
        packet.extend_from_slice(&scramble[..AUTH_PLUGIN_DATA_PART_1_LENGTH]);
        packet.push(0);
        packet.extend_from_slice(&(capabilities as u16).to_le_bytes());
        packet.push(global_system_variables().collation_server.0 as u8);
        packet.extend_from_slice(&(SERVER_STATUS_AUTOCOMMIT as u16).to_le_bytes());
        packet.extend_from_slice(&((capabilities >> 16) as u16).to_le_bytes());
        packet.push(SCRAMBLE_LENGTH as u8 + 1);
        packet.extend_from_slice(&[0; 10]);
        packet.extend_from_slice(&scramble[AUTH_PLUGIN_DATA_PART_1_LENGTH..]);
        packet.push(0);
        packet.extend_from_slice(CACHING_SHA2.as_bytes());
        packet.push(0);
        self.write(&packet)
    }

    /// `parse_compression_algorithms_list(opt_protocol_compression_algorithms)`
    fn server_compression(&self) -> Vec<String> {
        let list = GLOBAL.protocol_compression_algorithms.get();
        let list = String::from_utf8_lossy(list.as_deref().unwrap_or(b"")).to_ascii_lowercase();
        list.split(',').map(|n| n.trim().to_string()).collect()
    }

    /// `parse_client_handshake_packet`: user, database, attributes, compression; returns the plugin's answer.
    fn parse_client_handshake_packet(&mut self, packet: &[u8], scramble: &[u8]) -> Result<Vec<u8>, Failed> {
        let Some((charset, reply, plugin, level)) = self.take_apart(packet) else {
            return Err(self.handshake_error());
        };
        self.thd_init_client_charset(charset)?;
        self.pick_compression(level)?;
        if !self.protocol.has_client_capability(CLIENT_PLUGIN_AUTH) {
            return Err(self.thd.my_error(ER_NOT_SUPPORTED_AUTH_MODE, &[]).into());
        }
        if plugin.eq_ignore_ascii_case(CACHING_SHA2.as_bytes()) {
            return Ok(reply);
        }
        // send_plugin_request_packet: the client began with another plugin.
        let request = [&[254], CACHING_SHA2.as_bytes(), b"\0", scramble, b"\0"].concat();
        self.write(&request)?;
        self.read()
    }

    #[allow(clippy::type_complexity)]
    fn take_apart(&mut self, packet: &[u8]) -> Option<(u16, Vec<u8>, Vec<u8>, Option<u8>)> {
        let mut p = PacketReader::new(packet);
        let short = p.u16()?;
        // A client from before 4.1 has no plugins, and none of MySQL's own is that old. TLS is not offered.
        if u32::from(short) & CLIENT_PROTOCOL_41 == 0 || u32::from(short) & CLIENT_SSL != 0 {
            return None;
        }
        let capabilities = u32::from(p.u16()?) << 16 | u32::from(short);
        let offered = self.protocol.get_client_capabilities();
        self.protocol.set_client_capabilities(capabilities);
        // The largest packet of the client, which nobody asks for.
        p.u32()?;
        let charset = p.u8()?;
        p.bytes(23)?;
        self.user = p.c_string()?.to_vec();
        self.user.truncate(USERNAME_LENGTH);
        if let [b'\'', inner @ .., b'\''] = &self.user[..] {
            self.user = inner.to_vec();
        }
        let reply = if capabilities & CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA != 0 {
            p.string()?
        } else {
            let n = p.u8()?;
            p.bytes(n.into())?
        };
        if capabilities & CLIENT_CONNECT_WITH_DB != 0 {
            self.db = p.c_string()?.to_vec();
            self.db.truncate(NAME_LEN);
        }
        let plugin = p.c_string().unwrap_or(b"").to_vec();
        if capabilities & CLIENT_CONNECT_ATTRS != 0 {
            let attributes = p.string().filter(|a| a.len() <= 65535)?;
            self.thd.connection_attributes = attributes.to_vec();
        }
        // The compression that both can.
        let both = capabilities & offered;
        let level = match () {
            () if both & CLIENT_COMPRESS != 0 => {
                self.compress = Some(default_zlib());
                None
            }
            () if both & CLIENT_ZSTD_COMPRESSION_ALGORITHM != 0 => Some(p.u8()?),
            () => None,
        };
        Some((charset.into(), reply.to_vec(), plugin, level))
    }

    fn pick_compression(&mut self, zstd_level: Option<u8>) -> Result<(), Failed> {
        if let Some(level) = zstd_level {
            if !(1..=22).contains(&level) {
                let args = ["zstd".into()];
                return Err(self.thd.my_error(ER_WRONG_COMPRESSION_LEVEL_CLIENT, &args).into());
            }
            self.compress = Some(CompressContext {
                algorithm: CompressionAlgorithm::Zstd,
                level: level.into(),
            });
        }
        let list = self.server_compression();
        let optional = list.iter().any(|n| n == "uncompressed" || n.is_empty());
        if self.compress.is_none() && !optional {
            let args = ["uncompressed".into()];
            return Err(self.thd.my_error(ER_WRONG_COMPRESSION_ALGORITHM_CLIENT, &args).into());
        }
        Ok(())
    }

    /// `thd_init_client_charset`
    fn thd_init_client_charset(&mut self, number: u16) -> Result<(), Failed> {
        let vars = global_system_variables();
        let (client, connection, results) = (
            vars.character_set_client,
            vars.collation_connection,
            vars.character_set_results,
        );
        drop(vars);
        let given = CollationId(number);
        let own = given.get().is_none() || given == client;
        let used = if own { client } else { given };
        if let Some(cs) = used.get()
            && cs.mbminlen != 1
        {
            let args = ["character_set_client".into(), cs.csname.into()];
            return Err(self.thd.my_error(ER_WRONG_VALUE_FOR_VAR, &args).into());
        }
        let vars = &mut self.thd.variables;
        vars.character_set_client = used;
        vars.collation_connection = if own { connection } else { given };
        vars.character_set_results = if own { results } else { given };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_as_the_server_stores_them() {
        // CREATE USER … IDENTIFIED BY 'Password1' on MySQL 9.7.4.
        let real = "244124303041246703347C2778184D6B3647510B084F717D140E0B4A647455426B37346162432F37646231666B6E6C67\
                    71756C4747497A665036566E7A41705633312E416E41";
        let bytes: Vec<u8> = (0..real.len() / 2)
            .map(|i| u8::from_str_radix(&real[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        assert!(password_fits(&bytes, b"Password1"));
        assert!(!password_fits(&bytes, b"password1"));
        assert!(!password_fits(b"", b"Password1"));
    }
}
