// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/ssl_init_callback.cc, sql/ssl_acceptor_context_data.cc, sql/ssl_acceptor_context_status.cc, vio/viossl.cc,
// vio/viosslfactories.cc.

//! TLS for the connections of clients. `rustls` speaks the protocol, and `graviola` has the algorithms; the key exchange that is offered first
//! is X25519MLKEM768. What OpenSSL offers and rustls does not: cipher suites of TLS 1.2 without an ephemeral elliptic curve, and CCM.

use crate::certificates::{self, About, RsaKeys};
use crate::fix_paths::datadir;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use protocol::{Vio, VioType};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{CipherSuite, ProtocolVersion, RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use session::status_vars::register_status;
use session::{GLOBAL, SysStr, Thd, Value};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

/// `Ssl_acceptor_context_data`
pub struct Channel {
    config: Arc<ServerConfig>,
    about: About,
    ciphers: String,
}

/// The channel of the main port; `None` without certificates
static MAIN: RwLock<Option<Arc<Channel>>> = RwLock::new(None);

/// `Ssl_accepts`, `Ssl_finished_accepts`
static ACCEPTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The keys that take a password without TLS
static RSA_KEYS: OnceLock<Option<RsaKeys>> = OnceLock::new();

pub fn main_channel() -> Option<Arc<Channel>> {
    MAIN.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn rsa_keys() -> Option<&'static RsaKeys> {
    RSA_KEYS.get().and_then(Option::as_ref)
}

/// The value of an option that names a file; empty is none.
fn given(option: &SysStr) -> Option<PathBuf> {
    let text = option.as_deref().filter(|text| !text.is_empty())?;
    Some(PathBuf::from(String::from_utf8_lossy(text).into_owned()))
}

fn listed(option: &SysStr) -> Vec<String> {
    let text = String::from_utf8_lossy(option.as_deref().unwrap_or_default()).into_owned();
    let names = text.split([':', ',']).map(|name| name.trim().to_string());
    names
        .filter(|name| !name.is_empty() && !name.starts_with('!'))
        .collect()
}

/// The name that OpenSSL has for a cipher suite
fn cipher_name(suite: CipherSuite) -> String {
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

fn version_name(version: ProtocolVersion) -> &'static str {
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

/// The options of one channel
struct Parameters {
    ca: Option<PathBuf>,
    capath: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    crl: Option<PathBuf>,
    crlpath: Option<PathBuf>,
    versions: Vec<String>,
    ciphers: Vec<String>,
    ciphersuites: Option<Vec<String>>,
}

impl Parameters {
    /// `Ssl_init_callback_server_main::read_parameters`
    fn of_main() -> Parameters {
        Parameters {
            ca: given(&GLOBAL.ssl_ca.get()),
            capath: given(&GLOBAL.ssl_capath.get()),
            cert: given(&GLOBAL.ssl_cert.get()),
            key: given(&GLOBAL.ssl_key.get()),
            crl: given(&GLOBAL.ssl_crl.get()),
            crlpath: given(&GLOBAL.ssl_crlpath.get()),
            versions: listed(&GLOBAL.tls_version.get()),
            ciphers: listed(&GLOBAL.ssl_cipher.get()),
            ciphersuites: GLOBAL.tls_ciphersuites.get().map(|list| listed(&Some(list))),
        }
    }

    fn is_empty(&self) -> bool {
        let files = [&self.ca, &self.capath, &self.cert, &self.key, &self.crl, &self.crlpath];
        files.iter().all(|file| file.is_none())
    }

    fn provider(&self) -> CryptoProvider {
        let mut provider = rustls_graviola::default_provider();
        provider.cipher_suites.retain(|suite| {
            let name = cipher_name(suite.suite());
            match suite.tls13() {
                Some(_) => self.ciphersuites.as_ref().is_none_or(|list| list.contains(&name)),
                None => self.ciphers.is_empty() || self.ciphers.contains(&name),
            }
        });
        provider
    }

    /// `new_VioSSLFd`
    fn build(&self) -> Result<Channel, String> {
        let text = |e: &dyn std::fmt::Display| e.to_string();
        let (Some(cert), Some(key)) = (&self.cert, &self.key) else {
            return Err("Unable to get certificate".into());
        };
        let chain = CertificateDer::pem_file_iter(cert)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .ok()
            .filter(|chain| !chain.is_empty())
            .ok_or("Unable to get certificate")?;
        let about = certificates::about(&chain[0]).ok_or("Unable to get certificate")?;
        let key = PrivateKeyDer::from_pem_file(key).map_err(|_| "Unable to get private key")?;
        let provider = Arc::new(self.provider());
        let ciphers: Vec<String> = provider.cipher_suites.iter().map(|s| cipher_name(s.suite())).collect();
        let versions: Vec<_> = rustls::ALL_VERSIONS
            .iter()
            .copied()
            .filter(|v| {
                self.versions
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(version_name(v.version)))
            })
            .collect();
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&versions)
            .map_err(|e| text(&e))?;
        let mut roots = RootCertStore::empty();
        let authorities = self
            .ca
            .iter()
            .cloned()
            .chain(self.capath.iter().flat_map(|dir| files_of(dir)));
        for file in authorities {
            for certificate in CertificateDer::pem_file_iter(file).into_iter().flatten().flatten() {
                // One that is no authority by itself is passed over.
                let _ = roots.add(certificate);
            }
        }
        let builder = if roots.is_empty() {
            builder.with_no_client_auth()
        } else {
            let lists = self
                .crl
                .iter()
                .cloned()
                .chain(self.crlpath.iter().flat_map(|dir| files_of(dir)));
            let lists = lists.flat_map(|file| CertificateRevocationListDer::pem_file_iter(file).into_iter().flatten());
            // A certificate is checked if the client has one; whether it must is the account's.
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .with_crls(lists.flatten())
                .allow_unknown_revocation_status()
                .allow_unauthenticated()
                .build()
                .map_err(|e| text(&e))?;
            builder.with_client_cert_verifier(verifier)
        };
        let config = builder
            .with_single_cert(chain, key)
            .map_err(|_| "Private key does not match the certificate public key")?;
        Ok(Channel {
            config: Arc::new(config),
            about,
            ciphers: ciphers.join(":"),
        })
    }

    /// `warn_self_signed_ca_certs`
    fn warn_of_self_signed(&self) {
        let authorities = self
            .ca
            .iter()
            .cloned()
            .chain(self.capath.iter().flat_map(|dir| files_of(dir)));
        for file in authorities {
            if certificates::about_file(&file).is_some_and(|about| about.issuer == about.subject) {
                log_err!(WARNING_LEVEL, ER_CA_SELF_SIGNED, &file.to_string_lossy().into_owned());
            }
        }
    }
}

