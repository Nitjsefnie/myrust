// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/ssl_acceptor_context_data.cc (verify_individual_certificate), and what it has OpenSSL do: X509_verify_cert.

//! Certificates and revocation lists: what is in them, and whether one is to be believed. The verifier of `rustls` refuses certificates of
//! version 1, which MySQL's users have, since `openssl x509 -req` makes them. Names of hosts are the business of clients.

use mysys::my_time::calc_daynr;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};
use std::path::Path;
use std::sync::Arc;

// The tags of DER that occur, and the numbers of extensions
const BOOLEAN: u8 = 1;
const INTEGER: u8 = 2;
const BIT_STRING: u8 = 3;
const OCTET_STRING: u8 = 4;
const OID: u8 = 6;
pub const UTC_TIME: u8 = 23;
const GENERALIZED_TIME: u8 = 24;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const SUBJECT_KEY_IDENTIFIER: &[u8] = &[0x55, 29, 14];
const KEY_USAGE: &[u8] = &[0x55, 29, 15];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 29, 17];
const BASIC_CONSTRAINTS: &[u8] = &[0x55, 29, 19];
const NAME_CONSTRAINTS: &[u8] = &[0x55, 29, 30];
const AUTHORITY_KEY_IDENTIFIER: &[u8] = &[0x55, 29, 35];
const EXT_KEY_USAGE: &[u8] = &[0x55, 29, 37];
/// `nsCertType`
const NETSCAPE_TYPE: &[u8] = &[0x60, 0x86, 0x48, 1, 0x86, 0xF8, 0x42, 1, 1];
const CLIENT_AUTH: &[u8] = &[0x2B, 6, 1, 5, 5, 7, 3, 2];
// The first byte of KeyUsage
const DIGITAL_SIGNATURE: u8 = 0x80;
const KEY_AGREEMENT: u8 = 8;
const KEY_CERT_SIGN: u8 = 4;
const CRL_SIGN: u8 = 2;
// The bits of `nsCertType`
const NS_SSL_CLIENT: u8 = 0x80;
const NS_SSL_CA: u8 = 4;
const NS_ANY_CA: u8 = 7;

/// How long a chain may be
const MAX_DEPTH: usize = 10;

/// The next element: its tag and content. A length that is not written in the shortest way is refused.
pub fn element<'a>(from: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let (&[tag, first], mut rest) = from.split_first_chunk()?;
    let mut length = usize::from(first);
    if first >= 0x80 {
        let (bytes, behind) = rest.split_at_checked(usize::from(first & 0x7F))?;
        length = bytes
            .iter()
            .try_fold(0usize, |n, &b| n.checked_mul(256)?.checked_add(b.into()))?;
        if length < 0x80 || bytes[0] == 0 {
            return None;
        }
        rest = behind;
    }
    let (content, behind) = rest.split_at_checked(length)?;
    *from = behind;
    Some((tag, content))
}

/// The content of the next element, which has to have this tag
fn expect<'a>(from: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    element(from).filter(|e| e.0 == tag).map(|e| e.1)
}

/// The next element if it has this tag, which is taken only then
fn optional<'a>(from: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    if from.first() == Some(&tag) {
        expect(from, tag)
    } else {
        None
    }
}

/// A truth that is false where it is missing; `None` if it is none
fn boolean(from: &mut &[u8]) -> Option<bool> {
    match from.first() {
        Some(&BOOLEAN) => match expect(from, BOOLEAN)? {
            [value] => Some(*value != 0),
            _ => None,
        },
        _ => Some(false),
    }
}

/// The first eight bits of a list of bits that is the whole text
fn bits(mut from: &[u8]) -> Option<u8> {
    let bits = expect(&mut from, BIT_STRING)?;
    let (_unused, bits) = bits.split_first()?;
    from.is_empty().then(|| bits.first().copied().unwrap_or(0))
}

