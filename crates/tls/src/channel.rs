// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/ssl_acceptor_context_data.cc, vio/viosslfactories.cc.

//! A channel: the options of TLS for one port, what was made of them, and what it has counted.

use crate::certificates::key_for_signing;
use crate::x509::{About, Certificate, ClientVerifier, Trust};
use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer};
use rustls::server::{NoServerSessionStorage, ProducesTickets};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{CipherSuite, ProtocolVersion, ServerConfig};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

// `ssl_error_string`
const NO_CERTIFICATE: &str = "Unable to get certificate";
const NO_KEY: &str = "Unable to get private key";
const NO_MATCH: &str = "Private key does not match the certificate public key";
const BAD_PATHS: &str = "SSL_CTX_set_default_verify_paths failed";
const BAD_CIPHERS: &str = "Failed to set ciphers to use";
const NO_USABLE_CONTEXT: &str = "SSL context is not usable without certificate and private key";
const BAD_VERSION: &str = "TLS version is invalid";

/// `default_tls12_ciphers` and `default_tls13_ciphers`, as far as `rustls` has them, in the order in which the server prefers them
const DEFAULT_TLS12_CIPHERS: &str = "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305:\
     ECDHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-RSA-CHACHA20-POLY1305";
const DEFAULT_TLS13_CIPHERS: &str = "TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256";

/// The options of one channel, as they were given. A port with options of its own builds its channel of them; the others take
/// [`crate::main_channel`].
#[derive(Clone, Debug, Default)]
pub struct Parameters {
    pub ca: Option<String>,
    pub capath: Option<String>,
    pub cert: Option<String>,
    pub key: Option<String>,
    pub crl: Option<String>,
    pub crlpath: Option<String>,
    /// `TLSv1.2,TLSv1.3`; `None`: both
    pub version: Option<String>,
    /// By OpenSSL's names, up to TLS 1.2; `None`: all
    pub cipher: Option<String>,
    /// For TLS 1.3; `None`: all
    pub ciphersuites: Option<String>,
    /// Whether a client may take up a session again
    pub session_cache_mode: bool,
    /// For how many seconds
    pub session_cache_timeout: u32,
}

/// `Ssl_acceptor_context_data`
#[derive(Debug)]
pub struct Channel {
    pub name: &'static str,
    parameters: Parameters,
    context: Option<Context>,
    accepts: AtomicU64,
    finished_accepts: AtomicU64,
    hits: AtomicU64,
}

/// `st_VioSSLFd`
#[derive(Debug)]
pub(crate) struct Context {
    pub config: Arc<ServerConfig>,
    about: About,
    ciphers: String,
}

/// Tickets that are taken for a while only. The time stands in the ticket, as OpenSSL has it; that the keys are changed comes on top.
#[derive(Debug)]
struct Tickets(Arc<dyn ProducesTickets>, u32);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl ProducesTickets for Tickets {
    fn enabled(&self) -> bool {
        true
    }
    fn lifetime(&self) -> u32 {
        self.1
    }
    fn encrypt(&self, plain: &[u8]) -> Option<Vec<u8>> {
        self.0.encrypt(&[&now().to_be_bytes(), plain].concat())
    }
    fn decrypt(&self, cipher: &[u8]) -> Option<Vec<u8>> {
        let text = self.0.decrypt(cipher)?;
        let (made, plain) = text.split_first_chunk()?;
        let is_young = now().checked_sub(u64::from_be_bytes(*made))? < u64::from(self.1);
        is_young.then(|| plain.to_vec())
    }
}

/// The name that OpenSSL has for a cipher suite
pub(crate) fn cipher_name(suite: CipherSuite) -> String {
    let name = format!("{suite:?}");
    if let Some(name) = name.strip_prefix("TLS13_") {
        return format!("TLS_{name}");
    }
    // TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
    let name = name.trim_start_matches("TLS_").replace("_WITH_", "_").replace('_', "-");
    let name = name.replace("AES-128", "AES128").replace("AES-256", "AES256");
    match name.contains("CHACHA20") {
        true => name.trim_end_matches("-SHA256").to_string(),
        false => name,
    }
}

