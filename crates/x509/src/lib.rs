// Copyright 1995-2026 The OpenSSL Project Authors. All Rights Reserved.
// Copyright (c) 2026, the myrust authors.
// SPDX-License-Identifier: Apache-2.0
// Ported from OpenSSL 3.5, crypto/x509/x509_vfy.c, crypto/x509/v3_purp.c, crypto/x509/x509_txt.c.

//! Whether a certificate is good, as OpenSSL answers it: for the certificate of this server, and for those that `webpki` does not take,
//! which are of version 1 or are themselves among the authorities.

use rustls::crypto::WebPkiSupportedAlgorithms;

/// Why a certificate is none to rely on (`X509_verify_cert_error_string`)
pub type Flaw = &'static str;

pub const HAS_EXPIRED: Flaw = "certificate has expired";
pub const NOT_YET_VALID: Flaw = "certificate is not yet valid";
pub const REVOKED: Flaw = "certificate revoked";
pub const SIGNATURE_FAILURE: Flaw = "certificate signature failure";
pub const NO_ISSUER_LOCALLY: Flaw = "unable to get local issuer certificate";
pub const NO_ISSUER: Flaw = "unable to get issuer certificate";
pub const SELF_SIGNED: Flaw = "self-signed certificate";
pub const SELF_SIGNED_IN_CHAIN: Flaw = "self-signed certificate in certificate chain";
const UNSPECIFIED: Flaw = "unspecified certificate verification error";
const BAD_NOT_BEFORE: Flaw = "format error in certificate's notBefore field";
const BAD_NOT_AFTER: Flaw = "format error in certificate's notAfter field";
const TOO_LONG: Flaw = "certificate chain too long";
const INVALID_CA: Flaw = "invalid CA certificate";
const PATH_TOO_LONG: Flaw = "path length constraint exceeded";
const INVALID_PURPOSE: Flaw = "unsuitable certificate purpose";
const NO_CERT_SIGN: Flaw = "key usage does not include certificate signing";
const UNHANDLED_CRITICAL: Flaw = "unhandled critical extension";
const UNSUPPORTED_CONSTRAINT: Flaw = "unsupported name constraint type";
const NO_CRL: Flaw = "unable to get certificate CRL";
const NO_CRL_SIGN: Flaw = "key usage does not include CRL signing";
const CRL_SCOPE: Flaw = "different CRL scope";
const CRL_NOT_YET_VALID: Flaw = "CRL is not yet valid";
const CRL_HAS_EXPIRED: Flaw = "CRL has expired";
const CRL_BAD_LAST_UPDATE: Flaw = "format error in CRL's lastUpdate field";
const CRL_BAD_NEXT_UPDATE: Flaw = "format error in CRL's nextUpdate field";
const CRL_SIGNATURE_FAILURE: Flaw = "CRL signature failure";
const CRL_UNHANDLED_CRITICAL: Flaw = "unhandled critical CRL extension";

/// The default of `X509_VERIFY_PARAM::depth`
const MAX_DEPTH: usize = 100;

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

const KU_DIGITAL_SIGNATURE: u16 = 0x8000;
const KU_KEY_ENCIPHERMENT: u16 = 0x2000;
const KU_KEY_AGREEMENT: u16 = 0x0800;
const KU_KEY_CERT_SIGN: u16 = 0x0400;
const KU_CRL_SIGN: u16 = 0x0200;

/// What the certificate is shown for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    SslClient,
    SslServer,
}

/// `AUTHORITY_KEYID`
#[derive(Default)]
struct AuthorityKeyId<'a> {
    keyid: Option<&'a [u8]>,
    /// The first name of a directory in it
    issuer: Option<Vec<u8>>,
    serial: Option<&'a [u8]>,
}