/// The text of an `ASN1_TIME`, as year, month, day, hour, minute, second
fn civil(tag: u8, text: &[u8]) -> Option<[u32; 6]> {
    let digits = text.strip_suffix(b"Z")?;
    let (year, rest) = digits.split_at_checked(if tag == UTC_TIME { 2 } else { 4 })?;
    if !matches!(tag, UTC_TIME | GENERALIZED_TIME) || rest.len() != 10 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = |text: &[u8]| text.iter().fold(0, |n, digit| n * 10 + u32::from(digit - b'0'));
    let century = match number(year) {
        _ if tag != UTC_TIME => 0,
        0..50 => 2000,
        _ => 1900,
    };
    let part = |i: usize| number(&rest[2 * i..2 * i + 2]);
    let valid =
        (1..=12).contains(&part(0)) && (1..=31).contains(&part(1)) && part(2) < 24 && part(3) < 60 && part(4) < 60;
    valid.then(|| [century + number(year), part(0), part(1), part(2), part(3), part(4)])
}

/// Seconds since 1970; what is before counts as 1970.
fn seconds((tag, text): (u8, &[u8])) -> Option<u64> {
    let [year, month, day, hour, minute, second] = civil(tag, text)?;
    let days = calc_daynr(year, month, day) - calc_daynr(1970, 1, 1);
    let of_day = u64::from(hour * 3600 + minute * 60 + second);
    Some(u64::try_from(days).unwrap_or(0) * 86400 + of_day)
}

/// `ASN1_TIME_print`
fn time_text((tag, text): (u8, &[u8])) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let [year, month, day, hour, minute, second] = civil(tag, text)?;
    let month = MONTHS[month as usize - 1];
    Some(format!("{month} {day:2} {hour:02}:{minute:02}:{second:02} {year} GMT"))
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

/// What is asked of a certificate
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct About {
    pub issuer: String,
    pub subject: String,
    /// As `Jan  1 09:12:20 2027 GMT`
    pub not_before: String,
    pub not_after: String,
}

/// What somebody has signed: a certificate or a list
struct Signed<'a> {
    /// The bytes under the signature, and their content
    body: &'a [u8],
    content: &'a [u8],
    algorithm: &'a [u8],
    signature: &'a [u8],
}

impl<'a> Signed<'a> {
    fn read(mut der: &'a [u8]) -> Option<Signed<'a>> {
        let mut whole = expect(&mut der, SEQUENCE)?;
        let start = whole;
        let content = expect(&mut whole, SEQUENCE)?;
        let body = &start[..start.len() - whole.len()];
        let algorithm = expect(&mut whole, SEQUENCE)?;
        let signature = expect(&mut whole, BIT_STRING)?.strip_prefix(&[0])?;
        (der.is_empty() && whole.is_empty()).then_some(Signed {
            body,
            content,
            algorithm,
            signature,
        })
    }

    /// Whether the key of this certificate has signed it
    fn is_signed_by(&self, issuer: &Certificate, algorithms: &WebPkiSupportedAlgorithms) -> bool {
        let fits = algorithms
            .all
            .iter()
            .filter(|a| *a.signature_alg_id() == *self.algorithm && *a.public_key_alg_id() == *issuer.key_algorithm);
        let mut fits = fits.map(|a| a.verify_signature(issuer.key, self.body, self.signature));
        fits.any(|verified| verified.is_ok())
    }
}

/// `AUTHORITY_KEYID`: what a certificate says of the one that signed it
#[derive(Default)]
struct AuthorityKey<'a> {
    key: Option<&'a [u8]>,
    /// The issuer of the issuer, and the issuer's number
    issuer: Option<&'a [u8]>,
    serial: Option<&'a [u8]>,
}

/// The extensions that are looked at: `ossl_x509v3_cache_extensions`
#[derive(Default)]
struct Extensions<'a> {
    has_unknown_critical: bool,
    has_name_constraints: bool,
    /// Whether it is an authority, and how many may be below it
    constraints: Option<(bool, Option<usize>)>,
    /// The first byte of its KeyUsage
    key_usage: Option<u8>,
    /// Whether ExtendedKeyUsage has the clients of TLS
    is_for_clients: Option<bool>,
    netscape_type: Option<u8>,
    key_identifier: Option<&'a [u8]>,
    authority: AuthorityKey<'a>,
}

