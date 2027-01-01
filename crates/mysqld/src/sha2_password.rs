// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sha2_password.cc, sql/auth/sql_authentication.cc (sha256_password).

//! The passwords that `mysql.user` keeps: `$A$005$` with SHA-256 or `$B$005$` with PBKDF2 for `caching_sha2_password`, `$5$` for
//! `sha256_password`. And those that an account has proved once, in memory.

use crate::crypt_genhash::{CRYPT_SALT_LENGTH, my_crypt_genhash, sha256};
use auth::plugins::{Plugin, register, set_forget_password};
use error_log::{WARNING_LEVEL, log_plugin_message};
use errors::{ER_SERVER_WARN_DEPRECATED, ER_UNKNOWN_ERROR};
use mysys::base64::base64_encode;
use mysys::random_bytes;
use protocol::mysql_com::SCRAMBLE_LENGTH;
use session::{GLOBAL, Reported, Thd};
use sha2::{Digest as _, Sha512};
use std::collections::HashMap;
use std::sync::RwLock;

pub const CACHING_SHA2: &str = "caching_sha2_password";
pub const SHA2_DIGEST_LENGTH: usize = 32;
/// `CACHING_SHA2_PASSWORD_MAX_PASSWORD_LENGTH`
const MAX_PASSWORD_LENGTH: usize = 256;
const SHA256_DIGEST_LENGTH: usize = 43;
const PBKDF2_DIGEST_LENGTH: usize = 88;
/// `ITERATION_MULTIPLIER`
const ITERATION_MULTIPLIER: u32 = 1000;

pub type Digest = [u8; SHA2_DIGEST_LENGTH];
/// `SHA2_password_cache`: SHA256(SHA256(password)) of the accounts that have proved it once, of both of their passwords.
static CACHE: RwLock<Option<HashMap<Vec<u8>, [Option<Digest>; 2]>>> = RwLock::new(None);

pub fn hash_key(user: &[u8], host: &[u8]) -> Vec<u8> {
    [user, b"\0", host, b"\0"].concat()
}

pub fn cached(key: &[u8]) -> [Option<Digest>; 2] {
    let cache = CACHE.read().unwrap_or_else(|e| e.into_inner());
    cache.as_ref().and_then(|c| c.get(key).copied()).unwrap_or_default()
}

/// The account has proved its first or its second password.
pub fn remember(key: Vec<u8>, which: usize, password: &[u8]) {
    let mut cache = CACHE.write().unwrap_or_else(|e| e.into_inner());
    cache.get_or_insert_default().entry(key).or_default()[which] = Some(sha256(&[&sha256(&[password])]));
}

fn forget_password(account: Option<(&[u8], &[u8])>) {
    let mut cache = CACHE.write().unwrap_or_else(|e| e.into_inner());
    match (account, cache.as_mut()) {
        (Some((user, host)), Some(cache)) => {
            cache.remove(&hash_key(user, host));
        }
        _ => *cache = None,
    }
}

/// `generate_user_salt`: 20 bytes, none of them zero or `$`.
pub fn generate_user_salt() -> std::io::Result<[u8; SCRAMBLE_LENGTH]> {
    let salt = random_bytes::<SCRAMBLE_LENGTH>()?;
    Ok(salt.map(|b| match b & 0x7F {
        b @ (0 | b'$') => b + 1,
        b => b,
    }))
}

/// `PKCS5_PBKDF2_HMAC` with SHA-512, one block of 64 bytes, as Base64
fn pbkdf2(password: &[u8], salt: &[u8], rounds: u32) -> Vec<u8> {
    let mut key = [0; 128];
    if password.len() > key.len() {
        key[..64].copy_from_slice(&Sha512::digest(password));
    } else {
        key[..password.len()].copy_from_slice(password);
    }
    let keyed = |pad: u8| Sha512::new_with_prefix(key.map(|b| b ^ pad));
    let (inner, outer) = (keyed(0x36), keyed(0x5C));
    let hmac = |parts: &[&[u8]]| {
        let (mut i, mut o) = (inner.clone(), outer.clone());
        parts.iter().for_each(|p| i.update(p));
        o.update(i.finalize());
        o.finalize()
    };
    let mut block = hmac(&[salt, &1u32.to_be_bytes()]);
    let mut result = block;
    for _ in 1..rounds {
        block = hmac(&[&block]);
        result.iter_mut().zip(block).for_each(|(r, b)| *r ^= b);
    }
    let mut out = Vec::with_capacity(PBKDF2_DIGEST_LENGTH);
    base64_encode(&result, &mut out);
    out
}

/// `Caching_sha2_password::deserialize`
struct Stored<'a> {
    digest_type: u8,
    rounds: u32,
    salt: &'a [u8],
    digest: &'a [u8],
}

fn deserialize(text: &[u8]) -> Option<Stored<'_>> {
    let [b'$', digest_type @ (b'A' | b'B'), b'$', a, b, c, b'$', rest @ ..] = text else {
        return None;
    };
    let rounds = std::str::from_utf8(&[*a, *b, *c])
        .ok()
        .and_then(|r| u32::from_str_radix(r, 16).ok())?;
    let (salt, digest) = rest.split_at_checked(CRYPT_SALT_LENGTH)?;
    let length = if *digest_type == b'A' {
        SHA256_DIGEST_LENGTH
    } else {
        PBKDF2_DIGEST_LENGTH
    };
    (rounds != 0 && digest.len() == length).then_some(Stored {
        digest_type: *digest_type,
        rounds: rounds * ITERATION_MULTIPLIER,
        salt,
        digest,
    })
}

