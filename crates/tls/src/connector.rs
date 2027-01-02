// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viosslfactories.cc (new_VioSSLConnectorFd), vio/viossl.cc (sslconnect), sql-common/client.cc (cli_establish_ssl).

//! TLS from this server to another one.

use crate::certificates::{has_name, public_key_of_version_1};
use crate::channel::{BAD_PATHS, NO_PROCESSOR, Parameters};
use crate::{Plain, TlsVio, shake_hands};
use protocol::Vio;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier, verify_server_name};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, IpAddr, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, Error, SignatureScheme};
use std::io;
use std::sync::Arc;

const NO_CIPHERS: &str = "error:0A0000B5:SSL routines::no ciphers available";

/// How much is asked of the server's certificate
#[derive(Debug)]
enum Check {
    /// `SSL_VERIFY_NONE`: no authority is given to check it with.
    Nothing,
    /// That an authority stands for it, and with a name that it is the one of this host. Without a verifier no authority was found.
    Authority(Option<Arc<WebPkiServerVerifier>>, Option<String>),
}

#[derive(Debug)]
struct Verifier {
    check: Check,
    /// What the files of the authorities have
    trusted: Vec<CertificateDer<'static>>,
    provider: Arc<CryptoProvider>,
}

impl Verifier {
    /// Whether an authority stands for the certificate. OpenSSL takes one of the authorities as the server's own, too, which `webpki` refuses
    /// after it has looked at the time.
    fn verify_authority(
        &self,
        verifier: &WebPkiServerVerifier,
        certificate: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<(), Error> {
        // The name is looked at last and apart from this.
        let any = ServerName::IpAddress(IpAddr::V4([0; 4].into()));
        match verifier.verify_server_cert(certificate, others, &any, &[], now) {
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(()),
            Err(Error::InvalidCertificate(CertificateError::Other(e)))
                if e.to_string() == "CaUsedAsEndEntity" && self.trusted.iter().any(|known| known == certificate) =>
            {
                Ok(())
            }
            verified => verified.map(drop),
        }
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let verified = Ok(ServerCertVerified::assertion());
        let (verifier, host) = match &self.check {
            Check::Nothing => return verified,
            Check::Authority(None, _) => return Err(CertificateError::UnknownIssuer.into()),
            Check::Authority(Some(verifier), host) => (verifier, host),
        };
        self.verify_authority(verifier, certificate, others, now)?;
        let Some(host) = host else { return verified };
        let parsed = ParsedCertificate::try_from(certificate)?;
        let by_name = ServerName::try_from(host.as_str()).is_ok_and(|name| verify_server_name(&parsed, &name).is_ok());
        match by_name || has_name(certificate, host) {
            true => verified,
            false => Err(CertificateError::NotValidForName.into()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let known = &self.provider.signature_verification_algorithms;
        let Some((_, algorithm, key)) = public_key_of_version_1(certificate) else {
            return rustls::crypto::verify_tls12_signature(message, certificate, signed, known);
        };
        let of_scheme = known.mapping.iter().filter(|(scheme, _)| *scheme == signed.scheme);
        let mut algorithms = of_scheme.flat_map(|(_, algorithms)| algorithms.iter());
        let is_valid = algorithms.any(|a| {
            a.public_key_alg_id().as_ref() == algorithm && a.verify_signature(key, message, signed.signature()).is_ok()
        });
        match is_valid {
            true => Ok(HandshakeSignatureValid::assertion()),
            false => Err(CertificateError::BadSignature.into()),
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let known = &self.provider.signature_verification_algorithms;
        match public_key_of_version_1(certificate) {
            Some((whole, ..)) => {
                verify_tls13_signature_with_raw_key(message, &SubjectPublicKeyInfoDer::from(whole), signed, known)
            }
            None => rustls::crypto::verify_tls13_signature(message, certificate, signed, known),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// `new_VioSSLConnectorFd`. `host`: the name that the certificate must have
fn config(parameters: &Parameters, host: Option<&str>) -> Result<ClientConfig, &'static str> {
    if !graviola::util::is_cpu_supported() {
        return Err(NO_PROCESSOR);
    }
    let versions = parameters.versions()?;
    let provider = Arc::new(parameters.provider()?);
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&versions)
        .map_err(|_| NO_CIPHERS)?;
    let trusted = parameters.trusted()?;
    let lists = parameters.revocation_lists()?;
    let check = if parameters.ca.is_none() && parameters.capath.is_none() {
        Check::Nothing
    } else {
        let roots = Parameters::roots(&trusted);
        let verifier = match roots.is_empty() {
            true => None,
            false => {
                let builder = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone());
                let builder = builder.with_crls(lists).enforce_revocation_expiration();
                Some(builder.build().map_err(|_| BAD_PATHS)?)
            }
        };
        Check::Authority(verifier, host.map(str::to_string))
    };
    let verifier = Verifier {
        check,
        trusted,
        provider: provider.clone(),
    };
    let builder = builder.dangerous().with_custom_certificate_verifier(Arc::new(verifier));
    let mut config = match parameters.certificate(&provider)? {
        Some(certificate) => builder.with_client_cert_resolver(certificate),
        None => builder.with_no_client_auth(),
    };
    config.enable_sni = false;
    config.resumption = Resumption::disabled();
    Ok(config)
}

/// `ERR_error_string_n` of what has ended the handshake
fn openssl_error(e: &io::Error) -> String {
    let coded = |code: u32, reason: &str| format!("error:0A{code:06X}:SSL routines::{reason}");
    let Some(error) = e.get_ref().and_then(|e| e.downcast_ref::<Error>()) else {
        return match e.kind() {
            io::ErrorKind::UnexpectedEof => coded(294, "unexpected eof while reading"),
            _ => "error:00000000:lib(0)::reason(0)".into(),
        };
    };
    match error {
        Error::InvalidCertificate(_) | Error::InvalidCertRevocationList(_) => coded(134, "certificate verify failed"),
        Error::AlertReceived(alert) => {
            let number = u8::from(*alert);
            let text = match number {
                10 => "ssl/tls alert unexpected message",
                20 => "ssl/tls alert bad record mac",
                40 => "ssl/tls alert handshake failure",
                42 => "ssl/tls alert bad certificate",
                43 => "ssl/tls alert unsupported certificate",
                44 => "ssl/tls alert certificate revoked",
                45 => "ssl/tls alert certificate expired",
                46 => "ssl/tls alert certificate unknown",
                47 => "ssl/tls alert illegal parameter",
                48 => "tlsv1 alert unknown ca",
                49 => "tlsv1 alert access denied",
                50 => "tlsv1 alert decode error",
                51 => "tlsv1 alert decrypt error",
                70 => "tlsv1 alert protocol version",
                71 => "tlsv1 alert insufficient security",
                80 => "tlsv1 alert internal error",
                116 => "tlsv13 alert certificate required",
                _ => {
                    return coded(
                        1000 + u32::from(number),
                        &format!("reason({})", 1000 + u32::from(number)),
                    );
                }
            };
            coded(1000 + u32::from(number), text)
        }
        other => other.to_string(),
    }
}

/// `sslconnect`: TLS on a connection whose server has been told that it comes. `host` is given if the certificate must be of this host
/// (`SSL_MODE_VERIFY_IDENTITY`); whether it is checked at all depends on the authorities. The error is what stands behind `SSL connection error`.
pub fn connect(
    vio: Box<dyn Vio>,
    parameters: &Parameters,
    host: Option<&str>,
) -> Result<TlsVio<ClientConnection>, String> {
    let config = config(parameters, host)?;
    // The name is the verifier's matter.
    let name = ServerName::IpAddress(IpAddr::V4([0; 4].into()));
    let connection = ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    shake_hands(connection, Plain(vio)).map_err(|e| openssl_error(&e))
}
