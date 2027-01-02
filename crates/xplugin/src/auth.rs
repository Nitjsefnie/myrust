// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/account_verification_handler.cc, plugin/x/src/auth_plain.cc, plugin/x/src/auth_challenge_response.h,
// plugin/x/src/auth_legacy.cc, plugin/x/src/cache_based_verification.cc, plugin/x/src/challenge_response_verification.cc,
// plugin/x/src/sha2_plain_verification.cc, plugin/x/src/sha256_password_cache.cc, plugin/x/src/sql_user_require.cc,
// plugin/x/src/server/authentication_container.cc.

//! How a client proves who it is. `PLAIN` sends the password, where nobody else can read it. `SHA256_MEMORY` proves that the client knows it,
//! for an account that has sent it once by `PLAIN`: only then the server knows what to compare with. `MYSQL41` is refused, politely.

use crate::client::Client;
use crate::session::Session;
use crate::sql_data_context::SqlDataContext;
use crate::xpl_error::*;
use auth::plugins::{add_forget_password, find};
use errors::*;
use parking_lot::RwLock;
use protocol::mysql_com::SCRAMBLE_LENGTH;
use session::sql_plugin::find_plugin;
use session::{SERVER_STATUS_IN_TRANS, SslInfo};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::io::Read;

type Digest = [u8; 32];

fn sha256(parts: &[&[u8]]) -> Digest {
    let mut digest = Sha256::new();
    parts.iter().for_each(|part| digest.update(part));
    digest.finalize().into()
}

/// `SHA256_password_cache`: SHA256(SHA256(password)) by account. Without the plugin `mysqlx_cache_cleaner`, which empties it when an account
/// changes, it takes nothing.
static CACHE: RwLock<Option<HashMap<(Vec<u8>, Vec<u8>), Digest>>> = RwLock::new(None);

fn create_hash(password: &[u8]) -> Digest {
    sha256(&[&sha256(&[password])])
}

fn cached(user: &[u8], host: &[u8]) -> Option<Digest> {
    let cache = CACHE.read();
    cache.as_ref()?.get(&(user.to_vec(), host.to_vec())).copied()
}

fn remember(user: &[u8], host: &[u8], password: &[u8]) {
    if let Some(cache) = CACHE.write().as_mut() {
        cache.insert((user.to_vec(), host.to_vec()), create_hash(password));
    }
}

/// `audit_cache_clean_event_notify`
fn forget(account: Option<(&[u8], &[u8])>) {
    let mut cache = CACHE.write();
    let Some(cache) = cache.as_mut() else { return };
    match account {
        Some((user, host)) => drop(cache.remove(&(user.to_vec(), host.to_vec()))),
        None => cache.clear(),
    }
}

/// `Module_cache::initialize`
pub fn initialize() {
    if find_plugin("mysqlx_cache_cleaner").is_some_and(|plugin| plugin.is_active()) {
        *CACHE.write() = Some(HashMap::new());
        add_forget_password(forget);
    }
}

/// `get_authentication_mechanisms`, without the one that is refused
pub fn mechanisms_for(is_secure: bool) -> impl Iterator<Item = &'static str> {
    let all = [("PLAIN", true), ("SHA256_MEMORY", false)];
    all.into_iter()
        .filter(move |(_, needs_security)| is_secure || !needs_security)
        .map(|(name, _)| name)
}

enum Mechanism {
    Plain,
    Sha256Memory,
    Mysql41,
}

/// `Authentication`: a login that has begun
pub struct Authentication {
    mechanism: Mechanism,
    salt: [u8; SCRAMBLE_LENGTH],
    /// `Authentication_info`
    pub tried_account_name: Vec<u8>,
    pub was_using_password: bool,
}

pub enum Response {
    Succeeded,
    Failed(ErrorCode),
    /// The client has to answer this.
    Ongoing(Vec<u8>),
}

