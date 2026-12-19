//! X.509 certificate parsing, trust stores and chain verification.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use spotifast_crypto::{base64, p256, rsa};

use crate::asn1::{self, DerElement};
use crate::NetError;

const OID_COMMON_NAME: &str = "2.5.4.3";
const OID_SAN: &str = "2.5.29.17";
const OID_BASIC_CONSTRAINTS: &str = "2.5.29.19";
const OID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_PRIME256V1: &str = "1.2.840.10045.3.1.7";
const OID_SHA256_WITH_RSA: &str = "1.2.840.113549.1.1.11";
const OID_SHA384_WITH_RSA: &str = "1.2.840.113549.1.1.12";
const OID_RSASSA_PSS: &str = "1.2.840.113549.1.1.10";
const OID_ECDSA_WITH_SHA256: &str = "1.2.840.10045.4.3.2";
const OID_SHA256: &str = "2.16.840.1.101.3.4.2.1";
const OID_SHA384: &str = "2.16.840.1.101.3.4.2.2";

fn cert_err(msg: impl Into<String>) -> NetError {
    NetError::CertVerify(msg.into())
}

/// Seconds since the Unix epoch, saturating at 0 before 1970.
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Public key of a certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicKey {
    /// RSA modulus and public exponent (big-endian, no leading zeros).
    Rsa { n: Vec<u8>, e: Vec<u8> },
    /// NIST P-256 key as a 65-byte uncompressed SEC1 point.
    P256 { point: Vec<u8> },
    /// A key type the pure-Rust crypto layer cannot use (e.g. Ed25519).
    Unsupported(String),
}

/// A parsed X.509 v3 certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X509Cert {
    /// Full DER encoding.
    pub der: Vec<u8>,
    /// Raw DER of the `tbsCertificate` (the signed part).
    pub tbs: Vec<u8>,
    /// Raw DER of the issuer Name.
    pub issuer_name: Vec<u8>,
    /// Raw DER of the subject Name.
    pub subject_name: Vec<u8>,
    /// Subject common name, when present.
    pub common_name: Option<String>,
    /// dNSName subject alternative names.
    pub san_dns: Vec<String>,
    /// iPAddress subject alternative names (4 or 16 raw bytes each).
    pub san_ips: Vec<Vec<u8>>,
    /// notBefore as a Unix timestamp.
    pub not_before: i64,
    /// notAfter as a Unix timestamp.
    pub not_after: i64,
    /// Subject public key.
    pub public_key: PublicKey,
    /// Signature algorithm OID.
    pub signature_algorithm: String,
    /// Raw DER parameters of the signature AlgorithmIdentifier, if any.
    pub signature_parameters: Option<Vec<u8>>,
    /// Signature value.
    pub signature: Vec<u8>,
    /// Whether the basicConstraints CA flag is set.
    pub is_ca: bool,
}

