// Copyright (c) 2026, the myrust contributors.

//! A client of `rustls` against [`accept`], with the certificates that the server makes for itself.

use super::*;
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CipherSuite, ClientConfig, ClientConnection, DigitallySignedStruct, NamedGroup, SignatureScheme};
use std::os::unix::net::UnixStream;

struct Socket(UnixStream);

impl Vio for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.0.set_read_timeout(timeout).unwrap();
    }
    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.0.set_write_timeout(timeout).unwrap();
    }
    fn vio_type(&self) -> VioType {
        VioType::Socket
    }
    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(|| {})
    }
}

/// The certificates have no name of a host, which a client of MySQL asks for only on demand. The signatures are checked.
#[derive(Debug)]
struct AnyName(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyName {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, certificate, signed, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, certificate, signed, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// What the server saw of a connection that a client has used, and the key exchange, which a resumed session of TLS 1.2 has not
fn connect(channel: &Arc<Channel>, config: &Arc<ClientConfig>) -> (SslInfo, Option<NamedGroup>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let server = std::thread::spawn({
        let channel = channel.clone();
        move || {
            let mut vio = accept(Box::new(Socket(ours)), &channel).unwrap();
            let mut text = [0; 4];
            assert_eq!(vio.read(&mut text).unwrap(), 4);
            vio.write(&text).unwrap();
            vio.info()
        }
    });
    let client = ClientConnection::new(config.clone(), "localhost".try_into().unwrap()).unwrap();
    let mut stream = StreamOwned::new(client, theirs);
    stream.write_all(b"ping").unwrap();
    let mut text = [0; 4];
    stream.read_exact(&mut text).unwrap();
    assert_eq!(&text, b"ping");
    let used = stream.conn.negotiated_key_exchange_group().map(|group| group.name());
    (server.join().unwrap(), used)
}

#[test]
fn a_client_gets_a_hybrid_key_exchange_and_its_session_again() {
    let dir = std::env::temp_dir().join(format!("myrust-tls-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    certificates::generate_certificates(&dir).unwrap();
    let file = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
    let parameters = Parameters {
        ca: file(certificates::CA_CERT),
        cert: file(certificates::SERVER_CERT),
        key: file(certificates::SERVER_KEY),
        session_cache_mode: true,
        session_cache_timeout: 300,
        ..Parameters::default()
    };
    let without = |change: fn(&mut Parameters)| {
        let mut parameters = parameters.clone();
        change(&mut parameters);
        let (channel, error) = parameters.build("test");
        assert_eq!(channel.have_ssl(), error.is_none());
        (Arc::new(channel), error)
    };
    let (channel, error) = without(|_| {});
    assert_eq!(error, None);
    let errors = [
        without(|p| (p.cert, p.key) = (None, None)).1,
        without(|p| p.cert = Some("nowhere".into())).1,
        without(|p| p.key = p.cert.clone()).1,
        without(|p| p.ca = Some("nowhere".into())).1,
        without(|p| p.crl = p.cert.clone()).1,
        without(|p| p.version = Some(String::new())).1,
        without(|p| p.cipher = Some("AES128-SHA".into())).1,
    ];
    let errors = errors.map(|error| error.unwrap_or("none"));
    assert_eq!(
        errors,
        [
            "SSL context is not usable without certificate and private key",
            "Unable to get certificate",
            "Unable to get private key",
            "SSL_CTX_set_default_verify_paths failed",
            "SSL_CTX_set_default_verify_paths failed",
            "TLS version is invalid",
            "Failed to set ciphers to use",
        ]
    );
    let (expiring, _) = without(|p| p.session_cache_timeout = 0);
    let (forgetful, _) = without(|p| p.session_cache_mode = false);
    std::fs::remove_dir_all(&dir).unwrap();
    let provider = Arc::new(rustls_graviola::default_provider());
    let cases = [
        (&rustls::version::TLS13, NamedGroup::X25519MLKEM768, "TLSv1.3"),
        (&rustls::version::TLS12, NamedGroup::secp384r1, "TLSv1.2"),
    ];
    for (version, group, name) in cases {
        let client = || {
            let mut config = ClientConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[version])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyName(provider.clone())))
                .with_no_client_auth();
            config.resumption = Resumption::in_memory_sessions(8);
            Arc::new(config)
        };
        let config = client();
        let (first, used) = connect(&channel, &config);
        assert_eq!((used, &first.version[..], first.is_reused), (Some(group), name, false));
        assert!(connect(&channel, &config).0.is_reused, "{name}");
        for channel in [&expiring, &forgetful] {
            let config = client();
            connect(channel, &config);
            assert!(!connect(channel, &config).0.is_reused, "{name}");
        }
    }
    let count = |name: &str| channel.properties().into_iter().find(|p| p.0 == name).unwrap().1;
    assert_eq!(
        (&count("Ssl_accepts")[..], &count("Ssl_session_cache_hits")[..]),
        ("4", "2")
    );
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