/// `generate_user_salt`: the last byte is a zero, the others are none and no `$`.
fn generate_salt() -> Result<[u8; SCRAMBLE_LENGTH]> {
    let mut salt = [0; SCRAMBLE_LENGTH];
    let random = &mut salt[..SCRAMBLE_LENGTH - 1];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(random));
    read.map_err(|e| ErrorCode::new(ER_X_SERVICE_ERROR, e.to_string()))?;
    for byte in random {
        *byte &= 0x7F;
        if matches!(*byte, 0 | b'$') {
            *byte += 1;
        }
    }
    Ok(salt)
}

/// `parse_sasl_message`: database, account and password, with a zero between them.
fn parse_sasl_message(message: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    if message.is_empty() {
        return None;
    }
    let mut left = message;
    let mut next = || {
        if left.is_empty() {
            return Some(left);
        }
        let end = left.iter().position(|c| *c == 0)?;
        let part = &left[..end];
        left = &left[end + 1..];
        Some(part)
    };
    let (schema, account) = (next()?, next()?);
    Some((schema, account, left))
}

impl Authentication {
    /// `get_auth_handler`, `handle_start`
    pub fn start(mechanism: &[u8], is_secure: bool) -> Result<Option<Authentication>> {
        let mechanism = match mechanism {
            b"PLAIN" if is_secure => Mechanism::Plain,
            b"SHA256_MEMORY" => Mechanism::Sha256Memory,
            b"MYSQL41" => Mechanism::Mysql41,
            _ => return Ok(None),
        };
        Ok(Some(Authentication {
            mechanism,
            salt: generate_salt()?,
            tried_account_name: Vec::new(),
            was_using_password: false,
        }))
    }

    pub fn handle_start(&mut self, client: &mut Client, session: &mut Session, data: &[u8]) -> Response {
        match self.mechanism {
            Mechanism::Plain => self.authenticate(client, session, data),
            _ => Response::Ongoing(self.salt.to_vec()),
        }
    }

    pub fn handle_continue(&mut self, client: &mut Client, session: &mut Session, data: &[u8]) -> Response {
        match self.mechanism {
            Mechanism::Sha256Memory => self.authenticate(client, session, data),
            _ => {
                self.note_account(data);
                Response::Failed(ErrorCode::access_denied())
            }
        }
    }

    fn note_account<'a>(&mut self, data: &'a [u8]) -> Option<(&'a [u8], &'a [u8], &'a [u8])> {
        let (schema, account, password) = parse_sasl_message(data)?;
        self.tried_account_name = account.to_vec();
        self.was_using_password = !password.is_empty();
        Some((schema, account, password))
    }

    /// `Account_verification_handler::authenticate`
    fn authenticate(&mut self, client: &mut Client, session: &mut Session, data: &[u8]) -> Response {
        let Some((schema, account, password)) = self.note_account(data).filter(|(_, account, _)| !account.is_empty())
        else {
            return Response::Failed(ErrorCode::access_denied());
        };
        match session.sql.authenticate(client, self, account, schema, password) {
            Ok(()) => {
                if session.sql.password_expired {
                    client.proto().send_notice_account_expired();
                }
                Response::Succeeded
            }
            Err(error) => Response::Failed(error),
        }
    }

    /// `verify_authentication_string`
    fn verify_password(&self, user: &[u8], host: &[u8], given: &[u8], record: &Record, may_remember: bool) -> bool {
        if !matches!(self.mechanism, Mechanism::Plain) {
            let (Some(stored), Some(given)) = (cached(user, host), from_hex(given)) else {
                return false;
            };
            return validate_scramble(&given, &stored, &self.salt);
        }
        if cached(user, host) == Some(create_hash(given)) {
            return true;
        }
        let fits = find(&record.plugin)
            .is_some_and(|plugin| (plugin.compare_password_with_hash)(&record.authentication_string, given));
        if fits && may_remember {
            remember(user, host, given);
        }
        fits
    }

    /// `verify_account`. `user` and `host` are those of the account.
    pub fn verify_account(
        &self,
        client: &Client,
        sql: &mut SqlDataContext,
        user: &[u8],
        host: &[u8],
        password: &[u8],
    ) -> Result {
        let record = Record::read(sql, user, host)?;
        let is_sha2 = record.plugin == b"caching_sha2_password";
        // `mysql_native_password`, which the C++ knows, is no plugin of this server any more.
        let is_known = is_sha2 || record.plugin == b"sha256_password";
        if matches!(self.mechanism, Mechanism::Plain) && !is_known {
            return Err(ErrorCode::access_denied());
        }
        let is_compliant = match &record.enforced_format {
            Some(format) if is_sha2 => is_cache2_password_compliant(format, &record.authentication_string),
            _ => true,
        };
        if !self.verify_password(user, host, password, &record, is_compliant) {
            return Err(ErrorCode::access_denied());
        }
        if record.is_account_locked {
            let host = client.shared.host.lock().clone();
            return Err(sql_error!(ER_ACCOUNT_HAS_BEEN_LOCKED, &self.tried_account_name, &host));
        }
        if record.is_offline_mode_and_not_super_user {
            return Err(sql_error!(ER_SERVER_OFFLINE_MODE));
        }
        if record.is_password_expired || !is_compliant {
            let error = sql_error!(ER_MUST_CHANGE_PASSWORD_LOGIN);
            return Err(match record.disconnect_on_expired_password {
                true => error.fatal(),
                false => error,
            });
        }
        if record.require_secure_transport && !client.shared.is_secure() {
            return Err(sql_error!(ER_SECURE_TRANSPORT_REQUIRED));
        }
        match record.require.is_met(client.shared.ssl().as_ref()) {
            true => Ok(()),
            false => Err(ErrorCode::access_denied()),
        }
    }
}