impl X509Cert {
    /// Parses a DER-encoded certificate.
    pub fn parse(der: &[u8]) -> Result<Self, NetError> {
        let root = asn1::parse_der(der)?;
        root.expect_tag(0x30)?;
        let tbs = root
            .child(0)
            .ok_or_else(|| cert_err("certificate missing tbsCertificate"))?;
        tbs.expect_tag(0x30)?;
        let sig_alg = root
            .child(1)
            .ok_or_else(|| cert_err("certificate missing signatureAlgorithm"))?;
        let sig_value = root
            .child(2)
            .ok_or_else(|| cert_err("certificate missing signatureValue"))?;
        let signature = sig_value.as_bit_string()?.to_vec();

        let mut idx = 0usize;
        if tbs.children.first().map(|c| c.tag) == Some(0xa0) {
            idx += 1; // explicit version
        }
        let _serial = tbs
            .child(idx)
            .ok_or_else(|| cert_err("certificate missing serialNumber"))?;
        idx += 1;
        let _alg = tbs
            .child(idx)
            .ok_or_else(|| cert_err("certificate missing tbs signature algorithm"))?;
        idx += 1;
        let issuer = tbs
            .child(idx)
            .ok_or_else(|| cert_err("certificate missing issuer"))?;
        idx += 1;
        let validity = tbs
            .child(idx)
            .ok_or_else(|| cert_err("certificate missing validity"))?;
        idx += 1;
        let subject = tbs
            .child(idx)
            .ok_or_else(|| cert_err("certificate missing subject"))?;
        idx += 1;
        let spki = tbs
            .child(idx)
            .ok_or_else(|| cert_err("certificate missing subjectPublicKeyInfo"))?;
        idx += 1;

        let not_before = parse_asn1_time(
            validity
                .child(0)
                .ok_or_else(|| cert_err("certificate missing notBefore"))?,
        )?;
        let not_after = parse_asn1_time(
            validity
                .child(1)
                .ok_or_else(|| cert_err("certificate missing notAfter"))?,
        )?;

        let common_name = find_common_name(subject);

        let mut san_dns = Vec::new();
        let mut san_ips = Vec::new();
        let mut is_ca = false;
        for ext_wrapper in &tbs.children[idx..] {
            if ext_wrapper.tag != 0xa3 {
                continue;
            }
            let ext_seq = ext_wrapper
                .child(0)
                .ok_or_else(|| cert_err("malformed extensions"))?;
            for ext in &ext_seq.children {
                let oid_el = ext
                    .child(0)
                    .ok_or_else(|| cert_err("extension missing OID"))?;
                let oid = oid_el.as_oid()?;
                // Optional critical BOOLEAN precedes the OCTET STRING.
                let value_el = if ext.child(1).map(|c| c.tag) == Some(0x01) {
                    ext.child(2)
                } else {
                    ext.child(1)
                };
                let value = value_el
                    .ok_or_else(|| cert_err("extension missing value"))?
                    .as_octet_string()?;
                if oid == OID_SAN {
                    parse_san(value, &mut san_dns, &mut san_ips)?;
                } else if oid == OID_BASIC_CONSTRAINTS {
                    if let Ok(bc) = asn1::parse_der(value) {
                        if let Some(flag) = bc.child(0) {
                            is_ca = flag.as_bool().unwrap_or(false);
                        }
                    }
                }
            }
        }

        let alg_oid = sig_alg
            .child(0)
            .ok_or_else(|| cert_err("signatureAlgorithm missing OID"))?
            .as_oid()?;
        let signature_parameters = sig_alg.child(1).map(|c| c.raw.to_vec());

        Ok(Self {
            der: der.to_vec(),
            tbs: tbs.raw.to_vec(),
            issuer_name: issuer.raw.to_vec(),
            subject_name: subject.raw.to_vec(),
            common_name,
            san_dns,
            san_ips,
            not_before,
            not_after,
            public_key: parse_spki(spki)?,
            signature_algorithm: alg_oid,
            signature_parameters,
            signature,
            is_ca,
        })
    }

    /// Checks notBefore/notAfter against a Unix timestamp.
    pub fn is_valid_at(&self, unix_time: i64) -> bool {
        unix_time >= self.not_before && unix_time <= self.not_after
    }

    /// RFC 6125 hostname matching against SAN dNSName entries (wildcards
    /// allowed in the leftmost label) or iPAddress entries for IP literals.
    pub fn matches_hostname(&self, hostname: &str) -> bool {
        let host = hostname.trim_end_matches('.').to_ascii_lowercase();
        if let Ok(ip) = host.parse::<IpAddr>() {
            let bytes = match ip {
                IpAddr::V4(v4) => v4.octets().to_vec(),
                IpAddr::V6(v6) => v6.octets().to_vec(),
            };
            return self.san_ips.iter().any(|candidate| candidate == &bytes);
        }
        self.san_dns
            .iter()
            .any(|pattern| dns_name_matches(pattern, &host))
    }

    /// Verifies this certificate's signature with the issuer's public key.
    pub fn verify_signed_by(&self, issuer: &X509Cert) -> bool {
        verify_signature(
            &issuer.public_key,
            &self.signature_algorithm,
            self.signature_parameters.as_deref(),
            &self.tbs,
            &self.signature,
        )
    }
}

fn dns_name_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if let Some(rest) = pattern.strip_prefix("*.") {
        match host.split_once('.') {
            Some((label, tail)) => !label.is_empty() && tail == rest,
            None => false,
        }
    } else {
        pattern == host
    }
}

fn find_common_name(name: &DerElement<'_>) -> Option<String> {
    for rdn in &name.children {
        for attr in &rdn.children {
            if let (Some(oid), Some(value)) = (attr.child(0), attr.child(1)) {
                if oid.as_oid().ok().as_deref() == Some(OID_COMMON_NAME) {
                    return value.as_string().ok();
                }
            }
        }
    }
    None
}