/// `X509`, as far as it is asked for. Names are in the form in which they are compared.
struct X509<'a> {
    der: &'a [u8],
    body: &'a [u8],
    is_version_1: bool,
    serial: &'a [u8],
    issuer: Vec<u8>,
    not_before: (u8, &'a [u8]),
    not_after: (u8, &'a [u8]),
    subject: Vec<u8>,
    key_algorithm: &'a [u8],
    key: &'a [u8],
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    /// `EXFLAG_BCONS`, and whether it is an authority
    constraints: Option<(bool, Option<usize>)>,
    key_usage: Option<u16>,
    extended_key_usage: Option<Vec<&'a [u8]>>,
    subject_key_id: Option<&'a [u8]>,
    authority_key_id: AuthorityKeyId<'a>,
    /// `DIST_POINT`s
    distribution_points: &'a [u8],
    has_unknown_critical: bool,
    has_name_constraints: bool,
}

/// `X509_CRL`
struct Crl<'a> {
    body: &'a [u8],
    issuer: Vec<u8>,
    last_update: (u8, &'a [u8]),
    next_update: Option<(u8, &'a [u8])>,
    revoked: &'a [u8],
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    authority_key_id: AuthorityKeyId<'a>,
    /// `issuingDistributionPoint`
    distribution_point: Option<IssuingPoint<'a>>,
    has_unknown_critical: bool,
}

#[derive(Default)]
struct IssuingPoint<'a> {
    names: Option<&'a [u8]>,
    only_user: bool,
    only_ca: bool,
}

/// One element at the start of `from`: its tag and content; `from` goes on behind it.
pub fn element<'a>(from: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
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

/// Year, month, day, hour, minute, second of a number of seconds since 1970, in UTC
pub fn civil(seconds: u64) -> [u64; 6] {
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

/// All elements of a sequence
fn elements(mut content: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || element(&mut content))
}

fn sequence<'a>(from: &mut &'a [u8]) -> Option<&'a [u8]> {
    element(from)
        .filter(|(tag, _)| *tag == SEQUENCE)
        .map(|(_, content)| content)
}

/// A bit string of whole bytes
fn bits<'a>(from: &mut &'a [u8]) -> Option<&'a [u8]> {
    element(from).filter(|(tag, _)| *tag == 0x03)?.1.strip_prefix(&[0])
}

/// What `X509_NAME_cmp` compares: texts in UTF-8 and lower case, each space between words once.
fn canonical(name: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(name.len());
    let mut put = |tag: u8, content: &[u8]| {
        out.push(tag);
        out.extend((content.len() as u32).to_be_bytes());
        out.extend(content);
    };
    for (tag, set) in elements(name) {
        if tag != SET {
            return None;
        }
        put(SET, &[]);
        for (_, mut pair) in elements(set) {
            put(SEQUENCE, element(&mut pair)?.1);
            let (kind, value) = element(&mut pair)?;
            let text = match kind {
                // UTF8String, PrintableString, TeletexString, IA5String, VisibleString
                0x0C | 0x13 | 0x14 | 0x16 | 0x1A => value.to_vec(),
                0x1E => {
                    let units = value.as_chunks().0.iter().map(|unit| u16::from_be_bytes(*unit));
                    let text: Result<String, _> = char::decode_utf16(units).collect();
                    text.ok()?.into_bytes()
                }
                0x1C => {
                    let chars = value.as_chunks().0.iter();
                    let chars = chars.map(|c| char::from_u32(u32::from_be_bytes(*c)));
                    chars.collect::<Option<String>>()?.into_bytes()
                }
                other => {
                    put(other, value);
                    continue;
                }
            };
            let words = text
                .split(|c| c.is_ascii_whitespace() || *c == 0x0B)
                .filter(|word| !word.is_empty());
            put(0x0C, &words.collect::<Vec<_>>().join(&b' ').to_ascii_lowercase());
        }
    }
    Some(out)
}

/// The extensions: name, whether critical, value
fn extensions(list: &[u8]) -> Option<Vec<(&[u8], bool, &[u8])>> {
    let one = |(_, mut extension)| {
        let (_, oid) = element(&mut extension)?;
        let mut value = element(&mut extension)?;
        let is_critical = value.0 == 0x01 && value.1 != [0];
        if value.0 == 0x01 {
            value = element(&mut extension)?;
        }
        (value.0 == 0x04).then_some((oid, is_critical, value.1))
    };
    elements(list).map(one).collect()
}

