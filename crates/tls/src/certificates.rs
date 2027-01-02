// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authentication.cc (do_auto_cert_generation, generate_key and its like, RSA_Cipher_ctx), and what it
// takes from OpenSSL: X509_sign, X509_NAME_oneline, PEM_read_bio_X509.

//! The keys and certificates that the server makes for itself in an empty data directory, and what it reads in a certificate.

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use mysys::random_bytes;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey};
use rsa::rand_core::{Infallible, TryCryptoRng, TryRng};
use rsa::traits::{PrivateKeyParts, PublicKeyParts};
use rsa::{Oaep, Pkcs1v15Sign, PrivateKey, PublicKey};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, SubjectPublicKeyInfoDer};
use session::{GLOBAL, SysStr};
use sha2::Digest;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const CA_CERT: &str = "ca.pem";
const CA_KEY: &str = "ca-key.pem";
pub const SERVER_CERT: &str = "server-cert.pem";
pub const SERVER_KEY: &str = "server-key.pem";
const CLIENT_CERT: &str = "client-cert.pem";
const CLIENT_KEY: &str = "client-key.pem";
pub const PRIVATE_KEY: &str = "private_key.pem";
pub const PUBLIC_KEY: &str = "public_key.pem";

/// `MYSQL_SERVER_VERSION`
const SERVER_VERSION: &str = "9.7.4";
const KEY_BITS: usize = 2048;
const VALID_SECONDS: u64 = 60 * 60 * 24 * 365 * 10;

/// The random numbers of the operating system
struct SystemRandom;

fn random<const N: usize>() -> [u8; N] {
    random_bytes().expect("the system has random numbers")
}

impl TryRng for SystemRandom {
    type Error = Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(u32::from_le_bytes(random()))
    }
    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        Ok(u64::from_le_bytes(random()))
    }
    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), Infallible> {
        for part in out.chunks_mut(32) {
            part.copy_from_slice(&random::<32>()[..part.len()]);
        }
        Ok(())
    }
}

impl TryCryptoRng for SystemRandom {}

// DER

const INTEGER: u8 = 2;
const BOOLEAN: u8 = 1;
const OCTET_STRING: u8 = 4;
const BIT_STRING: u8 = 3;
const NULL: u8 = 5;
const OID: u8 = 6;
const UTF8_STRING: u8 = 12;
const UTC_TIME: u8 = 23;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const COMMON_NAME: &[u8] = &[0x55, 4, 3];
pub(crate) const SUBJECT_ALT_NAME: &[u8] = &[0x55, 29, 17];
const BASIC_CONSTRAINTS: &[u8] = &[0x55, 29, 19];
const SHA256_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 1, 11];

fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let content = parts.concat();
    let length = content.len().to_be_bytes();
    let length = &length[length.iter().position(|&b| b != 0).unwrap_or(length.len() - 1)..];
    let mut out = vec![tag];
    if content.len() > 127 {
        out.push(0x80 | length.len() as u8);
    }
    out.extend_from_slice(length);
    out.extend(content);
    out
}

/// One element at the start of `from`: its tag and content; `from` goes on behind it.
fn element<'a>(from: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let (&[tag, first], mut rest) = from.split_first_chunk()?;
    let mut length = usize::from(first);
    if first > 0x80 {
        let (bytes, behind) = rest.split_at_checked(usize::from(first & 0x7F))?;
        length = bytes
            .iter()
            .try_fold(0usize, |n, &b| n.checked_mul(256)?.checked_add(b.into()))?;
        rest = behind;
    }
    let (content, behind) = rest.split_at_checked(length)?;
    *from = behind;
    Some((tag, content))
}

fn name(common_name: &str) -> Vec<u8> {
    let text = der(UTF8_STRING, &[common_name.as_bytes()]);
    der(
        SEQUENCE,
        &[&der(SET, &[&der(SEQUENCE, &[&der(OID, &[COMMON_NAME]), &text])])],
    )
}