fn parse_san(value: &[u8], dns: &mut Vec<String>, ips: &mut Vec<Vec<u8>>) -> Result<(), NetError> {
    let seq = asn1::parse_der(value)?;
    for name in &seq.children {
        match name.tag {
            0x82 => dns.push(String::from_utf8_lossy(name.value).into_owned()),
            0x87 => ips.push(name.value.to_vec()),
            _ => {}
        }
    }
    Ok(())
}

fn parse_spki(spki: &DerElement<'_>) -> Result<PublicKey, NetError> {
    spki.expect_tag(0x30)?;
    let alg = spki
        .child(0)
        .ok_or_else(|| cert_err("SPKI missing algorithm"))?;
    let bits = spki
        .child(1)
        .ok_or_else(|| cert_err("SPKI missing key bits"))?;
    let key_bytes = bits.as_bit_string()?;
    let oid = alg
        .child(0)
        .ok_or_else(|| cert_err("SPKI missing algorithm OID"))?
        .as_oid()?;
    match oid.as_str() {
        OID_RSA_ENCRYPTION => {
            let rsa_key = asn1::parse_der(key_bytes)?;
            let n = rsa_key
                .child(0)
                .ok_or_else(|| cert_err("RSAPublicKey missing modulus"))?
                .as_unsigned_integer()?;
            let e = rsa_key
                .child(1)
                .ok_or_else(|| cert_err("RSAPublicKey missing exponent"))?
                .as_unsigned_integer()?;
            Ok(PublicKey::Rsa { n, e })
        }
        OID_EC_PUBLIC_KEY => {
            let curve = alg
                .child(1)
                .ok_or_else(|| cert_err("EC key missing curve"))?
                .as_oid()?;
            if curve == OID_PRIME256V1 && key_bytes.len() == 65 && key_bytes[0] == 0x04 {
                Ok(PublicKey::P256 {
                    point: key_bytes.to_vec(),
                })
            } else {
                Ok(PublicKey::Unsupported(format!("ec curve {curve}")))
            }
        }
        other => Ok(PublicKey::Unsupported(other.to_string())),
    }
}

/// Verifies a certificate-style signature: `alg` identifies the hash and
/// padding, `msg` is the signed content (already the exact signed bytes).
fn verify_signature(
    key: &PublicKey,
    alg: &str,
    params: Option<&[u8]>,
    msg: &[u8],
    sig: &[u8],
) -> bool {
    match key {
        PublicKey::Rsa { n, e } => match alg {
            OID_SHA256_WITH_RSA => rsa::verify_rsa_pkcs1_sha256(n, e, msg, sig),
            OID_SHA384_WITH_RSA => rsa::verify_rsa_pkcs1_sha384(n, e, msg, sig),
            OID_RSASSA_PSS => match params.and_then(pss_hash_oid) {
                Some(oid) if oid == OID_SHA256 => rsa::verify_rsa_pss_sha256(n, e, msg, sig),
                Some(oid) if oid == OID_SHA384 => rsa::verify_rsa_pss_sha384(n, e, msg, sig),
                _ => false,
            },
            _ => false,
        },
        PublicKey::P256 { point } => {
            if alg != OID_ECDSA_WITH_SHA256 {
                return false;
            }
            let Ok(sig_seq) = asn1::parse_der(sig) else {
                return false;
            };
            let (Some(r), Some(s)) = (sig_seq.child(0), sig_seq.child(1)) else {
                return false;
            };
            let (Ok(r), Ok(s)) = (r.as_unsigned_integer(), s.as_unsigned_integer()) else {
                return false;
            };
            p256::verify_ecdsa_p256_sha256(point, msg, &r, &s)
        }
        PublicKey::Unsupported(_) => false,
    }
}

fn pss_hash_oid(params: &[u8]) -> Option<String> {
    let seq = asn1::parse_der(params).ok()?;
    for child in &seq.children {
        if child.tag == 0xa0 {
            let hash_alg = child.child(0)?;
            return hash_alg.child(0)?.as_oid().ok();
        }
    }
    None
}

fn parse_asn1_time(element: &DerElement<'_>) -> Result<i64, NetError> {
    let text = String::from_utf8_lossy(element.value);
    let generalized = match element.tag {
        0x17 => false,
        0x18 => true,
        other => return Err(cert_err(format!("unsupported time tag 0x{other:02x}"))),
    };
    parse_time_text(&text, generalized).ok_or_else(|| cert_err(format!("malformed time '{text}'")))
}