pub(crate) fn version_name(version: ProtocolVersion) -> &'static str {
    match version {
        ProtocolVersion::TLSv1_2 => "TLSv1.2",
        _ => "TLSv1.3",
    }
}

/// The files of a directory of certificates or revocation lists
fn files_of(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect()
}

/// A file, and those of a directory
fn files(file: &Option<String>, dir: &Option<String>) -> Vec<PathBuf> {
    let of_dir = dir.iter().flat_map(|dir| files_of(Path::new(dir)));
    file.iter().map(PathBuf::from).chain(of_dir).collect()
}

impl Parameters {
    /// Whether no option names a file
    pub(crate) fn is_empty(&self) -> bool {
        let files = [&self.ca, &self.capath, &self.cert, &self.key, &self.crl, &self.crlpath];
        files.iter().all(|file| file.as_ref().is_none_or(String::is_empty))
    }

    pub(crate) fn authorities(&self) -> Vec<PathBuf> {
        files(&self.ca, &self.capath)
    }

    /// The certificates of the authorities' files
    fn roots(&self) -> Vec<CertificateDer<'static>> {
        let files = self.authorities().into_iter();
        let all = files.flat_map(|file| CertificateDer::pem_file_iter(file).into_iter().flatten());
        all.flatten().collect()
    }

    /// The revocation lists: `Some(None)` if no option asks for them, `None` if the options name none.
    fn lists(&self) -> Option<Option<Vec<Vec<u8>>>> {
        if self.crl.is_none() && self.crlpath.is_none() {
            return Some(None);
        }
        let files = files(&self.crl, &self.crlpath).into_iter();
        let all = files.flat_map(|file| CertificateRevocationListDer::pem_file_iter(file).into_iter().flatten());
        let all: Vec<_> = all.flatten().map(|list| list.to_vec()).collect();
        (!all.is_empty()).then_some(Some(all))
    }

    /// `verify_individual_certificate`: `false` after the log has the reason. A certificate vouches for itself.
    fn verify_certificate(&self, file: &Path, mut roots: Vec<CertificateDer<'static>>) -> bool {
        let Ok(certificate) = CertificateDer::from_pem_file(file) else {
            return true;
        };
        let Some(lists) = self.lists() else {
            log_err!(ERROR_LEVEL, ER_TLS_LIBRARY_ERROR_INTERNAL);
            return false;
        };
        roots.push(certificate.clone());
        let algorithms = rustls_graviola::default_provider().signature_verification_algorithms;
        let trust = Trust {
            roots,
            lists,
            algorithms,
        };
        let verified = trust.verify(&certificate, &[], now(), false);
        if let Err(reason) = verified {
            let file = file.to_string_lossy();
            log_err!(WARNING_LEVEL, ER_WARN_CERTIFICATE_ERROR_STRING, &*file, reason);
        }
        verified.is_ok()
    }

    /// Whether the server's certificate is one that a client would take; if not, the log has the reasons.
    pub(crate) fn verify(&self) -> bool {
        let Some(cert) = self.cert.as_ref().filter(|_| graviola::util::is_cpu_supported()) else {
            return true;
        };
        if self.verify_certificate(Path::new(cert), self.roots()) {
            return true;
        }
        log_err!(WARNING_LEVEL, ER_SERVER_CERT_VERIFY_FAILED, cert);
        // `verify_ca_certificates`
        let bad = self
            .authorities()
            .iter()
            .filter(|file| !self.verify_certificate(file, Vec::new()))
            .count();
        if bad > 0 {
            log_err!(WARNING_LEVEL, ER_WARN_CA_CERT_VERIFY_FAILED);
        }
        false
    }

    fn provider(&self) -> Result<CryptoProvider, &'static str> {
        let mut provider = rustls_graviola::default_provider();
        let place = |list: &Option<String>, all: &str, name: &str| {
            let mut names = list.as_deref().unwrap_or(all).split([':', ',']);
            names.position(|known| known.trim() == name)
        };
        let place = |suite: &rustls::SupportedCipherSuite| {
            let name = cipher_name(suite.suite());
            match suite.tls13() {
                Some(_) => place(&self.ciphersuites, DEFAULT_TLS13_CIPHERS, &name).map(|at| (0, at)),
                None => place(&self.cipher, DEFAULT_TLS12_CIPHERS, &name).map(|at| (1, at)),
            }
        };
        provider.cipher_suites.retain(|suite| place(suite).is_some());
        provider.cipher_suites.sort_by_key(place);
        // An empty list for TLS 1.3 is allowed.
        if self.cipher.is_some() && provider.cipher_suites.iter().all(|suite| suite.tls13().is_some()) {
            return Err(BAD_CIPHERS);
        }
        Ok(provider)
    }

    /// `process_tls_version`
    fn versions(&self) -> Result<Vec<&'static rustls::SupportedProtocolVersion>, &'static str> {
        let wanted = self.version.as_deref().unwrap_or("TLSv1.2,TLSv1.3");
        let is_wanted = |v: &&rustls::SupportedProtocolVersion| {
            let mut names = wanted.split(',');
            names.any(|name| name.eq_ignore_ascii_case(version_name(v.version)))
        };
        let versions: Vec<_> = rustls::ALL_VERSIONS.iter().copied().filter(is_wanted).collect();
        if versions.is_empty() {
            Err(BAD_VERSION)
        } else {
            Ok(versions)
        }
    }

    /// `new_VioSSLFd`
    fn context(&self) -> Result<Context, &'static str> {
        let versions = self.versions()?;
        let provider = Arc::new(self.provider()?);
        let ciphers: Vec<String> = provider.cipher_suites.iter().map(|s| cipher_name(s.suite())).collect();
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&versions)
            .map_err(|_| BAD_CIPHERS)?;
        let roots = self.roots();
        if self.ca.is_some() && roots.is_empty() {
            return Err(BAD_PATHS);
        }
        let builder = if roots.is_empty() {
            builder.with_no_client_auth()
        } else {
            let trust = Trust {
                roots,
                lists: self.lists().ok_or(BAD_PATHS)?,
                algorithms: provider.signature_verification_algorithms,
            };
            // A certificate is checked if the client has one; whether it must is the account's.
            builder.with_client_cert_verifier(Arc::new(ClientVerifier(Arc::new(trust))))
        };
        let (cert, key) = match (&self.cert, &self.key) {
            (None, None) => return Err(NO_USABLE_CONTEXT),
            (Some(one), None) | (None, Some(one)) => (one, one),
            (Some(cert), Some(key)) => (cert, key),
        };
        let chain = CertificateDer::pem_file_iter(cert)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .ok()
            .filter(|chain| !chain.is_empty())
            .ok_or(NO_CERTIFICATE)?;
        let certificate = Certificate::read(&chain[0]).ok_or(NO_CERTIFICATE)?;
        let about = certificate.about().ok_or(NO_CERTIFICATE)?;
        let key = PrivateKeyDer::from_pem_file(key).map_err(|_| NO_KEY)?;
        let key = provider.key_provider.load_private_key(key_for_signing(key));
        let key = key.map_err(|_| NO_KEY)?;
        if key.public_key().is_some_and(|public| !certificate.has_key(&public)) {
            return Err(NO_MATCH);
        }
        let own = SingleCertAndKey::from(CertifiedKey::new(chain, key));
        let mut config = builder.with_cert_resolver(Arc::new(own));
        config.ignore_client_order = true;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        match rustls_graviola::Ticketer::new() {
            Ok(tickets) if self.session_cache_mode => {
                config.ticketer = Arc::new(Tickets(tickets, self.session_cache_timeout));
            }
            _ => config.send_tls13_tickets = 0,
        }
        Ok(Context {
            config: Arc::new(config),
            about,
            ciphers: ciphers.join(":"),
        })
    }

    /// With the reason if the channel has no TLS
    pub fn build(self, name: &'static str) -> (Channel, Option<&'static str>) {
        let context = match graviola::util::is_cpu_supported() {
            true => self.context(),
            false => Err("TLS needs a processor with AVX2 and ADX"),
        };
        let error = context.as_ref().err().copied();
        let channel = Channel {
            name,
            parameters: self,
            context: context.ok(),
            accepts: AtomicU64::new(0),
            finished_accepts: AtomicU64::new(0),
            hits: AtomicU64::new(0),
        };
        (channel, error)
    }
}