impl<'a> Extensions<'a> {
    /// `None` if one cannot be read or is there twice
    fn read(list: &'a [u8]) -> Option<Extensions<'a>> {
        let mut out = Extensions::default();
        for (oid, is_critical, mut value) in extensions(list)? {
            match oid {
                KEY_USAGE => out.key_usage = Some(bits(value)?),
                NETSCAPE_TYPE => out.netscape_type = Some(bits(value)?),
                BASIC_CONSTRAINTS => {
                    let mut constraints = expect(&mut value, SEQUENCE)?;
                    let is_authority = boolean(&mut constraints)?;
                    let length = match constraints {
                        [] => None,
                        _ => match expect(&mut constraints, INTEGER)? {
                            [n] if *n < 0x80 => Some(usize::from(*n)),
                            _ => return None,
                        },
                    };
                    out.constraints = Some((is_authority, length));
                }
                EXT_KEY_USAGE => {
                    let mut usages = expect(&mut value, SEQUENCE)?;
                    let mut is_for_clients = false;
                    while !usages.is_empty() {
                        is_for_clients |= expect(&mut usages, OID)? == CLIENT_AUTH;
                    }
                    out.is_for_clients = Some(is_for_clients);
                }
                SUBJECT_KEY_IDENTIFIER => out.key_identifier = Some(expect(&mut value, OCTET_STRING)?),
                AUTHORITY_KEY_IDENTIFIER => {
                    let mut names = expect(&mut value, SEQUENCE)?;
                    out.authority.key = optional(&mut names, 0x80);
                    // The first name of a directory among the names
                    let mut issuers = optional(&mut names, 0xA1).unwrap_or_default();
                    let mut directories = std::iter::from_fn(|| element(&mut issuers)).filter(|name| name.0 == 0xA4);
                    out.authority.issuer = directories.next().and_then(|mut name| expect(&mut name.1, SEQUENCE));
                    out.authority.serial = optional(&mut names, 0x82);
                    if !names.is_empty() {
                        return None;
                    }
                }
                NAME_CONSTRAINTS => out.has_name_constraints = true,
                SUBJECT_ALT_NAME => {}
                _ => out.has_unknown_critical |= is_critical,
            }
        }
        Some(out)
    }
}

/// Number, whether it is critical, value
type Extension<'a> = (&'a [u8], bool, &'a [u8]);

/// What stands in `Extensions`; `None` also if one is there twice
fn extensions(mut list: &[u8]) -> Option<Vec<Extension<'_>>> {
    let mut all = expect(&mut list, SEQUENCE)?;
    let mut out: Vec<Extension> = Vec::new();
    while !all.is_empty() {
        let mut one = expect(&mut all, SEQUENCE)?;
        let oid = expect(&mut one, OID)?;
        let is_critical = boolean(&mut one)?;
        let value = expect(&mut one, OCTET_STRING)?;
        if !one.is_empty() || out.iter().any(|known| known.0 == oid) {
            return None;
        }
        out.push((oid, is_critical, value));
    }
    list.is_empty().then_some(out)
}

/// `ossl_check_ca`
#[derive(PartialEq, Eq)]
enum Authority {
    No,
    Yes,
    /// Without BasicConstraints: of version 1, or with a KeyUsage that says so. Only one that is trusted for itself.
    AsRoot,
    /// By `nsCertType` alone, which has to name TLS then
    Netscape,
}

/// Of a certificate that can be read
pub fn about(der: &[u8]) -> Option<About> {
    Certificate::read(der)?.about()
}

/// Of the first certificate of a file
pub fn about_file(path: &Path) -> Option<About> {
    about(&CertificateDer::from_pem_file(path).ok()?)
}