fn take_digits(bytes: &[u8], pos: &mut usize, count: usize) -> Option<i64> {
    if *pos + count > bytes.len() {
        return None;
    }
    let mut value = 0i64;
    for &b in &bytes[*pos..*pos + count] {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(b - b'0');
    }
    *pos += count;
    Some(value)
}

fn parse_time_text(text: &str, generalized: bool) -> Option<i64> {
    let bytes = text.as_bytes();
    let mut pos = 0;
    let mut year = take_digits(bytes, &mut pos, if generalized { 4 } else { 2 })?;
    if !generalized {
        year += if year >= 50 { 1900 } else { 2000 };
    }
    let month = take_digits(bytes, &mut pos, 2)?;
    let day = take_digits(bytes, &mut pos, 2)?;
    let hour = take_digits(bytes, &mut pos, 2)?;
    let minute = take_digits(bytes, &mut pos, 2)?;
    let second = if pos + 2 <= bytes.len() && bytes[pos].is_ascii_digit() {
        take_digits(bytes, &mut pos, 2)?
    } else {
        0
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let offset_secs = match bytes.get(pos) {
        None | Some(b'Z') => 0,
        Some(&sign @ (b'+' | b'-')) => {
            pos += 1;
            let oh = take_digits(bytes, &mut pos, 2)?;
            let om = take_digits(bytes, &mut pos, 2)?;
            let magnitude = oh * 3600 + om * 60;
            if sign == b'+' {
                magnitude
            } else {
                -magnitude
            }
        }
        Some(_) => return None,
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs)
}

/// Days since 1970-01-01 for a proleptic Gregorian civil date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A set of trusted root certificates.
#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    certs: Vec<X509Cert>,
}

/// Shared system trust store, loaded once per process.
static SYSTEM_TRUST: std::sync::OnceLock<Result<Arc<TrustStore>, NetError>> =
    std::sync::OnceLock::new();

/// Returns the process-wide system trust store (loaded lazily).
pub fn system_trust_store() -> Result<Arc<TrustStore>, NetError> {
    SYSTEM_TRUST
        .get_or_init(|| TrustStore::load_system().map(Arc::new))
        .clone()
}

impl TrustStore {
    /// Loads CA certificates from the platform locations:
    /// `/etc/ssl/certs/ca-certificates.crt`, `/etc/ssl/certs/`,
    /// `/system/etc/security/cacerts/`, `/apex/com.android.conscrypt/cacerts/`.
    pub fn load_system() -> Result<Self, NetError> {
        let mut certs = Vec::new();
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        for path in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/ssl/certs/",
            "/system/etc/security/cacerts/",
            "/apex/com.android.conscrypt/cacerts/",
        ] {
            load_pem_path(Path::new(path), &mut certs, &mut seen);
        }
        if certs.is_empty() {
            return Err(cert_err("no system CA certificates found"));
        }
        Ok(Self { certs })
    }

    /// Builds a trust store from PEM text (invalid blocks are ignored).
    pub fn from_pem(pem: &str) -> Self {
        let mut certs = Vec::new();
        let mut seen = HashSet::new();
        load_pem_text(pem, &mut certs, &mut seen);
        Self { certs }
    }

    /// Adds a single DER certificate to the store.
    pub fn add_der(&mut self, der: &[u8]) -> Result<(), NetError> {
        self.certs.push(X509Cert::parse(der)?);
        Ok(())
    }

    /// Number of trusted certificates.
    pub fn len(&self) -> usize {
        self.certs.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.certs.is_empty()
    }

    /// Trusted certificates.
    pub fn certs(&self) -> &[X509Cert] {
        &self.certs
    }

    /// Verifies `leaf_and_chain` (leaf first) against this store and checks
    /// the leaf's validity period and hostname.
    pub fn verify_chain(&self, leaf_and_chain: &[Vec<u8>], hostname: &str) -> Result<(), NetError> {
        let leaf_der = leaf_and_chain
            .first()
            .ok_or_else(|| cert_err("empty certificate chain"))?;
        let leaf = X509Cert::parse(leaf_der)?;
        let now = unix_now();
        if !leaf.is_valid_at(now) {
            return Err(cert_err("leaf certificate is expired or not yet valid"));
        }
        if !leaf.matches_hostname(hostname) {
            return Err(cert_err(format!(
                "certificate is not valid for hostname '{hostname}'"
            )));
        }

        let mut intermediates = Vec::new();
        for der in &leaf_and_chain[1..] {
            if let Ok(cert) = X509Cert::parse(der) {
                intermediates.push(cert);
            }
        }

        let mut current = leaf;
        let mut used = vec![false; intermediates.len()];
        for _ in 0..10 {
            for anchor in &self.certs {
                if anchor.subject_name == current.issuer_name && current.verify_signed_by(anchor) {
                    return Ok(());
                }
            }
            let next = intermediates
                .iter()
                .enumerate()
                .find(|(idx, cert)| !used[*idx] && cert.subject_name == current.issuer_name);
            let Some((idx, issuer)) = next else {
                return Err(cert_err("no path from certificate to a trusted root"));
            };
            if !issuer.is_ca {
                return Err(cert_err("intermediate certificate is not a CA"));
            }
            if !issuer.is_valid_at(now) {
                return Err(cert_err(
                    "intermediate certificate is expired or not yet valid",
                ));
            }
            if !current.verify_signed_by(issuer) {
                return Err(cert_err("certificate signature verification failed"));
            }
            used[idx] = true;
            current = issuer.clone();
        }
        Err(cert_err("certificate chain exceeds maximum depth"))
    }
}