/// Year, month, day, hour, minute, second of a number of seconds since 1970, in UTC
fn civil(seconds: u64) -> [u64; 6] {
    let (days, rest) = (seconds / 86400, seconds % 86400);
    // The calendar counted from March of the year 0
    let z = days + 719_468;
    let (era, of_era) = (z / 146_097, z % 146_097);
    let year = (of_era - of_era / 1460 + of_era / 36524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    [year, month, day, rest / 3600, rest / 60 % 60, rest % 60]
}

fn utc_time(seconds: u64) -> Vec<u8> {
    let [year, month, day, hour, minute, second] = civil(seconds);
    let text = format!("{:02}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z", year % 100);
    der(UTC_TIME, &[text.as_bytes()])
}

pub(crate) fn extension(oid: &[u8], value: &[u8]) -> Vec<u8> {
    der(
        SEQUENCE,
        &[
            &der(OID, &[oid]),
            &der(BOOLEAN, &[&[0xFF]]),
            &der(OCTET_STRING, &[value]),
        ],
    )
}

pub(crate) fn constraints(is_ca: bool) -> Vec<u8> {
    let value: &[u8] = if is_ca { &[BOOLEAN, 1, 0xFF] } else { &[] };
    extension(BASIC_CONSTRAINTS, &der(SEQUENCE, &[value]))
}

/// `create_x509_certificate`. Without extensions it is one of version 1.
pub(crate) fn certificate(
    serial: u8,
    subject: &str,
    key: &PrivateKey,
    issuer: &str,
    issuer_key: &PrivateKey,
    extensions: &[u8],
) -> Option<Vec<u8>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let algorithm = der(SEQUENCE, &[&der(OID, &[SHA256_WITH_RSA]), &der(NULL, &[])]);
    let (version, extensions) = match extensions.is_empty() {
        true => Default::default(),
        false => (
            der(0xA0, &[&der(INTEGER, &[&[2]])]),
            der(0xA3, &[&der(SEQUENCE, &[extensions])]),
        ),
    };
    let public = key.to_public_key().to_public_key_der().ok()?;
    let body = der(
        SEQUENCE,
        &[
            &version,
            &der(INTEGER, &[&[serial]]),
            &algorithm,
            &name(issuer),
            &der(SEQUENCE, &[&utc_time(now), &utc_time(now + VALID_SECONDS)]),
            &name(subject),
            public.as_bytes(),
            &extensions,
        ],
    );
    let digest = sha2::Sha256::digest(&body);
    let signature = issuer_key.sign(Pkcs1v15Sign::new::<sha2::Sha256>(), &digest).ok()?;
    Some(der(
        SEQUENCE,
        &[&body, &algorithm, &der(BIT_STRING, &[&[0], &signature])],
    ))
}