pub struct Certificate<'a> {
    signed: Signed<'a>,
    /// From 0
    version: u8,
    serial: &'a [u8],
    issuer: &'a [u8],
    subject: &'a [u8],
    not_before: (u8, &'a [u8]),
    not_after: (u8, &'a [u8]),
    key_algorithm: &'a [u8],
    key: &'a [u8],
    extensions: Extensions<'a>,
}

impl<'a> Certificate<'a> {
    pub fn read(der: &'a [u8]) -> Option<Certificate<'a>> {
        let signed = Signed::read(der)?;
        let mut body = signed.content;
        let version = match optional(&mut body, 0xA0) {
            Some(mut version) => match expect(&mut version, INTEGER)? {
                [version @ 0..=2] => *version,
                _ => return None,
            },
            None => 0,
        };
        let serial = expect(&mut body, INTEGER)?;
        if expect(&mut body, SEQUENCE)? != signed.algorithm {
            return None;
        }
        let issuer = expect(&mut body, SEQUENCE)?;
        let mut validity = expect(&mut body, SEQUENCE)?;
        let (not_before, not_after) = (element(&mut validity)?, element(&mut validity)?);
        let subject = expect(&mut body, SEQUENCE)?;
        let mut info = expect(&mut body, SEQUENCE)?;
        let key_algorithm = expect(&mut info, SEQUENCE)?;
        let key = expect(&mut info, BIT_STRING)?.strip_prefix(&[0])?;
        // The unique identifiers of version 2
        optional(&mut body, 0x81);
        optional(&mut body, 0x82);
        let extensions = optional(&mut body, 0xA3).map_or(Some(Extensions::default()), Extensions::read)?;
        body.is_empty().then_some(Certificate {
            signed,
            version,
            serial,
            issuer,
            subject,
            not_before,
            not_after,
            key_algorithm,
            key,
            extensions,
        })
    }

    pub fn about(&self) -> Option<About> {
        Some(About {
            issuer: one_line(self.issuer)?,
            subject: one_line(self.subject)?,
            not_before: time_text(self.not_before)?,
            not_after: time_text(self.not_after)?,
        })
    }

    /// Whether it has this public key, a `SubjectPublicKeyInfo`
    pub fn has_key(&self, mut info: &[u8]) -> bool {
        let key = expect(&mut info, SEQUENCE).and_then(|mut info| {
            expect(&mut info, SEQUENCE)?;
            expect(&mut info, BIT_STRING)?.strip_prefix(&[0])
        });
        key == Some(self.key)
    }

    fn is_self_issued(&self) -> bool {
        self.issuer == self.subject
    }

    /// `EXFLAG_SS`: by its own words. Nobody is believed for that.
    fn is_self_signed(&self) -> bool {
        self.is_self_issued() && self.names(self)
    }

    /// `X509_check_issued`: whether this is the issuer it speaks of, by name, key and number
    fn names(&self, issuer: &Certificate) -> bool {
        let said = &self.extensions.authority;
        let agrees = |said: Option<&[u8]>, is: Option<&[u8]>| said.is_none() || is.is_none() || said == is;
        self.issuer == issuer.subject
            && agrees(said.key, issuer.extensions.key_identifier)
            && agrees(said.serial, Some(issuer.serial))
            && agrees(said.issuer, Some(issuer.issuer))
    }

    /// Without a KeyUsage it may be used for everything.
    fn may(&self, usage: u8) -> bool {
        self.extensions.key_usage.is_none_or(|known| known & usage != 0)
    }

    fn authority(&self) -> Authority {
        match self.extensions.constraints {
            _ if !self.may(KEY_CERT_SIGN) => Authority::No,
            Some((true, _)) => Authority::Yes,
            Some((false, _)) => Authority::No,
            None if self.version == 0 && self.is_self_signed() => Authority::AsRoot,
            None if self.extensions.key_usage.is_some() => Authority::AsRoot,
            None => match self.extensions.netscape_type {
                Some(bits) if bits & NS_ANY_CA != 0 => Authority::Netscape,
                _ => Authority::No,
            },
        }
    }

    /// `check_purpose_ssl_client`: whether a client may show it, or an authority stand above such a one
    fn is_for_clients(&self, is_above: bool) -> bool {
        let has_type = |bit: u8| self.extensions.netscape_type.is_none_or(|bits| bits & bit != 0);
        self.extensions.is_for_clients != Some(false)
            && match (is_above, self.authority()) {
                (true, Authority::Netscape) => has_type(NS_SSL_CA),
                (true, _) => true,
                _ => self.may(DIGITAL_SIGNATURE | KEY_AGREEMENT) && has_type(NS_SSL_CLIENT),
            }
    }

    /// At the second of `notAfter` it has expired.
    fn check_time(&self, now: u64) -> Result<(), &'static str> {
        match (seconds(self.not_before), seconds(self.not_after)) {
            (Some(start), _) if now < start => Err("certificate is not yet valid"),
            (_, Some(end)) if now >= end => Err("certificate has expired"),
            (Some(_), Some(_)) => Ok(()),
            (None, _) => Err("format error in certificate's notBefore field"),
            _ => Err("format error in certificate's notAfter field"),
        }
    }
}

/// `CertificateList`
struct RevocationList<'a> {
    signed: Signed<'a>,
    issuer: &'a [u8],
    this_update: (u8, &'a [u8]),
    next_update: Option<(u8, &'a [u8])>,
    /// The numbers of the certificates
    revoked: Vec<&'a [u8]>,
}

impl<'a> RevocationList<'a> {
    /// One that is only a part of a list, or for some certificates, says so in a critical extension, and is not taken.
    fn read(der: &'a [u8]) -> Option<RevocationList<'a>> {
        let signed = Signed::read(der)?;
        let mut body = signed.content;
        optional(&mut body, INTEGER);
        if expect(&mut body, SEQUENCE)? != signed.algorithm {
            return None;
        }
        let issuer = expect(&mut body, SEQUENCE)?;
        let this_update = element(&mut body)?;
        let is_time = matches!(body.first(), Some(&(UTC_TIME | GENERALIZED_TIME)));
        let next_update = if is_time { Some(element(&mut body)?) } else { None };
        let mut entries = match body.first() {
            Some(&SEQUENCE) => expect(&mut body, SEQUENCE)?,
            _ => &[],
        };
        let mut revoked = Vec::new();
        while !entries.is_empty() {
            revoked.push(expect(&mut expect(&mut entries, SEQUENCE)?, INTEGER)?);
        }
        let extensions = optional(&mut body, 0xA0).map_or(Some(Vec::new()), extensions)?;
        let is_whole = body.is_empty() && extensions.iter().all(|e| !e.1);
        is_whole.then_some(RevocationList {
            signed,
            issuer,
            this_update,
            next_update,
            revoked,
        })
    }

    /// `check_crl_time`
    fn check_time(&self, now: u64) -> Result<(), &'static str> {
        match (seconds(self.this_update), self.next_update.map(seconds)) {
            (Some(start), _) if now < start => Err("CRL is not yet valid"),
            (_, Some(Some(end))) if now >= end => Err("CRL has expired"),
            (None, _) => Err("format error in CRL's lastUpdate field"),
            (_, Some(None)) => Err("format error in CRL's nextUpdate field"),
            _ => Ok(()),
        }
    }
}

/// Whom the server believes: `X509_STORE`
#[derive(Debug)]
pub struct Trust {
    /// The authorities
    pub roots: Vec<CertificateDer<'static>>,
    /// Revocation lists; `None`: nobody asks for them. With them every authority of a chain has to have one.
    pub lists: Option<Vec<Vec<u8>>>,
    pub algorithms: WebPkiSupportedAlgorithms,
}

impl Trust {
    /// `X509_verify_cert`, with OpenSSL's words for what is wrong
    pub fn verify(
        &self,
        leaf: &[u8],
        others: &[CertificateDer],
        now: u64,
        is_client: bool,
    ) -> Result<(), &'static str> {
        const UNREADABLE: &str = "certificate rejected";
        let leaf = Certificate::read(leaf).ok_or(UNREADABLE)?;
        let roots: Vec<_> = self.roots.iter().filter_map(|der| Certificate::read(der)).collect();
        let others: Vec<_> = others
            .iter()
            .take(MAX_DEPTH)
            .filter_map(|der| Certificate::read(der))
            .collect();
        let chain = self.build_chain(&leaf, &roots, &others)?;
        for (i, certificate) in chain.iter().enumerate() {
            check_extensions(certificate, i, &chain, is_client)?;
        }
        if let Some(lists) = &self.lists {
            let lists: Vec<_> = lists.iter().filter_map(|der| RevocationList::read(der)).collect();
            for (i, certificate) in chain.iter().enumerate() {
                let issuer = chain.get(i + 1).unwrap_or(certificate);
                self.check_revocation(certificate, issuer, &lists, now)?;
            }
        }
        chain
            .iter()
            .rev()
            .try_for_each(|certificate| certificate.check_time(now))
    }

    /// From the certificate to an authority that is trusted and has nobody above it
    fn build_chain<'c, 'a>(
        &self,
        leaf: &'c Certificate<'a>,
        roots: &'c [Certificate<'a>],
        others: &'c [Certificate<'a>],
    ) -> Result<Vec<&'c Certificate<'a>>, &'static str> {
        let mut chain = vec![leaf];
        let mut is_trusted = false;
        loop {
            let last = chain[chain.len() - 1];
            if last.is_self_signed() {
                return match roots.iter().any(|root| root.signed.body == last.signed.body) {
                    true => Ok(chain),
                    false if chain.len() == 1 => Err("self-signed certificate"),
                    false => Err("self-signed certificate in certificate chain"),
                };
            }
            if chain.len() > MAX_DEPTH {
                return Err("certificate chain too long");
            }
            let has_signed = |c: &&Certificate| last.signed.is_signed_by(c, &self.algorithms);
            let mut named = roots.iter().filter(|c| last.names(c)).peekable();
            let has_named = named.peek().is_some();
            let next = match named.find(has_signed) {
                Some(root) => {
                    is_trusted = true;
                    Some(root)
                }
                // Above one that is trusted only such may stand.
                None if is_trusted => None,
                None => others.iter().filter(|c| last.names(c)).find(has_signed),
            };
            let Some(next) = next else {
                return Err(match () {
                    () if has_named => "certificate signature failure",
                    () if is_trusted => "unable to get issuer certificate",
                    () => "unable to get local issuer certificate",
                });
            };
            chain.push(next);
        }
    }

    /// `check_revocation`
    fn check_revocation(
        &self,
        certificate: &Certificate,
        issuer: &Certificate,
        lists: &[RevocationList],
        now: u64,
    ) -> Result<(), &'static str> {
        let named: Vec<_> = lists.iter().filter(|list| list.issuer == certificate.issuer).collect();
        if named.is_empty() {
            return Err("unable to get certificate CRL");
        }
        if !issuer.may(CRL_SIGN) {
            return Err("key usage does not include CRL signing");
        }
        let signed = named
            .into_iter()
            .filter(|list| list.signed.is_signed_by(issuer, &self.algorithms));
        let signed: Vec<_> = signed.collect();
        if signed.iter().any(|list| list.revoked.contains(&certificate.serial)) {
            return Err("certificate revoked");
        }
        // One that is good is enough.
        let checked = signed.iter().map(|list| list.check_time(now));
        checked.reduce(Result::or).unwrap_or(Err("CRL signature failure"))
    }
}

