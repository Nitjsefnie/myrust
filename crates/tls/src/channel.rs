// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/ssl_acceptor_context_data.cc, vio/viosslfactories.cc.

//! A channel: the options of TLS for one port, what was made of them, and what it has counted.

use crate::certificates::{self, About};
use crate::verifier::{Authorities, ClientVerifier};
use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer};
use rustls::server::{NoServerSessionStorage, ProducesTickets, WebPkiClientVerifier};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{CipherSuite, Error, InconsistentKeys, ProtocolVersion, RootCertStore, ServerConfig};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};
use x509::Context as Verification;

// `ssl_error_string`
const NO_CERTIFICATE: &str = "Unable to get certificate";
const NO_KEY: &str = "Unable to get private key";
const NO_MATCH: &str = "Private key does not match the certificate public key";
pub(crate) const BAD_PATHS: &str = "SSL_CTX_set_default_verify_paths failed";
const BAD_CIPHERS: &str = "Failed to set ciphers to use";
const NO_USABLE_CONTEXT: &str = "SSL context is not usable without certificate and private key";
const BAD_VERSION: &str = "TLS version is invalid";
pub(crate) const INVALID_CERTIFICATES: &str = "Invalid certificates";
pub(crate) const NO_PROCESSOR: &str = "TLS needs a processor with AVX2 and ADX";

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