pub(crate) fn pem(label: &str, der: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = Vec::new();
    for three in der.chunks(3) {
        let bits = (0..3).fold(0, |bits, i| bits << 8 | u32::from(three.get(i).copied().unwrap_or(0)));
        for i in 0..4 {
            let sextet = ALPHABET[(bits >> (18 - 6 * i) & 63) as usize];
            text.push(if i <= three.len() { sextet } else { b'=' });
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n").into_bytes();
    for line in text.chunks(64) {
        out.extend(line);
        out.push(b'\n');
    }
    out.extend(format!("-----END {label}-----\n").into_bytes());
    out
}

fn write(path: &Path, text: &[u8], mode: u32) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.write(true).create(true).truncate(true).mode(mode).open(path)?;
    // Whatever the umask of the server says
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.write_all(text)?;
    file.sync_all()
}

pub(crate) fn write_key(path: &Path, key: &PrivateKey) -> Option<()> {
    let der = key.to_pkcs8_der().ok()?;
    write(path, &pem("PRIVATE KEY", der.as_bytes()), 0o600).ok()
}

/// As OpenSSL makes its keys: `graviola` cannot sign every text with a key whose second prime is the greater one.
fn greater_prime_first(key: PrivateKey) -> Option<PrivateKey> {
    let mut primes: Vec<_> = key.primes().iter().map(|prime| prime.as_ref().clone()).collect();
    if primes.is_sorted_by(|a, b| a >= b) {
        return Some(key);
    }
    primes.sort_by(|a, b| b.cmp(a));
    PrivateKey::from_components(key.n().as_ref().clone(), key.e().clone(), key.d().clone(), primes).ok()
}

pub(crate) fn new_key() -> Option<PrivateKey> {
    greater_prime_first(PrivateKey::new(&mut SystemRandom, KEY_BITS).ok()?)
}

fn rsa_key(key: &PrivateKeyDer) -> Option<PrivateKey> {
    match key {
        PrivateKeyDer::Pkcs8(key) => PrivateKey::from_pkcs8_der(key.secret_pkcs8_der()).ok(),
        PrivateKeyDer::Pkcs1(key) => PrivateKey::from_pkcs1_der(key.secret_pkcs1_der()).ok(),
        _ => None,
    }
}

/// Whether the second prime of an RSA key is the greater one; `None` for other keys. To read the whole key costs more than the start has to spare.
fn has_smaller_prime_first(key: &PrivateKeyDer) -> Option<bool> {
    let mut der = match key {
        PrivateKeyDer::Pkcs1(key) => key.secret_pkcs1_der(),
        PrivateKeyDer::Pkcs8(key) => {
            let (_, mut info) = element(&mut key.secret_pkcs8_der())?;
            // The version and the algorithm
            element(&mut info)?;
            element(&mut info)?;
            element(&mut info)?.1
        }
        _ => return None,
    };
    let (_, mut numbers) = element(&mut der)?;
    for _version_n_e_d in 0..4 {
        element(&mut numbers)?;
    }
    let mut prime = || {
        let (_, bytes) = element(&mut numbers)?;
        let zeros = bytes.iter().take_while(|&&byte| byte == 0).count();
        Some((bytes.len() - zeros, &bytes[zeros..]))
    };
    Some(prime()? < prime()?)
}

/// The private key in a file, whoever made it, as [`greater_prime_first`] has it. What cannot be read here is left to `rustls`.
pub(crate) fn key_for_signing(key: PrivateKeyDer<'static>) -> PrivateKeyDer<'static> {
    let in_order = || greater_prime_first(rsa_key(&key)?)?.to_pkcs8_der().ok();
    match has_smaller_prime_first(&key).filter(|is| *is).and_then(|_| in_order()) {
        Some(der) => PrivateKeyDer::Pkcs8(der.as_bytes().to_vec().into()),
        None => key,
    }
}

/// `do_auto_cert_generation`: the certificates, if none of their files is there and nothing else was asked for
pub fn generate_certificates(dir: &Path) -> Result<(), Logged> {
    let version = format!("MySQL_Server_{}", SERVER_VERSION);
    let (ca, server, client) = (
        format!("{version}_Auto_Generated_CA_Certificate"),
        format!("{version}_Auto_Generated_Server_Certificate"),
        format!("{version}_Auto_Generated_Client_Certificate"),
    );
    let make = || {
        let ca_key = new_key()?;
        write_key(&dir.join(CA_KEY), &ca_key)?;
        write(
            &dir.join(CA_CERT),
            &pem(
                "CERTIFICATE",
                &certificate(1, &ca, &ca_key, &ca, &ca_key, &constraints(true))?,
            ),
            0o644,
        )
        .ok()?;
        for (serial, subject, cert, key_file) in [
            (2, &server, SERVER_CERT, SERVER_KEY),
            (3, &client, CLIENT_CERT, CLIENT_KEY),
        ] {
            let key = new_key()?;
            write_key(&dir.join(key_file), &key)?;
            let made = certificate(serial, subject, &key, &ca, &ca_key, &constraints(false))?;
            write(&dir.join(cert), &pem("CERTIFICATE", &made), 0o644).ok()?;
        }
        Some(())
    };
    make().ok_or(Logged)?;
    log_err!(INFORMATION_LEVEL, ER_AUTH_CERTS_SAVED_TO_DATADIR);
    Ok(())
}

/// `generate_rsa_keys`
pub fn generate_rsa_keys(dir: &Path) -> Result<(), Logged> {
    let make = || {
        let key = new_key()?;
        let [private_temp, public_temp] = [PRIVATE_KEY, PUBLIC_KEY].map(|name| dir.join(format!("{name}.temp")));
        write_key(&private_temp, &key)?;
        let public = key.to_public_key().to_public_key_der().ok()?;
        write(&public_temp, &pem("PUBLIC KEY", public.as_bytes()), 0o644).ok()?;
        std::fs::rename(private_temp, dir.join(PRIVATE_KEY)).ok()?;
        std::fs::rename(public_temp, dir.join(PUBLIC_KEY)).ok()
    };
    make().ok_or(Logged)
}

/// `read_key_file`: a name without a path is one in the data directory.
fn read_key_file<T>(name: &str, kind: &str, parse: impl Fn(&[u8]) -> Option<T>) -> Result<Option<T>, Logged> {
    let path = match name.contains('/') {
        true => name.to_string(),
        false => {
            let datadir = GLOBAL.datadir.get();
            let datadir = String::from_utf8_lossy(datadir.as_deref().unwrap_or_default()).into_owned();
            format!("{}/{name}", datadir.trim_end_matches('/'))
        }
    };
    let Ok(pem) = std::fs::read(&path) else {
        log_err!(WARNING_LEVEL, ER_AUTH_RSA_CANT_FIND, kind, &path);
        return Ok(None);
    };
    let key = parse(&pem);
    if key.is_none() {
        log_err!(ERROR_LEVEL, ER_AUTH_RSA_CANT_PARSE, kind, &path, "it is no such key");
        return Err(Logged);
    }
    Ok(key)
}

/// `Rsa_authentication_keys`: for passwords that come over a connection without TLS
pub struct RsaKeys {
    /// As it was read: to make a key of it costs more than the start has to spare, so the first password that comes does it.
    private: PrivateKeyDer<'static>,
    key: OnceLock<Option<PrivateKey>>,
    /// The text of the file, which a client asks for
    pub public_pem: Vec<u8>,
}

impl RsaKeys {
    /// `read_rsa_keys`; `None` if one of the files is not there
    pub fn read(private: &SysStr, public: &SysStr) -> Result<Option<RsaKeys>, Logged> {
        let name = |path: &SysStr| String::from_utf8_lossy(path.as_deref().unwrap_or_default()).into_owned();
        let (private, public) = (name(private), name(public));
        if private.is_empty() && public.is_empty() {
            log_err!(INFORMATION_LEVEL, ER_AUTH_RSA_FILES_NOT_FOUND);
            return Ok(None);
        }
        let private = read_key_file(&private, "private", |pem| {
            let key = PrivateKeyDer::from_pem_slice(pem).ok()?;
            // Whether it is an RSA key at all
            has_smaller_prime_first(&key).map(|_| key)
        })?;
        let public_pem = read_key_file(&public, "public", |pem| {
            SubjectPublicKeyInfoDer::from_pem_slice(pem).ok().map(|_| pem.to_vec())
        })?;
        let both = private.zip(public_pem);
        Ok(both.map(|(private, public_pem)| RsaKeys {
            private,
            key: OnceLock::new(),
            public_pem,
        }))
    }

    /// The key as the status variables show it
    pub fn public_text(&self) -> String {
        String::from_utf8_lossy(&self.public_pem).into_owned()
    }

    /// `decrypt_RSA_private_key`, and the scramble taken off. OAEP with SHA-1 is what every client of MySQL sends.
    pub fn decrypt(&self, packet: &[u8], scramble: &[u8]) -> Option<Vec<u8>> {
        let padding = Oaep::<sha1::Sha1>::new();
        let key = self.key.get_or_init(|| rsa_key(&self.private)).as_ref()?;
        let text = key.decrypt_blinded(&mut SystemRandom, padding, packet);
        let mut text = text.ok()?;
        for (byte, mask) in text.iter_mut().zip(scramble.iter().cycle()) {
            *byte ^= mask;
        }
        Some(text)
    }
}

/// `encrypt_RSA_public_key` of a client: a password for the server whose public key this is, masked with its scramble; `None` when the key is none.
pub fn encrypt_password(public_pem: &[u8], password: &[u8], scramble: &[u8]) -> Option<Vec<u8>> {
    let key = SubjectPublicKeyInfoDer::from_pem_slice(public_pem).ok()?;
    let key = PublicKey::from_public_key_der(&key).ok()?;
    let text = password.iter().chain(&[0]).zip(scramble.iter().cycle());
    let text: Vec<u8> = text.map(|(byte, mask)| byte ^ mask).collect();
    key.encrypt(&mut SystemRandom, Oaep::<sha1::Sha1>::new(), &text).ok()
}

/// What is asked of a certificate
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct About {
    pub issuer: String,
    pub subject: String,
    /// As `Jan  1 09:12:20 2027 GMT`
    pub not_before: String,
    pub not_after: String,
}

/// `X509_NAME_oneline`: `/C=SE/CN=x`
fn one_line(mut name: &[u8]) -> Option<String> {
    let mut out = String::new();
    while let Some((SET, mut set)) = element(&mut name) {
        while let Some((SEQUENCE, mut pair)) = element(&mut set) {
            let (_, oid) = element(&mut pair)?;
            let (_, value) = element(&mut pair)?;
            let label = match oid {
                [0x55, 4, 3] => "CN",
                [0x55, 4, 5] => "serialNumber",
                [0x55, 4, 6] => "C",
                [0x55, 4, 7] => "L",
                [0x55, 4, 8] => "ST",
                [0x55, 4, 10] => "O",
                [0x55, 4, 11] => "OU",
                [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 9, 1] => "emailAddress",
                _ => "UNKNOWN",
            };
            out += &format!("/{label}={}", String::from_utf8_lossy(value));
        }
    }
    Some(out)
}

/// `ASN1_TIME_print`
fn time(tag: u8, text: &[u8]) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let text = std::str::from_utf8(text).ok()?;
    let (year, rest) = text.split_at_checked(if tag == UTC_TIME { 2 } else { 4 })?;
    let mut year: u32 = year.parse().ok()?;
    if tag == UTC_TIME {
        year += if year < 50 { 2000 } else { 1900 };
    }
    let part = |i: usize| rest.get(2 * i..2 * i + 2)?.parse::<u32>().ok();
    let month = MONTHS.get(part(0)?.checked_sub(1)? as usize)?;
    let (day, hour, minute, second) = (part(1)?, part(2)?, part(3)?, part(4)?);
    Some(format!("{month} {day:2} {hour:02}:{minute:02}:{second:02} {year} GMT"))
}

/// The parts of a certificate, as they stand in it
struct Parts<'a> {
    is_version_1: bool,
    issuer: &'a [u8],
    validity: &'a [u8],
    subject: &'a [u8],
    /// From the key on, which comes first
    rest: &'a [u8],
}