/// `check_extensions`: of the one at this place of the chain
fn check_extensions(
    certificate: &Certificate,
    place: usize,
    chain: &[&Certificate],
    is_client: bool,
) -> Result<(), &'static str> {
    let extensions = &certificate.extensions;
    if extensions.has_unknown_critical {
        return Err("unhandled critical extension");
    }
    let is_authority = match certificate.authority() {
        Authority::Yes => true,
        Authority::No => false,
        Authority::AsRoot | Authority::Netscape => place + 1 == chain.len(),
    };
    if place > 0 && !is_authority {
        return Err("invalid CA certificate");
    }
    if is_client && !certificate.is_for_clients(place > 0) {
        return Err("unsuitable certificate purpose");
    }
    // shortcut: a chain with them is refused, until somebody has one
    if extensions.has_name_constraints {
        return Err("unsupported name constraint type");
    }
    let below = chain[..place].iter().skip(1).filter(|c| !c.is_self_issued()).count();
    match extensions.constraints {
        Some((_, Some(length))) if place > 0 && below > length => Err("path length constraint exceeded"),
        _ => Ok(()),
    }
}

/// The certificates of clients: who has one shows it, and it is checked. Whether a client must have one is the account's business.
#[derive(Debug)]
pub struct ClientVerifier(pub Arc<Trust>);

