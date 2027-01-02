// Copyright (c) 2026, the myrust contributors.

//! A client of `rustls` against [`accept`], with the certificates that the server makes for itself.

use super::{connect as connect_to, *};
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
        let (channel, error) = parameters.build("test", false);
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

/// `SSL_MODE_REQUIRED`, `SSL_MODE_VERIFY_CA` and `SSL_MODE_VERIFY_IDENTITY`. What is expected was recorded with the client of MySQL 9.7.4.
#[test]
fn a_server_is_checked_as_far_as_it_is_asked_for() {
    use certificates::{SUBJECT_ALT_NAME, certificate, constraints, extension, new_key, pem, write_key};
    let dir = std::env::temp_dir().join(format!("myrust-tls-to-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (ca_key, key) = (new_key().unwrap(), new_key().unwrap());
    write_key(&dir.join("ca.key"), &ca_key).unwrap();
    write_key(&dir.join("server.key"), &key).unwrap();
    // dNSName and iPAddress
    let names = b"\x30\x10\x82\x08elsewher\x87\x04\x7f\0\0\x01";
    let names = [constraints(false), extension(SUBJECT_ALT_NAME, names)].concat();
    for (name, subject, key, issuer, extensions) in [
        ("ca", "ca", &ca_key, "ca", &constraints(true)),
        ("plain", "db.site.test", &key, "ca", &constraints(false)),
        ("names", "db.site.test", &key, "ca", &names),
        ("star", "*.site.test", &key, "ca", &constraints(false)),
        ("short", "*.test", &key, "ca", &constraints(false)),
        ("foreign", "db.site.test", &key, "another", &constraints(false)),
        ("v1", "db.site.test", &key, "ca", &Vec::new()),
        ("foreignv1", "db.site.test", &key, "another", &Vec::new()),
        ("authority", "db.site.test", &key, "ca", &constraints(true)),
        ("foreignauthority", "db.site.test", &key, "another", &constraints(true)),
    ] {
        let made = certificate(2, subject, key, issuer, &ca_key, extensions).unwrap();
        std::fs::write(file(name), pem("CERTIFICATE", &made)).unwrap();
    }
    const FAILED: &str = "error:0A000086:SSL routines::certificate verify failed";
    let run = |server: &str, versions: &str, client: &Parameters, host: Option<&str>| {
        let is_ca = server == "ca";
        let key = if is_ca { "ca.key" } else { "server.key" };
        let parameters = Parameters {
            cert: Some(file(server)),
            key: Some(file(key)),
            version: Some(versions.into()),
            ..Parameters::default()
        };
        // It has no authority here.
        let (channel, error) = parameters.build("test", false);
        assert_eq!(error.is_none(), is_ca);
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut vio = accept(Box::new(Socket(ours)), &channel)?;
            vio.write(b"hello")
        });
        let answer = connect_to(Box::new(Socket(theirs)), client, host).map(|mut vio| {
            let mut text = [0; 5];
            assert_eq!(vio.read(&mut text).unwrap(), 5);
            vio.info().version.to_string()
        });
        let served = server.join().unwrap();
        answer.unwrap_or_else(|e| {
            // Who checks the certificate says so to the other side.
            let told = served.unwrap_err().to_string();
            assert!(e != FAILED || told.contains("alert"), "{told}");
            e
        })
    };
    const BOTH: &str = "TLSv1.2,TLSv1.3";
    let none = Parameters::default();
    let with_ca = Parameters {
        ca: Some(file("ca")),
        ..Parameters::default()
    };
    for (server, client, host, expected) in [
        ("plain", &none, None, "TLSv1.3"),
        ("foreign", &none, None, "TLSv1.3"),
        ("v1", &none, None, "TLSv1.3"),
        ("v1", &with_ca, None, "TLSv1.3"),
        ("v1", &with_ca, Some("db.site.test"), "TLSv1.3"),
        ("v1", &with_ca, Some("site.test"), FAILED),
        ("foreignv1", &with_ca, None, FAILED),
        ("authority", &with_ca, Some("db.site.test"), "TLSv1.3"),
        ("foreignauthority", &with_ca, None, FAILED),
        ("plain", &with_ca, None, "TLSv1.3"),
        ("foreign", &with_ca, None, FAILED),
        ("ca", &with_ca, None, "TLSv1.3"),
        ("ca", &with_ca, Some("ca"), "TLSv1.3"),
        ("ca", &with_ca, Some("db.site.test"), FAILED),
        ("plain", &with_ca, Some("DB.site.test"), "TLSv1.3"),
        ("plain", &with_ca, Some("site.test"), FAILED),
        ("foreign", &with_ca, Some("db.site.test"), FAILED),
        ("names", &with_ca, Some("db.site.test"), FAILED),
        ("names", &with_ca, Some("elsewher"), "TLSv1.3"),
        ("names", &with_ca, Some("127.0.0.1"), "TLSv1.3"),
        ("names", &with_ca, Some("127.0.0.2"), FAILED),
        ("star", &with_ca, Some("db.site.test"), "TLSv1.3"),
        ("star", &with_ca, Some("a.db.site.test"), FAILED),
        ("short", &with_ca, Some("site.test"), FAILED),
    ] {
        assert_eq!(run(server, BOTH, client, host), expected, "{server} {host:?}");
        if server == "v1" || host.is_none() && expected == FAILED {
            assert_eq!(run(server, "TLSv1.2", client, host), expected.replace("v1.3", "v1.2"));
        }
    }
    let old = Parameters {
        version: Some("TLSv1.2".into()),
        ..Parameters::default()
    };
    let refused = "error:0A00042E:SSL routines::tlsv1 alert protocol version";
    assert_eq!(run("plain", "TLSv1.3", &old, None), refused);
    let nowhere = Parameters {
        ca: Some(file("nowhere")),
        ..Parameters::default()
    };
    let refused = "SSL_CTX_set_default_verify_paths failed";
    assert_eq!(run("plain", BOTH, &nowhere, None), refused);
    std::fs::remove_dir_all(&dir).unwrap();
}