fn authority_key_id(mut value: &[u8]) -> Option<AuthorityKeyId<'_>> {
    let mut id = AuthorityKeyId::default();
    for (tag, content) in elements(sequence(&mut value)?) {
        match tag {
            0x80 => id.keyid = Some(content),
            0xA1 => {
                let directory = elements(content).find(|(kind, _)| *kind == 0xA4);
                if let Some((_, mut name)) = directory {
                    id.issuer = Some(canonical(sequence(&mut name)?)?);
                }
            }
            0x82 => id.serial = Some(content),
            _ => {}
        }
    }
    Some(id)
}

impl<'a> X509<'a> {
    fn parse(der: &'a [u8]) -> Option<X509<'a>> {
        let mut whole = sequence(&mut &*der)?;
        let start = whole;
        let mut rest = sequence(&mut whole)?;
        let body = &start[..start.len() - whole.len()];
        let signature_algorithm = sequence(&mut whole)?;
        let signature = bits(&mut whole)?;
        // The version is left out in version 1.
        let version = (rest.first() == Some(&0xA0)).then(|| element(&mut rest)).flatten();
        let (_, serial) = element(&mut rest)?;
        sequence(&mut rest)?;
        let issuer = canonical(sequence(&mut rest)?)?;
        let mut validity = sequence(&mut rest)?;
        let (not_before, not_after) = (element(&mut validity)?, element(&mut validity)?);
        let subject = canonical(sequence(&mut rest)?)?;
        let mut public = sequence(&mut rest)?;
        let mut x = X509 {
            der,
            body,
            is_version_1: version.is_none_or(|(_, number)| number == [2, 1, 0]),
            serial,
            issuer,
            not_before,
            not_after,
            subject,
            key_algorithm: sequence(&mut public)?,
            key: bits(&mut public)?,
            signature_algorithm,
            signature,
            constraints: None,
            key_usage: None,
            extended_key_usage: None,
            subject_key_id: None,
            authority_key_id: AuthorityKeyId::default(),
            distribution_points: &[],
            has_unknown_critical: false,
            has_name_constraints: false,
        };
        if let Some((_, mut list)) = elements(rest).find(|(tag, _)| *tag == 0xA3) {
            x.read_extensions(sequence(&mut list)?)?;
        }
        Some(x)
    }

    /// `ossl_x509v3_cache_extensions`
    fn read_extensions(&mut self, list: &'a [u8]) -> Option<()> {
        for (oid, is_critical, mut value) in extensions(list)? {
            match oid {
                [0x55, 29, 14] => self.subject_key_id = Some(element(&mut value)?.1),
                [0x55, 29, 15] => {
                    let (_, bits) = element(&mut value)?;
                    let bits = bits.get(1..)?;
                    let byte = |i: usize| bits.get(i).copied().unwrap_or(0);
                    self.key_usage = Some(u16::from_be_bytes([byte(0), byte(1)]));
                }
                // subjectAltName is for who asks for a host.
                [0x55, 29, 17] => {}
                [0x55, 29, 19] => {
                    let mut content = sequence(&mut value)?;
                    let is_ca = content.first() == Some(&0x01) && element(&mut content)?.1 != [0];
                    let length =
                        element(&mut content).map(|(_, n)| n.iter().fold(0usize, |n, &b| n << 8 | usize::from(b)));
                    self.constraints = Some((is_ca, length));
                }
                [0x55, 29, 30] => self.has_name_constraints = true,
                [0x55, 29, 31] => self.distribution_points = sequence(&mut value)?,
                [0x55, 29, 35] => self.authority_key_id = authority_key_id(value)?,
                [0x55, 29, 37] => {
                    let uses = elements(sequence(&mut value)?).map(|(_, oid)| oid);
                    self.extended_key_usage = Some(uses.collect());
                }
                // certificatePolicies, policyMappings, policyConstraints, inhibitAnyPolicy: taken, and looked at only on demand
                [0x55, 29, 32 | 33 | 36 | 54] => {}
                _ => self.has_unknown_critical |= is_critical,
            }
        }
        Some(())
    }

    /// `ku_reject`
    fn lacks_usage(&self, any: u16) -> bool {
        self.key_usage.is_some_and(|usage| usage & any == 0)
    }

    /// `EXFLAG_SI`
    fn is_self_issued(&self) -> bool {
        self.subject == self.issuer
    }

    /// `EXFLAG_SS`: it says so; the signature is not looked at.
    fn is_self_signed(&self) -> bool {
        self.may_have_issued(self)
    }

    /// `ossl_x509_likely_issued`
    fn may_have_issued(&self, subject: &X509) -> bool {
        self.subject == subject.issuer
            && self.has_id(&subject.authority_key_id)
            && family(self.key_algorithm) == family(subject.signature_algorithm)
    }

    /// `X509_check_akid`
    fn has_id(&self, id: &AuthorityKeyId) -> bool {
        let differ = |a: Option<&[u8]>, b: Option<&[u8]>| a.is_some() && b.is_some() && a != b;
        !differ(id.keyid, self.subject_key_id)
            && !differ(id.serial, Some(self.serial))
            && id.issuer.as_ref().is_none_or(|issuer| *issuer == self.issuer)
    }

    /// `check_ca`: what a self-signed certificate of version 1 or a key usage says stands for `basicConstraints` only at the end of a chain.
    fn authority(&self) -> Authority {
        if self.lacks_usage(KU_KEY_CERT_SIGN) {
            return Authority::No;
        }
        match self.constraints {
            Some((true, _)) => Authority::Yes,
            Some((false, _)) => Authority::No,
            None if self.is_version_1 && self.is_self_signed() || self.key_usage.is_some() => Authority::Tolerated,
            None => Authority::No,
        }
    }

    /// `check_purpose_ssl_client`, `check_purpose_ssl_server`
    fn serves(&self, purpose: Purpose, is_leaf: bool) -> bool {
        // id-kp-serverAuth, id-kp-clientAuth, and two older names for the first
        let allowed: &[&[u8]] = match purpose {
            Purpose::SslClient => &[&[0x2B, 6, 1, 5, 5, 7, 3, 2]],
            Purpose::SslServer => &[
                &[0x2B, 6, 1, 5, 5, 7, 3, 1],
                &[0x60, 0x86, 0x48, 1, 0x86, 0xF8, 0x42, 4, 1],
                &[0x2B, 6, 1, 4, 1, 0x82, 0x37, 10, 3, 3],
            ],
        };
        let usage = match purpose {
            Purpose::SslClient => KU_DIGITAL_SIGNATURE | KU_KEY_AGREEMENT,
            Purpose::SslServer => KU_DIGITAL_SIGNATURE | KU_KEY_AGREEMENT | KU_KEY_ENCIPHERMENT,
        };
        let extended = self.extended_key_usage.as_ref();
        extended.is_none_or(|uses| uses.iter().any(|oid| allowed.contains(oid)))
            && match is_leaf {
                true => !self.lacks_usage(usage),
                false => self.authority() != Authority::No,
            }
    }

    /// Its time, if this is no flaw
    fn check_time(&self, now: u64) -> Result<(), Flaw> {
        match is_past(self.not_before, now) {
            None => return Err(BAD_NOT_BEFORE),
            Some(false) => return Err(NOT_YET_VALID),
            Some(true) => {}
        }
        match is_past(self.not_after, now) {
            None => Err(BAD_NOT_AFTER),
            Some(true) => Err(HAS_EXPIRED),
            Some(false) => Ok(()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Authority {
    No,
    Yes,
    Tolerated,
}

/// The kind of key that an algorithm is for
fn family(algorithm: &[u8]) -> &[u8] {
    const RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 1];
    const EC: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D];
    let oid = element(&mut &*algorithm).map_or(&[][..], |(_, oid)| oid);
    [RSA, EC].into_iter().find(|kind| oid.starts_with(kind)).unwrap_or(oid)
}

/// Year to second of a time as RFC 5280 has it
fn time_text((tag, text): (u8, &[u8])) -> Option<[u8; 14]> {
    let digits = text.strip_suffix(b"Z")?;
    let century: &[u8] = match (tag, digits.len()) {
        (UTC_TIME, 12) if digits[0] < b'5' => b"20",
        (UTC_TIME, 12) => b"19",
        (GENERALIZED_TIME, 14) => b"",
        _ => return None,
    };
    let text: [u8; 14] = [century, digits].concat().try_into().ok()?;
    text.iter().all(u8::is_ascii_digit).then_some(text)
}

/// `X509_cmp_time`: whether the time has come; `None` if it is none.
fn is_past(time: (u8, &[u8]), now: u64) -> Option<bool> {
    let [year, month, day, hour, minute, second] = civil(now);
    let now = format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}");
    Some(time_text(time)?[..] <= *now.as_bytes())
}

impl<'a> Crl<'a> {
    fn parse(der: &'a [u8]) -> Option<Crl<'a>> {
        let mut whole = sequence(&mut &*der)?;
        let start = whole;
        let mut rest = sequence(&mut whole)?;
        let body = &start[..start.len() - whole.len()];
        let signature_algorithm = sequence(&mut whole)?;
        let signature = bits(&mut whole)?;
        if rest.first() == Some(&0x02) {
            element(&mut rest)?;
        }
        sequence(&mut rest)?;
        let mut crl = Crl {
            body,
            issuer: canonical(sequence(&mut rest)?)?,
            last_update: element(&mut rest)?,
            next_update: None,
            revoked: &[],
            signature_algorithm,
            signature,
            authority_key_id: AuthorityKeyId::default(),
            distribution_point: None,
            has_unknown_critical: false,
        };
        for (tag, mut content) in elements(rest) {
            match tag {
                UTC_TIME | GENERALIZED_TIME => crl.next_update = Some((tag, content)),
                SEQUENCE => crl.revoked = content,
                _ => crl.read_extensions(sequence(&mut content)?)?,
            }
        }
        Some(crl)
    }

    /// `None` for a list that is not for us: one of changes only, one for some reasons only, or one with certificates of other authorities
    fn read_extensions(&mut self, list: &'a [u8]) -> Option<()> {
        for (oid, is_critical, mut value) in extensions(list)? {
            match oid {
                // cRLNumber
                [0x55, 29, 20] => {}
                [0x55, 29, 27] => return None,
                [0x55, 29, 28] => {
                    let mut point = IssuingPoint::default();
                    for (tag, content) in elements(sequence(&mut value)?) {
                        match (tag, content) {
                            (0xA0, mut names) => {
                                point.names = Some(element(&mut names).filter(|(tag, _)| *tag == 0xA0)?.1)
                            }
                            (_, [0]) => {}
                            (0x81, _) => point.only_user = true,
                            (0x82, _) => point.only_ca = true,
                            _ => return None,
                        }
                    }
                    self.distribution_point = Some(point);
                }
                [0x55, 29, 35] => self.authority_key_id = authority_key_id(value)?,
                _ => self.has_unknown_critical |= is_critical,
            }
        }
        Some(())
    }

    /// `check_crl_time`
    fn check_time(&self, now: u64) -> Result<(), Flaw> {
        match is_past(self.last_update, now) {
            None => return Err(CRL_BAD_LAST_UPDATE),
            Some(false) => return Err(CRL_NOT_YET_VALID),
            Some(true) => {}
        }
        match self.next_update.map(|time| is_past(time, now)) {
            Some(None) => Err(CRL_BAD_NEXT_UPDATE),
            Some(Some(true)) => Err(CRL_HAS_EXPIRED),
            _ => Ok(()),
        }
    }

    /// `crl_crldp_check`
    fn is_for(&self, x: &X509) -> bool {
        let Some(point) = &self.distribution_point else {
            return true;
        };
        let is_ca = matches!(x.constraints, Some((true, _)));
        if is_ca && point.only_user || !is_ca && point.only_ca {
            return false;
        }
        let Some(names) = point.names else { return true };
        // DistributionPoint: the first part is the name; one with reasons or for another authority has more, and is not taken.
        elements(x.distribution_points).any(|(_, mut point)| {
            let of_point = element(&mut point).filter(|(tag, _)| *tag == 0xA0 && point.is_empty());
            let full_name = of_point.and_then(|(_, mut name)| element(&mut name));
            let mut of_cert = full_name
                .filter(|(tag, _)| *tag == 0xA0)
                .into_iter()
                .flat_map(|(_, all)| elements(all));
            of_cert.any(|name| elements(names).any(|known| known == name))
        })
    }

    /// `X509_CRL_get0_by_cert`, `cert_crl`
    fn revokes(&self, x: &X509) -> bool {
        let of_cert = elements(self.revoked).filter_map(|(_, mut entry)| {
            let (_, serial) = element(&mut entry)?;
            element(&mut entry)?;
            (serial == x.serial).then_some(entry)
        });
        // removeFromCRL takes it back.
        let is_taken_back = |mut entry: &[u8]| {
            let list = sequence(&mut entry).and_then(extensions).unwrap_or_default();
            list.iter()
                .any(|(oid, _, value)| oid == &[0x55, 29, 21] && value == &[0x0A, 1, 8])
        };
        of_cert.into_iter().any(|entry| !is_taken_back(entry))
    }
}

/// Whether it says that it is an authority (`CA:TRUE`)
pub fn is_authority(certificate: &[u8]) -> bool {
    X509::parse(certificate).is_some_and(|x| matches!(x.constraints, Some((true, _))))
}

/// `X509_STORE_CTX`
pub struct Context<'a> {
    pub trusted: &'a [&'a [u8]],
    /// What the other side has sent along
    pub untrusted: &'a [&'a [u8]],
    /// `None`: they are not asked (`X509_V_FLAG_CRL_CHECK_ALL`).
    pub crls: Option<&'a [&'a [u8]]>,
    /// `None`: this server's own certificate, which is looked at to warn of it
    pub purpose: Option<Purpose>,
    /// In seconds since 1970
    pub now: u64,
    pub algorithms: &'a WebPkiSupportedAlgorithms,
}