impl ClientVerifier {
    /// The signature that proves that the client has the key
    fn verify_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer,
        signed: &DigitallySignedStruct,
        is_tls13: bool,
    ) -> Result<HandshakeSignatureValid, Error> {
        let bad = || Error::InvalidCertificate(CertificateError::BadSignature);
        let is_pkcs1 = matches!(
            signed.scheme,
            SignatureScheme::RSA_PKCS1_SHA1
                | SignatureScheme::RSA_PKCS1_SHA256
                | SignatureScheme::RSA_PKCS1_SHA384
                | SignatureScheme::RSA_PKCS1_SHA512
        );
        let known = self.0.algorithms.mapping.iter().find(|known| known.0 == signed.scheme);
        let certificate = Certificate::read(certificate).ok_or_else(bad)?;
        // TLS 1.3 binds the curve to the scheme: the first algorithm.
        let algorithms = match known.map(|known| known.1) {
            Some(all) if !is_tls13 => all,
            Some([first, ..]) if !is_pkcs1 => std::slice::from_ref(first),
            _ => return Err(bad()),
        };
        let mut fits = algorithms
            .iter()
            .filter(|a| *a.public_key_alg_id() == *certificate.key_algorithm);
        let is_valid = fits.any(|a| a.verify_signature(certificate.key, message, signed.signature()).is_ok());
        is_valid.then(HandshakeSignatureValid::assertion).ok_or_else(bad)
    }
}

