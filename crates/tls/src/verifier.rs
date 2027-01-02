// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vio/viosslfactories.cc (new_VioSSLFd, new_VioSSLAcceptorFd).

//! What the other side's certificate is checked with, whichever side this is. `webpki` has the last word on all it can read.

use crate::certificates::public_key_of_version_1;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};
use std::sync::Arc;
use x509::{Context, Purpose};

#[derive(Debug)]
pub(crate) struct Authorities {
    /// What their files have
    pub trusted: Vec<CertificateDer<'static>>,
    pub lists: Vec<CertificateRevocationListDer<'static>>,
    pub algorithms: WebPkiSupportedAlgorithms,
}

impl Authorities {
    /// Those that `webpki` refuses and OpenSSL takes: of version 1, and an authority's own
    pub fn is_for_us(&self, certificate: &CertificateDer) -> bool {
        public_key_of_version_1(certificate).is_some()
            || x509::is_authority(certificate)
            || self.trusted.contains(certificate)
    }

    pub fn verify(
        &self,
        certificate: &CertificateDer,
        others: &[CertificateDer],
        purpose: Purpose,
        now: UnixTime,
    ) -> Result<(), Error> {
        let lists: Vec<&[u8]> = self.lists.iter().map(|c| &**c).collect();
        let context = Context {
            trusted: &self.trusted.iter().map(|c| &**c).collect::<Vec<_>>(),
            untrusted: &others.iter().map(|c| &**c).collect::<Vec<_>>(),
            crls: (!lists.is_empty()).then_some(&lists),
            purpose: Some(purpose),
            now: now.as_secs(),
            algorithms: &self.algorithms,
        };
        context.verify(certificate).map_err(|flaw| {
            let error = match flaw {
                x509::HAS_EXPIRED => CertificateError::Expired,
                x509::NOT_YET_VALID => CertificateError::NotValidYet,
                x509::REVOKED => CertificateError::Revoked,
                x509::SIGNATURE_FAILURE => CertificateError::BadSignature,
                x509::NO_ISSUER | x509::NO_ISSUER_LOCALLY | x509::SELF_SIGNED | x509::SELF_SIGNED_IN_CHAIN => {
                    CertificateError::UnknownIssuer
                }
                _ => CertificateError::ApplicationVerificationFailure,
            };
            error.into()
        })
    }

    pub fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let Some((_, algorithm, key)) = public_key_of_version_1(certificate) else {
            return rustls::crypto::verify_tls12_signature(message, certificate, signed, &self.algorithms);
        };
        let of_scheme = self
            .algorithms
            .mapping
            .iter()
            .filter(|(scheme, _)| *scheme == signed.scheme);
        let mut algorithms = of_scheme.flat_map(|(_, algorithms)| algorithms.iter());
        let is_valid = algorithms.any(|a| {
            a.public_key_alg_id().as_ref() == algorithm && a.verify_signature(key, message, signed.signature()).is_ok()
        });
        match is_valid {
            true => Ok(HandshakeSignatureValid::assertion()),
            false => Err(CertificateError::BadSignature.into()),
        }
    }

    pub fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let known = &self.algorithms;
        match public_key_of_version_1(certificate) {
            Some((whole, ..)) => {
                verify_tls13_signature_with_raw_key(message, &SubjectPublicKeyInfoDer::from(whole), signed, known)
            }
            None => rustls::crypto::verify_tls13_signature(message, certificate, signed, known),
        }
    }
}

/// The certificate of a client is checked if it has one; whether it must is the account's.
#[derive(Debug)]
pub(crate) struct ClientVerifier {
    pub webpki: Arc<dyn ClientCertVerifier>,
    pub authorities: Authorities,
}

impl ClientCertVerifier for ClientVerifier {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.webpki.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        certificate: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if self.authorities.is_for_us(certificate) {
            self.authorities.verify(certificate, others, Purpose::SslClient, now)?;
            return Ok(ClientCertVerified::assertion());
        }
        self.webpki.verify_client_cert(certificate, others, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.authorities.verify_tls12_signature(message, certificate, signed)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.authorities.verify_tls13_signature(message, certificate, signed)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.authorities.algorithms.supported_schemes()
    }
}