fn digest_of(digest_type: u8, password: &[u8], salt: &[u8], rounds: u32) -> Vec<u8> {
    match digest_type {
        b'A' => my_crypt_genhash(password, salt, rounds),
        _ => pbkdf2(password, salt, rounds),
    }
}

/// Looks at every byte, wherever the first difference is.
fn is_same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (a, b)| d | a ^ b) == 0
}

/// `compare_caching_sha2_password_with_hash`
pub fn password_fits(auth_string: &[u8], password: &[u8]) -> bool {
    if password.len() > MAX_PASSWORD_LENGTH {
        return false;
    }
    if auth_string.is_empty() {
        return password.is_empty();
    }
    let stored = deserialize(auth_string);
    stored.is_some_and(|s| is_same(&digest_of(s.digest_type, password, s.salt, s.rounds), s.digest))
}

fn no_random_bytes(thd: &mut Thd, error: &std::io::Error) -> Reported {
    thd.my_message(ER_UNKNOWN_ERROR, error.to_string().into_bytes())
}

/// `caching_sha2_password_generate`
fn generate(thd: &mut Thd, password: &[u8]) -> Result<Vec<u8>, Reported> {
    if password.is_empty() {
        return Ok(Vec::new());
    }
    let salt = generate_user_salt().map_err(|e| no_random_bytes(thd, &e))?;
    let digest_type = if GLOBAL.caching_sha2_password_storage_format.get() == 0 {
        b'A'
    } else {
        b'B'
    };
    let rounds = GLOBAL
        .caching_sha2_password_digest_rounds
        .get()
        .div_ceil(ITERATION_MULTIPLIER);
    let mut out = [
        b"$",
        &[digest_type][..],
        b"$",
        format!("{rounds:03X}$").as_bytes(),
        &salt,
    ]
    .concat();
    out.extend(digest_of(digest_type, password, &salt, rounds * ITERATION_MULTIPLIER));
    Ok(out)
}

fn has_right_length(password: &[u8]) -> bool {
    password.len() <= MAX_PASSWORD_LENGTH
}

static CACHING_SHA2_PASSWORD: Plugin = Plugin {
    name: CACHING_SHA2,
    is_password: has_right_length,
    generate_authentication_string: generate,
    validate_authentication_string: |text| text.is_empty() || deserialize(text).is_some(),
    compare_password_with_hash: password_fits,
    uses_internal_storage: true,
};

/// `sha256_password`: `$5$`, salt, `$`, digest, of 5000 rounds.
pub fn sha256_fits(auth_string: &[u8], password: &[u8]) -> bool {
    if auth_string.is_empty() {
        return password.is_empty();
    }
    let Some((salt, digest)) = auth_string
        .strip_prefix(b"$5$")
        .and_then(|r| r.split_at_checked(CRYPT_SALT_LENGTH))
    else {
        return false;
    };
    let digest = digest.strip_prefix(b"$").unwrap_or_default();
    is_same(&my_crypt_genhash(password, salt, 5000), digest)
}

pub const SHA256_PASSWORD: &str = "sha256_password";

/// Said whenever the plugin is asked
pub fn warn_of_sha256_password() {
    let args = [SHA256_PASSWORD.into(), CACHING_SHA2.into()];
    log_plugin_message(WARNING_LEVEL, ER_SERVER_WARN_DEPRECATED, SHA256_PASSWORD, &args);
}

static SHA256_PASSWORD_PLUGIN: Plugin = Plugin {
    name: SHA256_PASSWORD,
    is_password: has_right_length,
    generate_authentication_string: |thd, password| {
        warn_of_sha256_password();
        if password.is_empty() {
            return Ok(Vec::new());
        }
        let salt = generate_user_salt().map_err(|e| no_random_bytes(thd, &e))?;
        Ok([b"$5$", &salt[..], b"$", &my_crypt_genhash(password, &salt, 5000)].concat())
    },
    validate_authentication_string: |text| {
        let length = 3 + CRYPT_SALT_LENGTH + 1 + SHA256_DIGEST_LENGTH;
        text.is_empty() || text.starts_with(b"$5$") && text.len() == length
    },
    compare_password_with_hash: sha256_fits,
    uses_internal_storage: true,
};

/// The program's own plugins.
pub fn init() {
    register(&CACHING_SHA2_PASSWORD);
    register(&SHA256_PASSWORD_PLUGIN);
    set_forget_password(forget_password);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        let byte = |i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        (0..hex.len() / 2).map(byte).collect()
    }

    #[test]
    fn passwords_as_the_server_stores_them() {
        // CREATE USER … IDENTIFIED BY 'Password1' on MySQL 9.7.4.
        let real = bytes(
            "244124303041246703347C2778184D6B3647510B084F717D140E0B4A647455426B37346162432F37646231666B6E6C67\
             71756C4747497A665036566E7A41705633312E416E41",
        );
        assert!(password_fits(&real, b"Password1"));
        assert!(!password_fits(&real, b"password1"));
        assert!(!password_fits(b"", b"Password1"));
        // RFC 7914's vector of the same kind for SHA-512: PBKDF2-HMAC-SHA-512 of "password", "salt", 1 round.
        let mut known = Vec::new();
        base64_encode(
            &bytes(
                "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252c02d470a285a0501bad999bfe943c08f\
                 050235d7d68b1da55e63f73b60a57fce",
            ),
            &mut known,
        );
        assert_eq!(pbkdf2(b"password", b"salt", 1), known);
    }
}