impl Context<'_> {
    /// `X509_verify_cert`
    pub fn verify(&self, certificate: &[u8]) -> Result<(), Flaw> {
        fn parse<'x>(der: &&'x [u8]) -> Option<X509<'x>> {
            X509::parse(der)
        }
        let trusted: Vec<_> = self.trusted.iter().filter_map(parse).collect();
        let untrusted: Vec<_> = self.untrusted.iter().filter_map(parse).collect();
        let leaf = X509::parse(certificate).ok_or(UNSPECIFIED)?;
        let chain = self.build_chain(&leaf, &trusted, &untrusted)?;
        self.check_extensions(&chain)?;
        if let Some(crls) = self.crls {
            self.check_revocation(&chain, crls)?;
        }
        self.internal_verify(&chain)?;
        // shortcut: name constraints are not read; port `check_name_constraints` when somebody has an authority with some.
        match self.purpose.is_some() && chain.iter().any(|x| x.has_name_constraints) {
            true => Err(UNSUPPORTED_CONSTRAINT),
            false => Ok(()),
        }
    }

    /// `get0_best_issuer_sk`: the first that is valid now, else the one that is valid longest
    fn best_issuer<'x, 'a>(&self, of: &X509, among: impl Iterator<Item = &'x X509<'a>>) -> Option<&'x X509<'a>>
    where
        'a: 'x,
    {
        let mut best: Option<&X509> = None;
        for candidate in among.filter(|candidate| candidate.may_have_issued(of)) {
            if candidate.check_time(self.now).is_ok() {
                return Some(candidate);
            }
            if best.is_none_or(|best| time_text(candidate.not_after) > time_text(best.not_after)) {
                best = Some(candidate);
            }
        }
        best
    }

    /// `build_chain`, trusted first. Without `X509_V_FLAG_PARTIAL_CHAIN` only a self-signed certificate ends a chain.
    fn build_chain<'x, 'a>(
        &self,
        leaf: &'x X509<'a>,
        trusted: &'x [X509<'a>],
        untrusted: &'x [X509<'a>],
    ) -> Result<Vec<&'x X509<'a>>, Flaw> {
        let mut chain = vec![leaf];
        let mut has_trusted = false;
        let mut asks_untrusted = !untrusted.is_empty();
        while chain.len() <= MAX_DEPTH + 1 {
            let last = chain[chain.len() - 1];
            if let Some(issuer) = self.best_issuer(last, trusted.iter()) {
                if !last.is_self_signed() {
                    chain.push(issuer);
                    has_trusted = true;
                    asks_untrusted = false;
                    if issuer.is_self_signed() {
                        return Ok(chain);
                    }
                    continue;
                }
                // One that only has the name of an authority is none.
                if issuer.der == last.der {
                    return Ok(chain);
                }
            }
            if !asks_untrusted || last.is_self_signed() {
                break;
            }
            let is_first = chain.len() == 1 && last.is_self_issued();
            let others = untrusted
                .iter()
                .filter(|x| is_first || !chain.iter().any(|known| known.der == x.der));
            match self.best_issuer(last, others) {
                Some(issuer) => chain.push(issuer),
                None => break,
            }
        }
        Err(match chain[chain.len() - 1].is_self_signed() {
            _ if chain.len() > MAX_DEPTH + 1 => TOO_LONG,
            true if chain.len() == 1 => SELF_SIGNED,
            true => SELF_SIGNED_IN_CHAIN,
            false if has_trusted => NO_ISSUER,
            false => NO_ISSUER_LOCALLY,
        })
    }

    fn check_extensions(&self, chain: &[&X509]) -> Result<(), Flaw> {
        let mut length = 0;
        for (i, x) in chain.iter().enumerate() {
            if x.has_unknown_critical {
                return Err(UNHANDLED_CRITICAL);
            }
            let is_last = i + 1 == chain.len();
            match x.authority() {
                Authority::Yes => {}
                _ if i == 0 => {}
                Authority::Tolerated if is_last => {}
                _ => return Err(INVALID_CA),
            }
            if self.purpose.is_some_and(|purpose| !x.serves(purpose, i == 0)) {
                return Err(INVALID_PURPOSE);
            }
            if i > 1 && matches!(x.constraints, Some((_, Some(most))) if length > most) {
                return Err(PATH_TOO_LONG);
            }
            length += usize::from(i > 0 && !x.is_self_issued());
        }
        Ok(())
    }

    /// `check_revocation`, `check_cert`
    fn check_revocation(&self, chain: &[&X509], crls: &[&[u8]]) -> Result<(), Flaw> {
        let crls: Vec<Crl> = crls.iter().filter_map(|der| Crl::parse(der)).collect();
        for (i, x) in chain.iter().enumerate().filter(|(_, x)| !x.is_self_signed()) {
            // `crl_akid_check`: the issuer, or one above it that has the same name
            let issuer_of = |crl: &Crl| {
                let issuer = chain.get(i + 1).filter(|issuer| issuer.has_id(&crl.authority_key_id));
                let above = || {
                    let mut above = chain.iter().skip(i + 2);
                    above.find(|a| a.subject == crl.issuer && a.has_id(&crl.authority_key_id))
                };
                issuer
                    .map(|issuer| (true, *issuer))
                    .or_else(|| above().map(|a| (false, *a)))
            };
            let usable = crls.iter().filter(|crl| crl.issuer == x.issuer);
            let usable = usable.filter_map(|crl| Some((crl, issuer_of(crl)?)));
            // `get_crl_score`
            let best = usable.max_by_key(|(crl, (is_issuer, _))| {
                let time = crl.check_time(self.now).is_ok();
                let score = (!crl.has_unknown_critical, crl.is_for(x), time, *is_issuer);
                (score, time_text(crl.last_update))
            });
            let (crl, (_, issuer)) = best.ok_or(NO_CRL)?;
            if issuer.lacks_usage(KU_CRL_SIGN) {
                return Err(NO_CRL_SIGN);
            }
            if !crl.is_for(x) {
                return Err(CRL_SCOPE);
            }
            crl.check_time(self.now)?;
            if !self.is_signed(crl.body, crl.signature_algorithm, crl.signature, issuer) {
                return Err(CRL_SIGNATURE_FAILURE);
            }
            if crl.has_unknown_critical {
                return Err(CRL_UNHANDLED_CRITICAL);
            }
            if crl.revokes(x) {
                return Err(REVOKED);
            }
        }
        Ok(())
    }

    /// From the end of the chain to the certificate
    fn internal_verify(&self, chain: &[&X509]) -> Result<(), Flaw> {
        for (i, x) in chain.iter().enumerate().rev() {
            // The last one has signed itself, which says nothing.
            if let Some(issuer) = chain.get(i + 1) {
                if issuer.lacks_usage(KU_KEY_CERT_SIGN) {
                    return Err(NO_CERT_SIGN);
                }
                if !self.is_signed(x.body, x.signature_algorithm, x.signature, issuer) {
                    return Err(SIGNATURE_FAILURE);
                }
            }
            x.check_time(self.now)?;
        }
        Ok(())
    }

    fn is_signed(&self, body: &[u8], algorithm: &[u8], signature: &[u8], issuer: &X509) -> bool {
        let mut known = self.algorithms.all.iter().filter(|a| {
            a.signature_alg_id().as_ref() == algorithm && a.public_key_alg_id().as_ref() == issuer.key_algorithm
        });
        match known.next() {
            Some(a) => a.verify_signature(issuer.key, body, signature).is_ok(),
            // One that OpenSSL may know, with SHA-1 for example: no reason to warn, but none to rely on it.
            None => self.purpose.is_none(),
        }
    }
}