fn parts(mut certificate: &[u8]) -> Option<Parts<'_>> {
    let (_, mut whole) = element(&mut certificate)?;
    let (_, mut body) = element(&mut whole)?;
    // The version is left out in version 1; then come number and algorithm.
    let is_version_1 = body.first() != Some(&0xA0);
    if !is_version_1 {
        element(&mut body)?;
    }
    element(&mut body)?;
    element(&mut body)?;
    Some(Parts {
        is_version_1,
        issuer: element(&mut body)?.1,
        validity: element(&mut body)?.1,
        subject: element(&mut body)?.1,
        rest: body,
    })
}

/// The key of a certificate of version 1, which `webpki` does not read: whole, the algorithm, and its bits. The commands of MySQL's manual
/// have made such certificates with every OpenSSL before 3.
pub(crate) fn public_key_of_version_1(certificate: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let parts = parts(certificate).filter(|parts| parts.is_version_1)?;
    let mut behind = parts.rest;
    let (_, mut key) = element(&mut behind)?;
    let (_, algorithm) = element(&mut key)?;
    let (_, bits) = element(&mut key)?;
    let whole = &parts.rest[..parts.rest.len() - behind.len()];
    Some((whole, algorithm, bits.strip_prefix(&[0])?))
}

/// Whether there are names of hosts in the extension `subjectAltName`
fn has_alternative_names(mut rest: &[u8]) -> Option<bool> {
    while let Some((tag, mut extensions)) = element(&mut rest) {
        if tag != 0xA3 {
            continue;
        }
        let (_, mut extensions) = element(&mut extensions)?;
        while let Some((_, mut extension)) = element(&mut extensions) {
            let (_, oid) = element(&mut extension)?;
            if oid != SUBJECT_ALT_NAME {
                continue;
            }
            // Whether it is critical may stand before the value.
            let mut value = element(&mut extension)?;
            while let Some(next) = element(&mut extension) {
                value = next;
            }
            let (_, mut names) = element(&mut value.1)?;
            while let Some((kind, _)) = element(&mut names) {
                // dNSName
                if kind == 0x82 {
                    return Some(true);
                }
            }
        }
    }
    Some(false)
}