/// `my_message_local` of `vio_set_cert_stuff`
fn cannot_read(why: &'static str, file: &str) -> &'static str {
    log_err!(ERROR_LEVEL, EE_SSL_ERROR_FROM_FILE, why, file);
    why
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

    pub(crate) fn provider(&self) -> Result<CryptoProvider, &'static str> {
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
    pub(crate) fn versions(&self) -> Result<Vec<&'static rustls::SupportedProtocolVersion>, &'static str> {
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

    /// The certificates of the authorities
    pub(crate) fn trusted(&self) -> Result<Vec<CertificateDer<'static>>, &'static str> {
        let files = self.authorities().into_iter();
        let trusted = files.flat_map(|file| CertificateDer::pem_file_iter(file).into_iter().flatten());
        let trusted: Vec<_> = trusted.flatten().collect();
        match trusted.is_empty() && self.ca.is_some() {
            true => Err(BAD_PATHS),
            false => Ok(trusted),
        }
    }

    pub(crate) fn roots(trusted: &[CertificateDer<'static>]) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        // One that is no authority by itself is passed over.
        roots.add_parsable_certificates(trusted.iter().cloned());
        roots
    }

    pub(crate) fn revocation_lists(&self) -> Result<Vec<CertificateRevocationListDer<'static>>, &'static str> {
        let lists = files(&self.crl, &self.crlpath).into_iter();
        let lists = lists.flat_map(|file| CertificateRevocationListDer::pem_file_iter(file).into_iter().flatten());
        let lists: Vec<_> = lists.flatten().collect();
        // Without a list nothing would be checked, and who gives the option wants that it is.
        match lists.is_empty() && self.asks_lists() {
            true => Err(BAD_PATHS),
            false => Ok(lists),
        }
    }

    fn asks_lists(&self) -> bool {
        self.crl.is_some() || self.crlpath.is_some()
    }

    /// `vio_set_cert_stuff`: the certificate of this side and its key. One file may have both.
    pub(crate) fn certificate(&self, provider: &CryptoProvider) -> Result<Option<Arc<SingleCertAndKey>>, &'static str> {
        let (Some(cert), Some(key)) = (
            self.cert.as_ref().or(self.key.as_ref()),
            self.key.as_ref().or(self.cert.as_ref()),
        ) else {
            return Ok(None);
        };
        let chain = CertificateDer::pem_file_iter(cert)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .ok()
            .filter(|chain| !chain.is_empty())
            .ok_or_else(|| cannot_read(NO_CERTIFICATE, cert))?;
        let no_key = || cannot_read(NO_KEY, key);
        let secret = PrivateKeyDer::from_pem_file(key).map_err(|_| no_key())?;
        let secret = provider
            .key_provider
            .load_private_key(certificates::key_for_signing(secret))
            .map_err(|_| no_key())?;
        let version_1 = certificates::public_key_of_version_1(&chain[0]).map(|(whole, ..)| whole.to_vec());
        let certified = CertifiedKey::new(chain, secret);
        let is_match = match version_1 {
            Some(public) => certified.key.public_key().is_none_or(|key| key.as_ref() == public),
            None => matches!(
                certified.keys_match(),
                Ok(()) | Err(Error::InconsistentKeys(InconsistentKeys::Unknown))
            ),
        };
        match is_match {
            true => Ok(Some(Arc::new(certified.into()))),
            false => {
                log_err!(ERROR_LEVEL, EE_SSL_ERROR, NO_MATCH);
                Err(NO_MATCH)
            }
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
        let trusted = self.trusted()?;
        let roots = Self::roots(&trusted);
        let builder = if roots.is_empty() {
            builder.with_no_client_auth()
        } else {
            let lists = self.revocation_lists()?;
            let webpki = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .with_crls(lists.clone())
                .allow_unauthenticated()
                .enforce_revocation_expiration()
                .build()
                .map_err(|_| BAD_PATHS)?;
            let authorities = Authorities {
                trusted,
                lists,
                algorithms: provider.signature_verification_algorithms,
            };
            builder.with_client_cert_verifier(Arc::new(ClientVerifier { webpki, authorities }))
        };
        let certificate = self.certificate(&provider)?.ok_or(NO_USABLE_CONTEXT)?;
        let about = self.cert.as_ref().or(self.key.as_ref());
        let about = about.and_then(|file| certificates::about_file(Path::new(file)));
        let mut config = builder.with_cert_resolver(certificate);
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
            about: about.ok_or(NO_CERTIFICATE)?,
            ciphers: ciphers.join(":"),
        })
    }

    /// `verify_individual_certificate`: the first certificate of a file, with the authorities and with itself. False if it is not good; the
    /// log says why.
    fn is_good(&self, file: &Path, authorities: &[PathBuf]) -> bool {
        let Ok(text) = std::fs::read(file) else {
            if file.exists() {
                log_err!(ERROR_LEVEL, ER_WARN_CANT_OPEN_CERTIFICATE, &*file.to_string_lossy());
            }
            return !file.exists();
        };
        // What is no certificate is not looked at.
        let Ok(certificate) = CertificateDer::from_pem_slice(&text) else {
            return true;
        };
        let trusted = match authorities {
            [] => Ok(Vec::new()),
            _ => self.trusted(),
        };
        // A file with certificates only is taken, and then there is no list for anybody.
        let lists = self.revocation_lists().or_else(|error| {
            let mut files = files(&self.crl, &self.crlpath).into_iter();
            let is_taken = files.any(|file| CertificateDer::from_pem_file(file).is_ok());
            is_taken.then(Vec::new).ok_or(error)
        });
        let (Ok(mut trusted), Ok(lists)) = (trusted, lists) else {
            log_err!(ERROR_LEVEL, ER_TLS_LIBRARY_ERROR_INTERNAL);
            return false;
        };
        trusted.push(certificate.clone());
        let lists: Vec<&[u8]> = lists.iter().map(|c| &**c).collect();
        let context = Verification {
            trusted: &trusted.iter().map(|c| &**c).collect::<Vec<_>>(),
            untrusted: &[],
            crls: self.asks_lists().then_some(&lists),
            purpose: None,
            now: now(),
            algorithms: &rustls_graviola::default_provider().signature_verification_algorithms,
        };
        let verified = context.verify(&certificate);
        if let Err(flaw) = verified {
            log_err!(
                WARNING_LEVEL,
                ER_WARN_CERTIFICATE_ERROR_STRING,
                &*file.to_string_lossy(),
                flaw
            );
        }
        verified.is_ok()
    }

    /// What the constructor of `Ssl_acceptor_context_data` asks of the server's certificate
    fn has_good_certificate(&self) -> bool {
        let Some(cert) = self.cert.as_deref() else { return true };
        if self.is_good(Path::new(cert), &self.authorities()) {
            return true;
        }
        log_err!(WARNING_LEVEL, ER_SERVER_CERT_VERIFY_FAILED, cert);
        // `verify_ca_certificates`: of a directory the last file counts.
        let ca = self.ca.as_ref().is_none_or(|ca| self.is_good(Path::new(ca), &[]));
        let of_dir = self.capath.iter().flat_map(|dir| files_of(Path::new(dir)));
        if !of_dir.fold(ca, |_, file| self.is_good(&file, &[])) {
            log_err!(WARNING_LEVEL, ER_WARN_CA_CERT_VERIFY_FAILED);
        }
        false
    }

    /// With what is wrong: the channel has TLS in spite of a certificate that is not good, unless `enforces`
    /// (`tls_certificates_enforced_validation`).
    pub fn build(self, name: &'static str, enforces: bool) -> (Channel, Option<&'static str>) {
        let is_good = !graviola::util::is_cpu_supported() || self.has_good_certificate();
        let context = match is_good || !enforces {
            true => self.checked_context(),
            false => Err(INVALID_CERTIFICATES),
        };
        let error = context.as_ref().err().copied();
        let error = error.or((!is_good).then_some(INVALID_CERTIFICATES));
        (self.channel(name, context), error)
    }

    /// `new_VioSSLAcceptorFd` alone: what is wrong with a certificate that can be used is not told.
    pub fn build_unverified(self, name: &'static str) -> (Channel, Option<&'static str>) {
        let context = self.checked_context();
        let error = context.as_ref().err().copied();
        (self.channel(name, context), error)
    }

    fn checked_context(&self) -> Result<Context, &'static str> {
        match graviola::util::is_cpu_supported() {
            true => self.context(),
            false => Err(NO_PROCESSOR),
        }
    }

    fn channel(self, name: &'static str, context: Result<Context, &'static str>) -> Channel {
        Channel {
            name,
            parameters: self,
            context: context.ok(),
            accepts: AtomicU64::new(0),
            finished_accepts: AtomicU64::new(0),
            hits: AtomicU64::new(0),
        }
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
    pub fn ciphers(&self) -> String {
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