impl Channel {
    pub fn have_ssl(&self) -> bool {
        self.context.is_some()
    }

    pub(crate) fn context(&self) -> Option<&Context> {
        self.context.as_ref()
    }

    pub(crate) fn count_accept(&self) {
        self.accepts.fetch_add(1, Relaxed);
    }

    pub(crate) fn count_finished(&self, is_reused: bool) {
        self.finished_accepts.fetch_add(1, Relaxed);
        self.hits.fetch_add(is_reused.into(), Relaxed);
    }

    /// The ciphers that it takes, by OpenSSL's names
    pub(crate) fn ciphers(&self) -> String {
        self.context.as_ref().map_or(String::new(), |c| c.ciphers.clone())
    }

    /// `Ssl_acceptor_context_data::show_property`, all of them
    pub fn properties(&self) -> Vec<(&'static str, String)> {
        let p = &self.parameters;
        let option = |text: &Option<String>| text.clone().unwrap_or_default();
        let has = self.have_ssl();
        let number = |n: u64| if has { n.to_string() } else { "0".into() };
        let about = |f: fn(&About) -> &String| self.context.as_ref().map_or(String::new(), |c| f(&c.about).clone());
        let count = |n: &AtomicU64| number(n.load(Relaxed));
        let cache_mode = match (has, p.session_cache_mode) {
            (false, _) => "NONE",
            (true, false) => "OFF",
            (true, true) => "SERVER",
        };
        vec![
            ("Ssl_accept_renegotiates", number(0)),
            ("Ssl_accepts", count(&self.accepts)),
            ("Ssl_callback_cache_hits", number(0)),
            ("Ssl_client_connects", number(0)),
            ("Ssl_connect_renegotiates", number(0)),
            // Without a limit
            ("Ssl_ctx_verify_depth", if has { "-1".into() } else { number(0) }),
            // SSL_VERIFY_PEER | SSL_VERIFY_CLIENT_ONCE
            ("Ssl_ctx_verify_mode", number(5)),
            ("Current_tls_ca", option(&p.ca)),
            ("Current_tls_capath", option(&p.capath)),
            ("Current_tls_cert", option(&p.cert)),
            ("Current_tls_cipher", option(&p.cipher)),
            ("Current_tls_ciphersuites", option(&p.ciphersuites)),
            ("Current_tls_crl", option(&p.crl)),
            ("Current_tls_crlpath", option(&p.crlpath)),
            ("Current_tls_key", option(&p.key)),
            ("Current_tls_version", option(&p.version)),
            ("Ssl_finished_accepts", count(&self.finished_accepts)),
            ("Ssl_finished_connects", number(0)),
            ("Ssl_server_not_after", about(|a| &a.not_after)),
            ("Ssl_server_not_before", about(|a| &a.not_before)),
            ("Ssl_session_cache_hits", count(&self.hits)),
            ("Ssl_session_cache_misses", number(0)),
            ("Ssl_session_cache_mode", cache_mode.into()),
            ("Ssl_session_cache_overflows", number(0)),
            ("Ssl_session_cache_size", number(128)),
            ("Ssl_session_cache_timeouts", number(0)),
            ("Ssl_used_session_cache_entries", number(0)),
            ("Ssl_session_cache_timeout", number(p.session_cache_timeout.into())),
        ]
    }
}