/// `X509_check_host` where the certificate has no names but its subject: the common name is the host's, or `*.` and all but the first part of it.
pub(crate) fn has_name(certificate: &[u8], host: &str) -> bool {
    let Some(parts) = parts(certificate) else { return false };
    if host.parse::<std::net::IpAddr>().is_ok() || has_alternative_names(parts.rest) != Some(false) {
        return false;
    }
    let fits = |name: &[u8]| match name.strip_prefix(b"*.") {
        Some(domain) => {
            let of_host = host.split_once('.').filter(|(first, _)| !first.is_empty());
            domain.contains(&b'.') && of_host.is_some_and(|(_, rest)| rest.as_bytes().eq_ignore_ascii_case(domain))
        }
        None => name.eq_ignore_ascii_case(host.as_bytes()),
    };
    let mut subject = parts.subject;
    while let Some((SET, mut set)) = element(&mut subject) {
        while let Some((SEQUENCE, mut pair)) = element(&mut set) {
            let oid = element(&mut pair).map(|(_, oid)| oid);
            if oid == Some(COMMON_NAME) && element(&mut pair).is_some_and(|(_, name)| fits(name)) {
                return true;
            }
        }
    }
    false
}

pub fn about(certificate: &[u8]) -> Option<About> {
    let Parts {
        issuer,
        mut validity,
        subject,
        ..
    } = parts(certificate)?;
    let (before, after) = (element(&mut validity)?, element(&mut validity)?);
    Some(About {
        issuer: one_line(issuer)?,
        subject: one_line(subject)?,
        not_before: time(before.0, before.1)?,
        not_after: time(after.0, after.1)?,
    })
}