fn load_pem_path(path: &Path, certs: &mut Vec<X509Cert>, seen: &mut HashSet<Vec<u8>>) {
    if path.is_file() {
        if let Ok(text) = std::fs::read_to_string(path) {
            load_pem_text(&text, certs, seen);
        }
    } else if path.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_file() {
                if let Ok(text) = std::fs::read_to_string(&entry_path) {
                    load_pem_text(&text, certs, seen);
                }
            }
        }
    }
}

fn load_pem_text(pem: &str, certs: &mut Vec<X509Cert>, seen: &mut HashSet<Vec<u8>>) {
    for der in pem_certificate_blocks(pem) {
        if seen.contains(&der) {
            continue;
        }
        if let Ok(cert) = X509Cert::parse(&der) {
            seen.insert(der);
            certs.push(cert);
        }
    }
}

/// Extracts all `CERTIFICATE` PEM blocks as DER bytes.
pub fn pem_certificate_blocks(pem: &str) -> Vec<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let Some(end) = after.find(END) else {
            break;
        };
        let payload: String = after[..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if let Ok(der) = base64::decode(&payload) {
            out.push(der);
        }
        rest = &after[end + END.len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10957);
        assert_eq!(days_from_civil(2026, 12, 19), 20806);
    }

    #[test]
    fn utc_time() {
        let el = DerElement {
            tag: 0x17,
            value: b"491231235959Z",
            raw: b"",
            children: Vec::new(),
        };
        // 2049-12-31T23:59:59Z
        assert_eq!(parse_asn1_time(&el).unwrap(), 2524607999);
    }

    #[test]
    fn generalized_time_with_offset() {
        let el = DerElement {
            tag: 0x18,
            value: b"20261219120000+0100",
            raw: b"",
            children: Vec::new(),
        };
        assert_eq!(
            parse_asn1_time(&el).unwrap(),
            days_from_civil(2026, 12, 19) * 86400 + 11 * 3600
        );
    }

    #[test]
    fn wildcard_matching() {
        assert!(dns_name_matches("*.example.com", "foo.example.com"));
        assert!(dns_name_matches("*.example.com", "FOO.EXAMPLE.COM"));
        assert!(!dns_name_matches("*.example.com", "example.com"));
        assert!(!dns_name_matches("*.example.com", "a.b.example.com"));
        assert!(dns_name_matches("example.com", "example.com"));
        assert!(!dns_name_matches("example.com", "www.example.com"));
    }

    #[test]
    fn pem_blocks_roundtrip() {
        let der = [0x30, 0x00];
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64::encode(&der)
        );
        assert_eq!(pem_certificate_blocks(&pem), vec![der.to_vec()]);
    }

    /// Parses the system bundle and checks that self-signed roots verify
    /// their own signature (broad ASN.1/X.509 parser validation).
    #[test]
    fn system_roots_self_signatures_verify() {
        let store = match TrustStore::load_system() {
            Ok(store) => store,
            Err(_) => return, // no system bundle in this environment
        };
        assert!(!store.is_empty());
        let mut checked = 0;
        for cert in store.certs() {
            if cert.subject_name != cert.issuer_name {
                continue;
            }
            if matches!(cert.public_key, PublicKey::Unsupported(_)) {
                continue;
            }
            if cert.verify_signed_by(cert) {
                checked += 1;
            }
        }
        assert!(checked > 0, "no self-signed root verified");
    }
}