impl ClientCertVerifier for ClientVerifier {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    /// MySQL does not tell them.
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        let verified = self.0.verify(end_entity, intermediates, now.as_secs(), true);
        let error = match verified {
            Ok(()) => return Ok(ClientCertVerified::assertion()),
            Err("certificate revoked") => CertificateError::Revoked,
            Err("certificate has expired") => CertificateError::Expired,
            Err("certificate is not yet valid") => CertificateError::NotValidYet,
            Err("certificate rejected") => CertificateError::BadEncoding,
            Err("unsuitable certificate purpose") => CertificateError::InvalidPurpose,
            Err("unable to get certificate CRL") => CertificateError::UnknownRevocationStatus,
            Err("unhandled critical extension") => CertificateError::UnhandledCriticalExtension,
            Err("certificate signature failure") => CertificateError::BadSignature,
            Err(_) => CertificateError::UnknownIssuer,
        };
        Err(Error::InvalidCertificate(error))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verify_signature(message, certificate, signed, false)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verify_signature(message, certificate, signed, true)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// What OpenSSL takes and this refuses, each for a reason that is no fault
    const STRICTER: [&str; 0] = [];

    /// `x509_cases.tsv` has what OpenSSL says of each. To take what it refuses would let somebody in.
    #[test]
    fn certificates_are_taken_where_openssl_takes_them() {
        let mut files: HashMap<&str, Vec<u8>> = HashMap::new();
        let (mut taken, mut refused, mut words) = (Vec::new(), Vec::new(), Vec::new());
        for line in include_str!("x509_cases.tsv").lines() {
            match line.split('\t').collect::<Vec<_>>()[..] {
                ["file", name, text] => {
                    let pem = format!("-----BEGIN CERTIFICATE-----\n{text}\n-----END CERTIFICATE-----\n");
                    files.insert(name, CertificateDer::from_pem_slice(pem.as_bytes()).unwrap().to_vec());
                }
                ["case", leaf, others, roots, lists, purpose, time, verdict] => {
                    let all = |names: &str| {
                        names
                            .split(',')
                            .filter(|n| !n.is_empty())
                            .map(|n| files[n].clone())
                            .collect::<Vec<_>>()
                    };
                    let certificates = |names| all(names).into_iter().map(CertificateDer::from).collect::<Vec<_>>();
                    let trust = Trust {
                        roots: certificates(roots),
                        lists: (!lists.is_empty()).then(|| all(lists)),
                        algorithms: rustls_graviola::default_provider().signature_verification_algorithms,
                    };
                    let is_client = purpose == "client";
                    let ours = trust.verify(&files[leaf], &certificates(others), time.parse().unwrap(), is_client);
                    let case =
                        format!("{leaf} [{others}] [{roots}] [{lists}] {purpose} {time}: {ours:?}, OpenSSL: {verdict}");
                    match (ours, verdict) {
                        (Ok(()), "OK") => {}
                        (Ok(()), _) => taken.push(case),
                        (Err(_), "OK") if STRICTER.contains(&leaf) => {}
                        (Err(_), "OK") => refused.push(case),
                        (Err(ours), _) if ours != verdict => words.push(case),
                        _ => {}
                    }
                }
                _ => panic!("{line}"),
            }
        }
        assert!(
            taken.is_empty() && refused.is_empty(),
            "taken: {taken:#?}\nrefused: {refused:#?}\nwords: {words:#?}"
        );
    }
}