fn set_path(option: &session::sys_vars::CellStr, file: &str) {
    option.set(Some(file.as_bytes().into()));
}

/// `init_ssl_communication`, `provision_certs`, `init_rsa_keys`: in the data directory, which is the current one
pub fn init(initialize: bool) {
    debug_assert!(!datadir().is_empty());
    if !rustls_graviola_works() {
        log_err!(
            WARNING_LEVEL,
            ER_SSL_LIBRARY_ERROR,
            "TLS needs a processor with AVX2 and ADX"
        );
    } else {
        init_main(initialize);
    }
    let (private, public) = (
        GLOBAL.caching_sha2_password_private_key_path.get(),
        GLOBAL.caching_sha2_password_public_key_path.get(),
    );
    let of = |option: &SysStr| given(option).map_or(String::new(), |path| path.to_string_lossy().into_owned());
    let (private, public) = (of(&private), of(&public));
    let is_default = private == certificates::PRIVATE_KEY && public == certificates::PUBLIC_KEY;
    let is_there = |file: &str| Path::new(file).exists();
    if GLOBAL.caching_sha2_password_auto_generate_rsa_keys.get()
        && is_default
        && !is_there(&private)
        && !is_there(&public)
        && certificates::generate_rsa_keys().is_ok()
    {
        log_err!(
            INFORMATION_LEVEL,
            ER_AUTH_KEYS_SAVED_TO_DATADIR,
            "--caching_sha2_password_auto_generate_rsa_keys"
        );
    }
    if !initialize {
        let _ = RSA_KEYS.set(RsaKeys::read(&private, &public));
    }
}

fn rustls_graviola_works() -> bool {
    graviola::util::is_cpu_supported()
}

fn init_main(initialize: bool) {
    use certificates::{CA_CERT, SERVER_CERT, SERVER_KEY};
    let mut parameters = Parameters::of_main();
    if parameters.is_empty() {
        // `auto_detect_ssl`
        let found = [CA_CERT, SERVER_CERT, SERVER_KEY].map(|file| Path::new(file).exists());
        let all = found == [true; 3];
        let made = !all
            && found == [false; 3]
            && GLOBAL.auto_generate_certs.get()
            && certificates::generate_certificates().is_ok();
        if all {
            log_err!(
                INFORMATION_LEVEL,
                ER_SSL_TRYING_DATADIR_DEFAULTS,
                CA_CERT,
                SERVER_CERT,
                SERVER_KEY
            );
        }
        if all || made {
            set_path(&GLOBAL.ssl_ca, CA_CERT);
            set_path(&GLOBAL.ssl_cert, SERVER_CERT);
            set_path(&GLOBAL.ssl_key, SERVER_KEY);
            parameters = Parameters::of_main();
        }
    }
    register();
    // `tls_version=''` turns it off.
    if initialize || parameters.is_empty() || parameters.versions.is_empty() {
        return;
    }
    parameters.warn_of_self_signed();
    match parameters.build() {
        Ok(channel) => *MAIN.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(channel)),
        Err(error) => log_err!(WARNING_LEVEL, ER_SSL_LIBRARY_ERROR, &error),
    }
}