/// What is expected comes from OpenSSL (`tools/x509_cases.py`).
#[test]
fn certificates_are_judged_as_openssl_judges_them() {
    use rustls::pki_types::pem::PemObject;
    let cases = include_str!("../tests/x509_vfy.tsv");
    let mut files = std::collections::HashMap::new();
    let mut judged = 0;
    for line in cases.lines() {
        let columns: Vec<&str> = line.split('\t').collect();
        let [purpose, expected, certificate, lists @ ..] = &columns[..] else {
            let text = format!(
                "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
                columns[1]
            );
            let der = rustls::pki_types::CertificateDer::from_pem_slice(text.as_bytes()).unwrap();
            files.insert(columns[0], der.to_vec());
            continue;
        };
        let lists: Vec<Vec<&[u8]>> = lists
            .iter()
            .map(|names| {
                names
                    .split(',')
                    .filter(|name| !name.is_empty())
                    .map(|name| &files[name][..])
                    .collect()
            })
            .collect();
        let context = Context {
            trusted: &lists[0],
            untrusted: &lists[1],
            crls: (!lists[2].is_empty()).then_some(&lists[2][..]),
            purpose: match *purpose {
                "client" => Some(Purpose::SslClient),
                "server" => Some(Purpose::SslServer),
                _ => None,
            },
            now: 1_750_000_000,
            algorithms: &rustls_graviola::default_provider().signature_verification_algorithms,
        };
        let said = context.verify(&files[certificate]).err().unwrap_or("OK");
        assert_eq!(said, *expected, "{line}");
        judged += 1;
    }
    assert!(judged > 200);
}