/// The first certificate of a file
pub fn about_file(path: &Path) -> Option<About> {
    about(&CertificateDer::from_pem_file(path).ok()?)
}

#[test]
fn a_certificate_is_read_as_it_was_written() {
    assert_eq!(civil(1_798_794_740), [2027, 1, 1, 9, 12, 20]);
    assert_eq!(civil(951_782_400), [2000, 2, 29, 0, 0, 0]);
    let key = PrivateKey::new(&mut SystemRandom, KEY_BITS).unwrap();
    let made = certificate(2, "server", &key, "ca", &key, &constraints(false)).unwrap();
    let about = about(&made).unwrap();
    assert_eq!((&about.subject[..], &about.issuer[..]), ("/CN=server", "/CN=ca"));
    assert!(about.not_before.ends_with(" GMT"));
    let text = pem("CERTIFICATE", &made);
    assert_eq!(CertificateDer::from_pem_slice(&text).unwrap().as_ref(), &made[..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::BoxedUint;
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rustls::SignatureScheme;

    /// 2^1023 + 1155 and 2^1024 - 105: as far apart as the primes of such a key can be, so that `graviola` by itself fails with every
    /// fourth text if the greater one is the second.
    fn primes() -> [BoxedUint; 2] {
        let mut small = [0; 128];
        small[0] = 0x80;
        small[126..].copy_from_slice(&1155u16.to_be_bytes());
        let mut great = [0xFF; 128];
        great[127] = 0xFF - 104;
        [small, great].map(|bytes| BoxedUint::from_be_slice(&bytes, 1024).unwrap())
    }

    #[test]
    fn a_key_signs_with_its_primes_in_either_order() {
        let [small, great] = primes();
        let provider = rustls_graviola::default_provider();
        for (p, q) in [(&small, &great), (&great, &small)] {
            let key = PrivateKey::from_p_q(p.clone(), q.clone(), 65537u64.into()).unwrap();
            let pkcs1 = key.to_pkcs1_der().unwrap().as_bytes().to_vec();
            let pkcs8 = key.to_pkcs8_der().unwrap().as_bytes().to_vec();
            for der in [PrivateKeyDer::Pkcs1(pkcs1.into()), PrivateKeyDer::Pkcs8(pkcs8.into())] {
                let der = key_for_signing(der);
                let key = provider.key_provider.load_private_key(der).unwrap();
                let signer = key.choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256]).unwrap();
                let failed = (0..100u8).filter(|text| signer.sign(&[*text]).is_err()).count();
                assert_eq!(failed, 0);
            }
        }
        let primes = new_key().unwrap().primes().to_vec();
        assert!(primes[0].as_ref() > primes[1].as_ref());
    }
}