fn from_hex(text: &[u8]) -> Option<Digest> {
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut bytes = [0; 32];
    if text.len() != 2 * bytes.len() {
        return None;
    }
    for (byte, pair) in bytes.iter_mut().zip(text.chunks(2)) {
        *byte = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(bytes)
}

/// `Validate_scramble`: the client sent XOR(SHA256(password), SHA256(SHA256(SHA256(password)), salt)).
fn validate_scramble(given: &Digest, stored: &Digest, salt: &[u8]) -> bool {
    let mask = sha256(&[stored, salt]);
    let mut stage1 = *given;
    stage1.iter_mut().zip(mask).for_each(|(a, b)| *a ^= b);
    sha256(&[&stage1]) == *stored
}

/// `is_cache2_password_compliant`
fn is_cache2_password_compliant(format: &[u8], stored: &[u8]) -> bool {
    let mut parts = stored.split(|c| *c == b'$');
    let digest_type = parts.nth(1).and_then(|part| part.first());
    match format {
        b"CRYPT5" => digest_type == Some(&b'A'),
        b"PBKDF2_SHA512" => digest_type == Some(&b'B'),
        _ => false,
    }
}

/// `Sql_user_require`
struct UserRequire {
    ssl_type: Vec<u8>,
    cipher: Vec<u8>,
    issuer: Vec<u8>,
    subject: Vec<u8>,
}

impl UserRequire {
    /// `validate`. A certificate that the client has shown was checked when it connected.
    fn is_met(&self, ssl: Option<&SslInfo>) -> bool {
        let peer = ssl.and_then(|ssl| ssl.peer.as_ref());
        let is =
            |wanted: &[u8], got: Option<&String>| wanted.is_empty() || got.is_some_and(|got| got.as_bytes() == wanted);
        match &self.ssl_type[..] {
            b"" => true,
            b"ANY" => ssl.is_some(),
            b"X509" => peer.is_some(),
            b"SPECIFIED" => {
                peer.is_some()
                    && is(&self.cipher, ssl.map(|ssl| &ssl.cipher))
                    && is(&self.issuer, peer.map(|peer| &peer.0))
                    && is(&self.subject, peer.map(|peer| &peer.1))
            }
            _ => false,
        }
    }
}

/// `Account_record`
struct Record {
    require_secure_transport: bool,
    authentication_string: Vec<u8>,
    plugin: Vec<u8>,
    is_account_locked: bool,
    is_password_expired: bool,
    disconnect_on_expired_password: bool,
    is_offline_mode_and_not_super_user: bool,
    require: UserRequire,
    enforced_format: Option<Vec<u8>>,
}

impl Record {
    /// `get_account_record`
    fn read(sql: &mut SqlDataContext, user: &[u8], host: &[u8]) -> Result<Record> {
        let mut qb = sql.query_string_builder();
        qb.put(
            "/* xplugin authentication */ SELECT /*+ SET_VAR(SQL_MODE = 'TRADITIONAL') */ @@require_secure_transport, \
             `authentication_string`, `plugin`, (`account_locked`='Y') as is_account_locked, (`password_expired`!='N') as \
             `is_password_expired`, @@disconnect_on_expired_password as `disconnect_on_expired_password`, @@offline_mode \
             and (`Super_priv`='N') as `is_offline_mode_and_not_super_user`, `ssl_type`, `ssl_cipher`, `x509_issuer`, \
             `x509_subject`, IF(@@caching_sha2_password_enforce_storage_format,@@caching_sha2_password_storage_format,NULL) \
             AS result FROM mysql.user WHERE ",
        )
        .quote_string(user)
        .put(" = `user` AND ")
        .quote_string(host)
        .put(" = `host`");
        let result = sql.query(qb.get())?;
        if result.rows.len() != 1 {
            return Err(ErrorCode::new(ER_NO_SUCH_USER, "Invalid user or password"));
        }
        let mut row = result.row(0)?;
        let text = |value: Option<&[u8]>| value.unwrap_or_default().to_vec();
        let record = Record {
            require_secure_transport: row.bool()?,
            authentication_string: text(row.string()?),
            plugin: text(row.string()?),
            is_account_locked: row.bool()?,
            is_password_expired: row.bool()?,
            disconnect_on_expired_password: row.bool()?,
            is_offline_mode_and_not_super_user: row.bool()?,
            require: UserRequire {
                ssl_type: text(row.string()?),
                cipher: text(row.string()?),
                issuer: text(row.string()?),
                subject: text(row.string()?),
            },
            enforced_format: row.string()?.map(<[u8]>::to_vec),
        };
        if result.info.server_status & SERVER_STATUS_IN_TRANS != 0 {
            sql.query(b"COMMIT")?;
        }
        Ok(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_client_sends() {
        let parse = parse_sasl_message;
        assert_eq!(parse(b"db\0user\0pass"), Some((&b"db"[..], &b"user"[..], &b"pass"[..])));
        assert_eq!(parse(b"\0user\0"), Some((&b""[..], &b"user"[..], &b""[..])));
        assert_eq!(parse(b"\0user\0a\0b"), Some((&b""[..], &b"user"[..], &b"a\0b"[..])));
        assert_eq!(parse(b"db\0"), Some((&b"db"[..], &b""[..], &b""[..])));
        assert_eq!(parse(b"\0user"), None);
        assert_eq!(parse(b""), None);
    }

    #[test]
    fn a_scramble_proves_the_password() {
        let (salt, stored) = ([7; SCRAMBLE_LENGTH], create_hash(b"secret"));
        let answer = |password: &[u8]| {
            let stage1 = sha256(&[password]);
            let mut mask = sha256(&[&sha256(&[&stage1]), &salt]);
            mask.iter_mut().zip(stage1).for_each(|(a, b)| *a ^= b);
            mask
        };
        assert!(validate_scramble(&answer(b"secret"), &stored, &salt));
        assert!(!validate_scramble(&answer(b"other"), &stored, &salt));
        assert!(from_hex(b"00").is_none() && from_hex(&[b'g'; 64]).is_none());
        assert_eq!(from_hex(&b"0aF1".repeat(16)).map(|d| (d[0], d[1])), Some((0x0A, 0xF1)));
    }
}