/// `ALTER INSTANCE RELOAD TLS`: new connections get what the options say now.
pub fn reload(thd: &mut Thd, rollback_on_error: bool) -> Result<(), session::Reported> {
    match Parameters::of_main().build() {
        Ok(channel) => *MAIN.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(channel)),
        Err(error) if rollback_on_error => {
            return Err(thd.my_error(ER_SSL_LIBRARY_ERROR, &[(&error).into()]));
        }
        Err(error) => {
            log_err!(ERROR_LEVEL, ER_SSL_LIBRARY_ERROR, &error);
            thd.push_warning(session::Severity::Warning, ER_SSL_LIBRARY_ERROR, &[(&error).into()]);
            *MAIN.write().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    Ok(())
}

/// The status variables `Ssl_…`; those of a session are in its shared part.
fn register() {
    fn text(text: Option<String>) -> Value {
        Value::Str(text.unwrap_or_default().as_bytes().into())
    }
    register_status("Ssl_cipher", |thd| text(thd.shared.ssl().map(|s| s.cipher)));
    register_status("Ssl_accepts", |_| Value::Uint(ACCEPTS[0].load(Relaxed)));
    register_status("Ssl_finished_accepts", |_| Value::Uint(ACCEPTS[1].load(Relaxed)));
    register_status("Ssl_version", |thd| text(thd.shared.ssl().map(|s| s.version)));
    register_status("Ssl_cipher_list", |thd| {
        let used = thd.shared.ssl();
        text(used.and_then(|_| main_channel()).map(|channel| channel.ciphers.clone()))
    });
    register_status("Ssl_server_not_before", |_| {
        text(main_channel().map(|c| c.about.not_before.clone()))
    });
    register_status("Ssl_server_not_after", |_| {
        text(main_channel().map(|c| c.about.not_after.clone()))
    });
    // SSL_VERIFY_PEER | SSL_VERIFY_CLIENT_ONCE
    register_status("Ssl_ctx_verify_mode", |_| {
        Value::Uint(if main_channel().is_some() { 5 } else { 0 })
    });
    register_status("Ssl_verify_mode", |thd| {
        Value::Uint(if thd.shared.ssl().is_some() { 5 } else { 0 })
    });
    register_status("Ssl_ctx_verify_depth", |_| {
        Value::Uint(if main_channel().is_some() {
            u64::from(u32::MAX)
        } else {
            0
        })
    });
    register_status("Ssl_verify_depth", |thd| {
        Value::Uint(if thd.shared.ssl().is_some() {
            u64::from(u32::MAX)
        } else {
            0
        })
    });
    register_status("Ssl_default_timeout", |thd| {
        Value::Uint(if thd.shared.ssl().is_some() { 7200 } else { 0 })
    });
    register_status("Ssl_session_cache_mode", |_| {
        text(Some(if main_channel().is_some() {
            "SERVER".into()
        } else {
            "NONE".into()
        }))
    });
}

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
    /// Of the certificate that the client has shown, and that was checked
    pub peer: Option<About>,
}

/// `sslaccept`: the client has said that it wants TLS. Without an answer that fits the connection is over.
pub fn accept(vio: Box<dyn Vio>, channel: &Channel) -> io::Result<TlsVio> {
    ACCEPTS[0].fetch_add(1, Relaxed);
    let mut connection = ServerConnection::new(channel.config.clone()).map_err(io::Error::other)?;
    let mut plain = Plain(vio);
    while connection.is_handshaking() {
        connection.complete_io(&mut plain)?;
    }
    ACCEPTS[1].fetch_add(1, Relaxed);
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
        peer,
    })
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

#[test]
fn ciphers_have_the_names_of_openssl() {
    let names = [
        (CipherSuite::TLS13_AES_256_GCM_SHA384, "TLS_AES_256_GCM_SHA384"),
        (
            CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            "ECDHE-RSA-AES128-GCM-SHA256",
        ),
        (
            CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
            "ECDHE-RSA-CHACHA20-POLY1305",
        ),
    ];
    assert!(names.iter().all(|(suite, name)| cipher_name(*suite) == *name));
}

/// The key exchange that this server takes first is the hybrid one with ML-KEM.
#[test]
fn the_first_key_exchange_is_post_quantum() {
    let groups = rustls_graviola::default_provider().kx_groups;
    assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
}
