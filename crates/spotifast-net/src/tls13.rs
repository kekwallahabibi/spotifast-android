//! RFC 8446 TLS 1.3 client.
//!
//! Supports `TLS_AES_128_GCM_SHA256` (0x1301), `TLS_AES_256_GCM_SHA384`
//! (0x1302) and `TLS_CHACHA20_POLY1305_SHA256` (0x1303) with X25519 key
//! exchange, HelloRetryRequest, middlebox ChangeCipherSpec skipping, full
//! transcript verification, CertificateVerify (RSA-PSS / RSA-PKCS1 /
//! ECDSA-P256) and Finished HMAC verification.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use spotifast_crypto::{
    aes::{aes128_gcm_decrypt, aes128_gcm_encrypt, aes256_gcm_decrypt, aes256_gcm_encrypt},
    chacha20::{chacha20_poly1305_decrypt, chacha20_poly1305_encrypt},
    constant_time_eq,
    p256::verify_ecdsa_p256_sha256,
    rand::random_bytes,
    rsa,
    sha256::{hmac_sha256, hmac_sha384, sha256, sha384},
    x25519::X25519Keypair,
};

use crate::asn1;
use crate::x509::{self, PublicKey, TrustStore, X509Cert};
use crate::NetError;

/// Default socket/operation timeout for TLS connections.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

const GROUP_X25519: u16 = 0x001d;
const EXT_SERVER_NAME: u16 = 0x0000;
const EXT_SUPPORTED_GROUPS: u16 = 0x000a;
const EXT_SIGNATURE_ALGORITHMS: u16 = 0x000d;
const EXT_ALPN: u16 = 0x0010;
const EXT_SUPPORTED_VERSIONS: u16 = 0x002b;
const EXT_COOKIE: u16 = 0x002c;
const EXT_KEY_SHARE: u16 = 0x0033;
const EXT_PRE_SHARED_KEY: u16 = 0x0029;

const HRR_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

fn tls_err(msg: impl Into<String>) -> NetError {
    NetError::Tls(msg.into())
}

fn cert_err(msg: impl Into<String>) -> NetError {
    NetError::CertVerify(msg.into())
}

/// TLS client configuration.
#[derive(Debug, Clone)]
pub struct TlsConfig {
    /// Whether to validate the server certificate chain and hostname.
    pub verify_certs: bool,
    /// Trust anchors; the system store is used when `None`.
    pub trust_store: Option<Arc<TrustStore>>,
    /// ALPN protocols to offer, in preference order.
    pub alpn: Vec<String>,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            verify_certs: true,
            trust_store: None,
            alpn: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashAlg {
    Sha256,
    Sha384,
}

impl HashAlg {
    fn len(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha384 => 48,
        }
    }

    fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            HashAlg::Sha256 => sha256(data).to_vec(),
            HashAlg::Sha384 => sha384(data).to_vec(),
        }
    }

    fn hmac(self, key: &[u8], data: &[u8]) -> Vec<u8> {
        match self {
            HashAlg::Sha256 => hmac_sha256(key, data).to_vec(),
            HashAlg::Sha384 => hmac_sha384(key, data).to_vec(),
        }
    }

    /// HKDF-Extract(salt, IKM) = HMAC(salt, IKM).
    fn extract(self, salt: &[u8], ikm: &[u8]) -> Vec<u8> {
        self.hmac(salt, ikm)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CipherSuite {
    Aes128GcmSha256,
    Aes256GcmSha384,
    Chacha20Poly1305Sha256,
}

impl CipherSuite {
    fn from_u16(value: u16) -> Option<Self> {
        match value {
            0x1301 => Some(CipherSuite::Aes128GcmSha256),
            0x1302 => Some(CipherSuite::Aes256GcmSha384),
            0x1303 => Some(CipherSuite::Chacha20Poly1305Sha256),
            _ => None,
        }
    }

    fn id(self) -> u16 {
        match self {
            CipherSuite::Aes128GcmSha256 => 0x1301,
            CipherSuite::Aes256GcmSha384 => 0x1302,
            CipherSuite::Chacha20Poly1305Sha256 => 0x1303,
        }
    }

    fn hash(self) -> HashAlg {
        match self {
            CipherSuite::Aes128GcmSha256 | CipherSuite::Chacha20Poly1305Sha256 => HashAlg::Sha256,
            CipherSuite::Aes256GcmSha384 => HashAlg::Sha384,
        }
    }

    fn key_len(self) -> usize {
        match self {
            CipherSuite::Aes128GcmSha256 => 16,
            CipherSuite::Aes256GcmSha384 | CipherSuite::Chacha20Poly1305Sha256 => 32,
        }
    }
}

const OFFERED_SUITES: [CipherSuite; 3] = [
    CipherSuite::Aes128GcmSha256,
    CipherSuite::Aes256GcmSha384,
    CipherSuite::Chacha20Poly1305Sha256,
];

/// AEAD key for the negotiated cipher suite.
#[derive(Debug)]
enum AeadKey {
    Aes128([u8; 16]),
    Aes256([u8; 32]),
    ChaCha20([u8; 32]),
}

impl AeadKey {
    fn new(suite: CipherSuite, key: &[u8]) -> Result<Self, NetError> {
        match suite {
            CipherSuite::Aes128GcmSha256 => {
                let mut k = [0u8; 16];
                if key.len() != k.len() {
                    return Err(tls_err("invalid AES-128 key length"));
                }
                k.copy_from_slice(key);
                Ok(AeadKey::Aes128(k))
            }
            CipherSuite::Aes256GcmSha384 => {
                let mut k = [0u8; 32];
                if key.len() != k.len() {
                    return Err(tls_err("invalid AES-256 key length"));
                }
                k.copy_from_slice(key);
                Ok(AeadKey::Aes256(k))
            }
            CipherSuite::Chacha20Poly1305Sha256 => {
                let mut k = [0u8; 32];
                if key.len() != k.len() {
                    return Err(tls_err("invalid ChaCha20 key length"));
                }
                k.copy_from_slice(key);
                Ok(AeadKey::ChaCha20(k))
            }
        }
    }

    fn seal(&self, nonce: &[u8; 12], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
        let (mut ciphertext, tag) = match self {
            AeadKey::Aes128(k) => aes128_gcm_encrypt(k, nonce, aad, plaintext),
            AeadKey::Aes256(k) => aes256_gcm_encrypt(k, nonce, aad, plaintext),
            AeadKey::ChaCha20(k) => chacha20_poly1305_encrypt(k, nonce, aad, plaintext),
        };
        ciphertext.extend_from_slice(&tag);
        ciphertext
    }

    fn open(&self, nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, NetError> {
        if ciphertext.len() < 16 {
            return Err(tls_err("TLS record too short"));
        }
        let (body, tag) = ciphertext.split_at(ciphertext.len() - 16);
        let mut tag_arr = [0u8; 16];
        tag_arr.copy_from_slice(tag);
        let result = match self {
            AeadKey::Aes128(k) => aes128_gcm_decrypt(k, nonce, aad, body, &tag_arr),
            AeadKey::Aes256(k) => aes256_gcm_decrypt(k, nonce, aad, body, &tag_arr),
            AeadKey::ChaCha20(k) => chacha20_poly1305_decrypt(k, nonce, aad, body, &tag_arr),
        };
        result.map_err(|_| tls_err("record authentication failed"))
    }
}

/// Per-direction record protection state (key, IV, sequence number).
struct RecordKeys {
    aead: AeadKey,
    iv: [u8; 12],
    seq: u64,
}

impl RecordKeys {
    fn new(suite: CipherSuite, secret: &[u8]) -> Result<Self, NetError> {
        let hash = suite.hash();
        let key = expand_label(hash, secret, "key", &[], suite.key_len());
        let iv_bytes = expand_label(hash, secret, "iv", &[], 12);
        let mut iv = [0u8; 12];
        iv.copy_from_slice(&iv_bytes);
        Ok(Self {
            aead: AeadKey::new(suite, &key)?,
            iv,
            seq: 0,
        })
    }

    fn nonce(&self) -> [u8; 12] {
        let mut nonce = self.iv;
        let seq = self.seq.to_be_bytes();
        for (n, s) in nonce[4..].iter_mut().zip(seq.iter()) {
            *n ^= *s;
        }
        nonce
    }

    fn increment(&mut self) {
        self.seq = self.seq.wrapping_add(1);
    }
}

fn hkdf_expand(hash: HashAlg, prk: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len);
    let mut block: Vec<u8> = Vec::new();
    let mut counter = 1u8;
    while out.len() < out_len {
        let mut msg = block.clone();
        msg.extend_from_slice(info);
        msg.push(counter);
        block = hash.hmac(prk, &msg);
        let take = (out_len - out.len()).min(block.len());
        out.extend_from_slice(&block[..take]);
        counter = counter.wrapping_add(1);
    }
    out
}

/// HKDF-Expand-Label as defined in RFC 8446 §7.1.
fn expand_label(
    hash: HashAlg,
    secret: &[u8],
    label: &str,
    context: &[u8],
    out_len: usize,
) -> Vec<u8> {
    let full_label = format!("tls13 {label}");
    let mut info = Vec::with_capacity(4 + full_label.len() + context.len());
    info.extend_from_slice(&(out_len as u16).to_be_bytes());
    info.push(full_label.len() as u8);
    info.extend_from_slice(full_label.as_bytes());
    info.push(context.len() as u8);
    info.extend_from_slice(context);
    hkdf_expand(hash, secret, &info, out_len)
}

/// Small cursor over a byte slice with TLS-style primitives.
struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8, NetError> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| tls_err("truncated handshake message"))?;
        self.pos += 1;
        Ok(b)
    }

    fn u16(&mut self) -> Result<u16, NetError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u24(&mut self) -> Result<usize, NetError> {
        let bytes = self.take(3)?;
        Ok(usize::from(bytes[0]) << 16 | usize::from(bytes[1]) << 8 | usize::from(bytes[2]))
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], NetError> {
        let end = self
            .pos
            .checked_add(count)
            .ok_or_else(|| tls_err("handshake length overflow"))?;
        if end > self.data.len() {
            return Err(tls_err("truncated handshake message"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }
}

fn handshake_message(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(4 + body.len());
    msg.push(msg_type);
    msg.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    msg.extend_from_slice(body);
    msg
}

fn push_extension(out: &mut Vec<u8>, ext_type: u16, value: &[u8]) {
    out.extend_from_slice(&ext_type.to_be_bytes());
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value);
}

fn find_ext(extensions: &[(u16, Vec<u8>)], ext_type: u16) -> Option<&[u8]> {
    extensions
        .iter()
        .find(|(ty, _)| *ty == ext_type)
        .map(|(_, value)| value.as_slice())
}

fn parse_extension_block(data: &[u8]) -> Result<Vec<(u16, Vec<u8>)>, NetError> {
    let mut reader = ByteReader::new(data);
    let mut out = Vec::new();
    while !reader.is_empty() {
        let ext_type = reader.u16()?;
        let len = reader.u16()? as usize;
        out.push((ext_type, reader.take(len)?.to_vec()));
    }
    Ok(out)
}

fn build_client_hello(
    host: &str,
    config: &TlsConfig,
    session_id: &[u8; 32],
    random: &[u8; 32],
    key_share: &[u8; 32],
    cookie: Option<&[u8]>,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(random);
    body.push(session_id.len() as u8);
    body.extend_from_slice(session_id);
    body.extend_from_slice(&((OFFERED_SUITES.len() * 2) as u16).to_be_bytes());
    for suite in OFFERED_SUITES {
        body.extend_from_slice(&suite.id().to_be_bytes());
    }
    body.extend_from_slice(&[0x01, 0x00]); // only null compression

    let mut extensions = Vec::new();
    if host.parse::<std::net::IpAddr>().is_err() {
        let mut sni = Vec::new();
        sni.extend_from_slice(&((host.len() + 3) as u16).to_be_bytes());
        sni.push(0); // host_name
        sni.extend_from_slice(&(host.len() as u16).to_be_bytes());
        sni.extend_from_slice(host.as_bytes());
        push_extension(&mut extensions, EXT_SERVER_NAME, &sni);
    }
    // supported_groups
    let mut groups = Vec::new();
    groups.extend_from_slice(&2u16.to_be_bytes());
    groups.extend_from_slice(&GROUP_X25519.to_be_bytes());
    push_extension(&mut extensions, EXT_SUPPORTED_GROUPS, &groups);
    // signature_algorithms: only schemes this client can verify
    let schemes: [u16; 5] = [0x0403, 0x0804, 0x0805, 0x0401, 0x0501];
    let mut sig_algs = Vec::new();
    sig_algs.extend_from_slice(&((schemes.len() * 2) as u16).to_be_bytes());
    for scheme in schemes {
        sig_algs.extend_from_slice(&scheme.to_be_bytes());
    }
    push_extension(&mut extensions, EXT_SIGNATURE_ALGORITHMS, &sig_algs);
    // supported_versions (client form: list)
    push_extension(&mut extensions, EXT_SUPPORTED_VERSIONS, &[0x02, 0x03, 0x04]);
    // key_share (client form: list of shares)
    let mut shares = Vec::new();
    shares.extend_from_slice(&(2 + 2 + 32u16).to_be_bytes());
    shares.extend_from_slice(&GROUP_X25519.to_be_bytes());
    shares.extend_from_slice(&32u16.to_be_bytes());
    shares.extend_from_slice(key_share);
    push_extension(&mut extensions, EXT_KEY_SHARE, &shares);
    // ALPN
    if !config.alpn.is_empty() {
        let mut list = Vec::new();
        for proto in &config.alpn {
            list.push(proto.len() as u8);
            list.extend_from_slice(proto.as_bytes());
        }
        let mut alpn = Vec::new();
        alpn.extend_from_slice(&(list.len() as u16).to_be_bytes());
        alpn.extend_from_slice(&list);
        push_extension(&mut extensions, EXT_ALPN, &alpn);
    }
    // cookie (echoed from HelloRetryRequest)
    if let Some(cookie) = cookie {
        let mut value = Vec::new();
        value.extend_from_slice(&(cookie.len() as u16).to_be_bytes());
        value.extend_from_slice(cookie);
        push_extension(&mut extensions, EXT_COOKIE, &value);
    }

    body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
    body.extend_from_slice(&extensions);
    handshake_message(1, &body)
}

struct ServerHelloMsg {
    random: [u8; 32],
    cipher: u16,
    extensions: Vec<(u16, Vec<u8>)>,
}

fn parse_server_hello(body: &[u8]) -> Result<ServerHelloMsg, NetError> {
    let mut reader = ByteReader::new(body);
    let _legacy_version = reader.u16()?;
    let mut random = [0u8; 32];
    random.copy_from_slice(reader.take(32)?);
    let session_id_len = reader.u8()? as usize;
    reader.take(session_id_len)?;
    let cipher = reader.u16()?;
    let _compression = reader.u8()?;
    let ext_len = reader.u16()? as usize;
    let ext_data = reader.take(ext_len)?;
    Ok(ServerHelloMsg {
        random,
        cipher,
        extensions: parse_extension_block(ext_data)?,
    })
}

fn parse_encrypted_extensions(body: &[u8], config: &TlsConfig) -> Result<(), NetError> {
    let mut reader = ByteReader::new(body);
    let ext_len = reader.u16()? as usize;
    let extensions = parse_extension_block(reader.take(ext_len)?)?;
    if let Some(alpn) = find_ext(&extensions, EXT_ALPN) {
        let mut list_reader = ByteReader::new(alpn);
        let list_len = list_reader.u16()? as usize;
        let list = list_reader.take(list_len)?;
        let mut proto_reader = ByteReader::new(list);
        let proto_len = proto_reader.u8()? as usize;
        let proto = String::from_utf8_lossy(proto_reader.take(proto_len)?).into_owned();
        if !config.alpn.iter().any(|offered| offered == &proto) {
            return Err(tls_err(format!(
                "server selected unoffered ALPN protocol '{proto}'"
            )));
        }
    }
    Ok(())
}

fn parse_certificate(body: &[u8]) -> Result<Vec<Vec<u8>>, NetError> {
    let mut reader = ByteReader::new(body);
    let context_len = reader.u8()? as usize;
    reader.take(context_len)?;
    let list_len = reader.u24()?;
    let mut list = ByteReader::new(reader.take(list_len)?);
    let mut certs = Vec::new();
    while !list.is_empty() {
        let cert_len = list.u24()?;
        certs.push(list.take(cert_len)?.to_vec());
        let ext_len = list.u16()? as usize;
        list.take(ext_len)?;
    }
    Ok(certs)
}

fn ecdsa_der_verify(point: &[u8], msg: &[u8], sig_der: &[u8]) -> bool {
    let Ok(seq) = asn1::parse_der(sig_der) else {
        return false;
    };
    let (Some(r), Some(s)) = (seq.child(0), seq.child(1)) else {
        return false;
    };
    let (Ok(r), Ok(s)) = (r.as_unsigned_integer(), s.as_unsigned_integer()) else {
        return false;
    };
    verify_ecdsa_p256_sha256(point, msg, &r, &s)
}

fn verify_certificate_verify(
    body: &[u8],
    leaf_der: Option<&Vec<u8>>,
    transcript_hash: &[u8],
) -> Result<(), NetError> {
    let leaf_der = leaf_der.ok_or_else(|| cert_err("CertificateVerify without Certificate"))?;
    let leaf = X509Cert::parse(leaf_der)?;
    let mut reader = ByteReader::new(body);
    let scheme = reader.u16()?;
    let sig_len = reader.u16()? as usize;
    let sig = reader.take(sig_len)?;

    let mut content = vec![0x20u8; 64];
    content.extend_from_slice(b"TLS 1.3, server CertificateVerify");
    content.push(0);
    content.extend_from_slice(transcript_hash);

    let ok = match (&leaf.public_key, scheme) {
        (PublicKey::P256 { point }, 0x0403) => ecdsa_der_verify(point, &content, sig),
        (PublicKey::Rsa { n, e }, 0x0804) => rsa::verify_rsa_pss_sha256(n, e, &content, sig),
        (PublicKey::Rsa { n, e }, 0x0805) => rsa::verify_rsa_pss_sha384(n, e, &content, sig),
        (PublicKey::Rsa { n, e }, 0x0401) => rsa::verify_rsa_pkcs1_sha256(n, e, &content, sig),
        (PublicKey::Rsa { n, e }, 0x0501) => rsa::verify_rsa_pkcs1_sha384(n, e, &content, sig),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(cert_err(format!(
            "CertificateVerify signature invalid (scheme 0x{scheme:04x})"
        )))
    }
}

fn verify_finished(
    hash: HashAlg,
    base_secret: &[u8],
    transcript_hash: &[u8],
    verify_data: &[u8],
) -> Result<(), NetError> {
    let finished_key = expand_label(hash, base_secret, "finished", &[], hash.len());
    let expected = hash.hmac(&finished_key, transcript_hash);
    if constant_time_eq(&expected, verify_data) {
        Ok(())
    } else {
        Err(tls_err("server Finished MAC mismatch"))
    }
}

fn alert_error(payload: &[u8]) -> NetError {
    let desc = payload.get(1).copied().unwrap_or(0);
    let name = match desc {
        0 => "close_notify",
        10 => "unexpected_message",
        20 => "bad_record_mac",
        22 => "record_overflow",
        40 => "handshake_failure",
        42 => "bad_certificate",
        43 => "unsupported_certificate",
        44 => "certificate_revoked",
        45 => "certificate_expired",
        46 => "certificate_unknown",
        47 => "illegal_parameter",
        48 => "unknown_ca",
        49 => "access_denied",
        50 => "decode_error",
        51 => "decrypt_error",
        70 => "protocol_version",
        71 => "insufficient_security",
        80 => "internal_error",
        90 => "user_canceled",
        109 => "missing_extension",
        110 => "unsupported_extension",
        112 => "unrecognized_name",
        116 => "certificate_required",
        120 => "no_application_protocol",
        _ => "unknown",
    };
    NetError::Tls(format!("server sent alert {name} ({desc})"))
}

fn net_to_io(err: NetError) -> io::Error {
    let kind = if err == NetError::Timeout {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, err.to_string())
}

/// A TLS 1.3 client stream over TCP.
pub struct TlsStream {
    stream: TcpStream,
    read_keys: Option<RecordKeys>,
    write_keys: Option<RecordKeys>,
    read_secret: Vec<u8>,
    write_secret: Vec<u8>,
    hash: HashAlg,
    suite: CipherSuite,
    handshake_buf: Vec<u8>,
    read_buf: Vec<u8>,
    peer_certs: Vec<Vec<u8>>,
    eof: bool,
}

impl TlsStream {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            read_keys: None,
            write_keys: None,
            read_secret: Vec::new(),
            write_secret: Vec::new(),
            hash: HashAlg::Sha256,
            suite: CipherSuite::Aes128GcmSha256,
            handshake_buf: Vec::new(),
            read_buf: Vec::new(),
            peer_certs: Vec::new(),
            eof: false,
        }
    }

    /// Connects to `host:port` over TCP and performs a TLS 1.3 handshake.
    pub fn connect(host: &str, port: u16, config: &TlsConfig) -> Result<Self, NetError> {
        let addrs = (host, port).to_socket_addrs()?;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, DEFAULT_TIMEOUT) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    return Self::connect_with_stream(stream, host, config);
                }
                Err(err) => last_err = Some(NetError::from(err)),
            }
        }
        Err(last_err.unwrap_or_else(|| NetError::Io(format!("could not resolve {host}:{port}"))))
    }

    /// Performs the handshake over an already connected TCP stream.
    pub fn connect_with_stream(
        stream: TcpStream,
        host: &str,
        config: &TlsConfig,
    ) -> Result<Self, NetError> {
        stream
            .set_read_timeout(Some(DEFAULT_TIMEOUT))
            .map_err(NetError::from)?;
        stream
            .set_write_timeout(Some(DEFAULT_TIMEOUT))
            .map_err(NetError::from)?;
        let mut tls = TlsStream::new(stream);
        tls.handshake(host, config)?;
        Ok(tls)
    }

    /// Certificates presented by the peer (leaf first), as DER.
    pub fn peer_certificates(&self) -> &[Vec<u8>] {
        &self.peer_certs
    }

    /// Updates socket read/write timeouts on the underlying TCP stream.
    pub fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(read)?;
        self.stream.set_write_timeout(write)
    }

    fn handshake(&mut self, host: &str, config: &TlsConfig) -> Result<(), NetError> {
        let session_id = random_bytes::<32>().map_err(NetError::from)?;
        let client_random = random_bytes::<32>().map_err(NetError::from)?;
        let mut keypair = X25519Keypair::generate();

        let mut transcript: Vec<u8> = Vec::new();
        let ch1 = build_client_hello(
            host,
            config,
            &session_id,
            &client_random,
            &keypair.public,
            None,
        );
        transcript.extend_from_slice(&ch1);
        self.write_record(22, &ch1)?;
        // Middlebox-compatibility dummy ChangeCipherSpec.
        self.write_record(20, &[1])?;

        let mut hs = Vec::new();
        let mut hrr_seen = false;
        let server_hello = loop {
            let msg = self.read_handshake(&mut hs)?;
            if msg[0] != 2 {
                return Err(tls_err(format!(
                    "expected ServerHello, got handshake type {}",
                    msg[0]
                )));
            }
            let hello = parse_server_hello(&msg[4..])?;
            if hello.random == HRR_RANDOM {
                if hrr_seen {
                    return Err(tls_err("server sent a second HelloRetryRequest"));
                }
                hrr_seen = true;
                let suite = CipherSuite::from_u16(hello.cipher)
                    .ok_or_else(|| tls_err("HelloRetryRequest selected an unsupported cipher"))?;
                self.suite = suite;
                self.hash = suite.hash();
                let groups = find_ext(&hello.extensions, EXT_SUPPORTED_VERSIONS)
                    .ok_or_else(|| tls_err("HelloRetryRequest missing supported_versions"))?;
                if groups != [0x03, 0x04] {
                    return Err(tls_err("server does not support TLS 1.3"));
                }
                let selected_group = find_ext(&hello.extensions, EXT_KEY_SHARE)
                    .and_then(|data| {
                        (data.len() >= 2).then(|| u16::from_be_bytes([data[0], data[1]]))
                    })
                    .ok_or_else(|| tls_err("HelloRetryRequest missing key_share"))?;
                if selected_group != GROUP_X25519 {
                    return Err(tls_err(
                        "server requested an unsupported key exchange group",
                    ));
                }
                let cookie = find_ext(&hello.extensions, EXT_COOKIE).map(<[u8]>::to_vec);

                let hrr_hash = self.hash.digest(&transcript);
                let mut next_transcript = message_hash_message(&hrr_hash);
                keypair = X25519Keypair::generate();
                let ch2 = build_client_hello(
                    host,
                    config,
                    &session_id,
                    &client_random,
                    &keypair.public,
                    cookie.as_deref(),
                );
                next_transcript.extend_from_slice(&ch2);
                transcript = next_transcript;
                self.write_record(22, &ch2)?;
                self.write_record(20, &[1])?;
                continue;
            }
            transcript.extend_from_slice(&msg);
            break hello;
        };

        let suite = CipherSuite::from_u16(server_hello.cipher)
            .ok_or_else(|| tls_err("server selected an unsupported cipher suite"))?;
        if hrr_seen && suite != self.suite {
            return Err(tls_err(
                "server changed cipher suite after HelloRetryRequest",
            ));
        }
        self.suite = suite;
        self.hash = suite.hash();
        let versions = find_ext(&server_hello.extensions, EXT_SUPPORTED_VERSIONS)
            .ok_or_else(|| tls_err("ServerHello missing supported_versions"))?;
        if versions != [0x03, 0x04] {
            return Err(tls_err("server did not negotiate TLS 1.3"));
        }
        if find_ext(&server_hello.extensions, EXT_PRE_SHARED_KEY).is_some() {
            return Err(tls_err("server selected a PSK which was not offered"));
        }
        let share = find_ext(&server_hello.extensions, EXT_KEY_SHARE)
            .ok_or_else(|| tls_err("ServerHello missing key_share"))?;
        let mut share_reader = ByteReader::new(share);
        let group = share_reader.u16()?;
        let share_len = share_reader.u16()? as usize;
        let peer_share = share_reader.take(share_len)?;
        if group != GROUP_X25519 || peer_share.len() != 32 {
            return Err(tls_err("unsupported server key share"));
        }
        let mut peer = [0u8; 32];
        peer.copy_from_slice(peer_share);
        let shared = keypair
            .diffie_hellman(peer)
            .map_err(|_| tls_err("invalid X25519 shared secret"))?;

        let hash = self.hash;
        let zeroes = vec![0u8; hash.len()];
        let empty_hash = hash.digest(&[]);
        let early_secret = hash.extract(&zeroes, &zeroes);
        let derived = expand_label(hash, &early_secret, "derived", &empty_hash, hash.len());
        let handshake_secret = hash.extract(&derived, &shared);
        let transcript_hash = hash.digest(&transcript);
        let client_hs_secret = expand_label(
            hash,
            &handshake_secret,
            "c hs traffic",
            &transcript_hash,
            hash.len(),
        );
        let server_hs_secret = expand_label(
            hash,
            &handshake_secret,
            "s hs traffic",
            &transcript_hash,
            hash.len(),
        );
        let derived2 = expand_label(hash, &handshake_secret, "derived", &empty_hash, hash.len());
        let master_secret = hash.extract(&derived2, &zeroes);

        self.write_keys = Some(RecordKeys::new(suite, &client_hs_secret)?);
        self.read_keys = Some(RecordKeys::new(suite, &server_hs_secret)?);

        let mut cert_chain: Vec<Vec<u8>> = Vec::new();
        let mut cert_request_context: Option<Vec<u8>> = None;
        loop {
            let msg = self.read_handshake(&mut hs)?;
            match msg[0] {
                8 => {
                    parse_encrypted_extensions(&msg[4..], config)?;
                    transcript.extend_from_slice(&msg);
                }
                11 => {
                    cert_chain = parse_certificate(&msg[4..])?;
                    if cert_chain.is_empty() {
                        return Err(cert_err("server sent an empty certificate list"));
                    }
                    if config.verify_certs {
                        let store = match &config.trust_store {
                            Some(store) => store.clone(),
                            None => x509::system_trust_store()?,
                        };
                        store.verify_chain(&cert_chain, host)?;
                    }
                    transcript.extend_from_slice(&msg);
                }
                13 => {
                    let mut reader = ByteReader::new(&msg[4..]);
                    let ctx_len = reader.u8()? as usize;
                    cert_request_context = Some(reader.take(ctx_len)?.to_vec());
                    transcript.extend_from_slice(&msg);
                }
                15 => {
                    verify_certificate_verify(
                        &msg[4..],
                        cert_chain.first(),
                        &hash.digest(&transcript),
                    )?;
                    transcript.extend_from_slice(&msg);
                }
                20 => {
                    verify_finished(
                        hash,
                        &server_hs_secret,
                        &hash.digest(&transcript),
                        &msg[4..],
                    )?;
                    transcript.extend_from_slice(&msg);
                    break;
                }
                other => {
                    return Err(tls_err(format!(
                        "unexpected handshake message type {other}"
                    )));
                }
            }
        }
        self.peer_certs = cert_chain;

        let final_hash = hash.digest(&transcript);
        let client_ap_secret = expand_label(
            hash,
            &master_secret,
            "c ap traffic",
            &final_hash,
            hash.len(),
        );
        let server_ap_secret = expand_label(
            hash,
            &master_secret,
            "s ap traffic",
            &final_hash,
            hash.len(),
        );

        // Answer a CertificateRequest with an empty certificate list.
        if let Some(context) = cert_request_context {
            let mut body = Vec::new();
            body.push(context.len() as u8);
            body.extend_from_slice(&context);
            body.extend_from_slice(&[0, 0, 0]);
            let msg = handshake_message(11, &body);
            self.write_record(22, &msg)?;
            transcript.extend_from_slice(&msg);
        }

        // Client Finished under the client handshake keys.
        let finished_key = expand_label(hash, &client_hs_secret, "finished", &[], hash.len());
        let verify_data = hash.hmac(&finished_key, &hash.digest(&transcript));
        let client_finished = handshake_message(20, &verify_data);
        self.write_record(22, &client_finished)?;

        self.read_secret = server_ap_secret;
        self.write_secret = client_ap_secret;
        self.read_keys = Some(RecordKeys::new(suite, &self.read_secret)?);
        self.write_keys = Some(RecordKeys::new(suite, &self.write_secret)?);
        self.handshake_buf = hs;
        Ok(())
    }

    fn read_record(&mut self) -> Result<(u8, Vec<u8>), NetError> {
        let mut header = [0u8; 5];
        self.stream
            .read_exact(&mut header)
            .map_err(NetError::from)?;
        let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
        if len > 16_384 + 2_048 {
            return Err(tls_err("oversized TLS record"));
        }
        let mut payload = vec![0u8; len];
        self.stream
            .read_exact(&mut payload)
            .map_err(NetError::from)?;

        if header[0] == 20 {
            // ChangeCipherSpec is always sent in the clear.
            return Ok((20, payload));
        }
        if header[0] == 23 {
            let keys = self
                .read_keys
                .as_mut()
                .ok_or_else(|| tls_err("encrypted record before keys are established"))?;
            let nonce = keys.nonce();
            let plaintext = keys.aead.open(&nonce, &header, &payload)?;
            keys.increment();
            let mut end = plaintext.len();
            while end > 0 && plaintext[end - 1] == 0 {
                end -= 1;
            }
            if end == 0 {
                return Err(tls_err("empty inner plaintext"));
            }
            let content_type = plaintext[end - 1];
            Ok((content_type, plaintext[..end - 1].to_vec()))
        } else {
            Ok((header[0], payload))
        }
    }

    fn write_record(&mut self, content_type: u8, data: &[u8]) -> Result<(), NetError> {
        let mut record = Vec::with_capacity(5 + data.len() + 17);
        if let Some(keys) = self.write_keys.as_mut() {
            let inner_len = data.len() + 1;
            record.extend_from_slice(&[23, 3, 3]);
            record.extend_from_slice(&((inner_len + 16) as u16).to_be_bytes());
            let aad = record.clone();
            let mut inner = Vec::with_capacity(inner_len);
            inner.extend_from_slice(data);
            inner.push(content_type);
            let nonce = keys.nonce();
            let ciphertext = keys.aead.seal(&nonce, &aad, &inner);
            keys.increment();
            record.extend_from_slice(&ciphertext);
        } else {
            record.extend_from_slice(&[content_type, 3, 3]);
            record.extend_from_slice(&(data.len() as u16).to_be_bytes());
            record.extend_from_slice(data);
        }
        self.stream.write_all(&record).map_err(NetError::from)?;
        self.stream.flush().map_err(NetError::from)
    }

    fn read_handshake(&mut self, hs: &mut Vec<u8>) -> Result<Vec<u8>, NetError> {
        loop {
            if hs.len() >= 4 {
                let len = u32::from_be_bytes([0, hs[1], hs[2], hs[3]]) as usize;
                if hs.len() >= 4 + len {
                    return Ok(hs.drain(..4 + len).collect());
                }
            }
            let (content_type, payload) = self.read_record()?;
            match content_type {
                22 => hs.extend_from_slice(&payload),
                20 => continue, // middlebox ChangeCipherSpec
                21 => return Err(alert_error(&payload)),
                other => {
                    return Err(tls_err(format!(
                        "unexpected record type {other} during handshake"
                    )));
                }
            }
        }
    }

    fn update_read_keys(&mut self) -> Result<(), NetError> {
        self.read_secret = expand_label(
            self.hash,
            &self.read_secret,
            "traffic upd",
            &[],
            self.hash.len(),
        );
        self.read_keys = Some(RecordKeys::new(self.suite, &self.read_secret)?);
        Ok(())
    }

    fn process_post_handshake(&mut self, data: &[u8]) -> Result<(), NetError> {
        self.handshake_buf.extend_from_slice(data);
        loop {
            if self.handshake_buf.len() < 4 {
                break;
            }
            let len = u32::from_be_bytes([
                0,
                self.handshake_buf[1],
                self.handshake_buf[2],
                self.handshake_buf[3],
            ]) as usize;
            if self.handshake_buf.len() < 4 + len {
                break;
            }
            let msg: Vec<u8> = self.handshake_buf.drain(..4 + len).collect();
            match msg[0] {
                4 => {} // NewSessionTicket: no resumption support
                24 => {
                    let request_update = msg.get(4).copied().unwrap_or(0);
                    self.update_read_keys()?;
                    if request_update == 1 {
                        // Respond with our own KeyUpdate before switching keys.
                        self.write_record(22, &[24, 0, 0, 1, 0])?;
                        self.write_secret = expand_label(
                            self.hash,
                            &self.write_secret,
                            "traffic upd",
                            &[],
                            self.hash.len(),
                        );
                        self.write_keys = Some(RecordKeys::new(self.suite, &self.write_secret)?);
                    }
                }
                _ => {} // ignore other post-handshake messages
            }
        }
        Ok(())
    }

    /// Sends a close_notify alert and shuts the TCP connection down.
    pub fn shutdown(&mut self) {
        let _ = self.write_record(21, &[1, 0]);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        self.eof = true;
    }
}

fn message_hash_message(transcript_hash: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(4 + transcript_hash.len());
    msg.push(254);
    msg.extend_from_slice(&(transcript_hash.len() as u32).to_be_bytes()[1..]);
    msg.extend_from_slice(transcript_hash);
    msg
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.read_buf.is_empty() {
                let count = buf.len().min(self.read_buf.len());
                buf[..count].copy_from_slice(&self.read_buf[..count]);
                self.read_buf.drain(..count);
                return Ok(count);
            }
            if self.eof {
                return Ok(0);
            }
            let (content_type, payload) = self.read_record().map_err(net_to_io)?;
            match content_type {
                23 => self.read_buf = payload,
                22 => self.process_post_handshake(&payload).map_err(net_to_io)?,
                21 => {
                    let desc = payload.get(1).copied().unwrap_or(0);
                    if desc == 0 {
                        self.eof = true;
                        return Ok(0);
                    }
                    return Err(net_to_io(alert_error(&payload)));
                }
                20 => continue,
                _ => continue,
            }
        }
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let count = buf.len().min(16_384);
        self.write_record(23, &buf[..count]).map_err(net_to_io)?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cipher_suite_properties() {
        for suite in OFFERED_SUITES {
            assert_eq!(CipherSuite::from_u16(suite.id()), Some(suite));
            assert_eq!(
                suite.hash().len(),
                match suite {
                    CipherSuite::Aes256GcmSha384 => 48,
                    _ => 32,
                }
            );
        }
        assert_eq!(CipherSuite::from_u16(0x9999), None);
    }

    #[test]
    fn hkdf_expand_label_matches_rfc_vector() {
        // RFC 8448 §3 "simple 1-RTT Handshake" early secret -> derived.
        let early_secret: [u8; 32] =
            hex32("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a");
        let empty_hash = HashAlg::Sha256.digest(&[]);
        let derived = expand_label(HashAlg::Sha256, &early_secret, "derived", &empty_hash, 32);
        assert_eq!(
            hex_of(&derived),
            "6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba"
        );
    }

    #[test]
    fn nonce_xors_sequence() {
        let keys = RecordKeys {
            aead: AeadKey::Aes128([0; 16]),
            iv: [0xaa; 12],
            seq: 0x0102,
        };
        let nonce = keys.nonce();
        assert_eq!(nonce[..4], [0xaa; 4]);
        assert_eq!(nonce[10..], [0xaa ^ 0x01, 0xaa ^ 0x02]);
    }

    #[test]
    fn message_hash_encoding() {
        let hash = [7u8; 32];
        let msg = message_hash_message(&hash);
        assert_eq!(msg[0], 254);
        assert_eq!(&msg[1..4], &[0, 0, 32]);
        assert_eq!(&msg[4..], &hash);
    }

    #[test]
    fn aead_roundtrip() {
        for suite in OFFERED_SUITES {
            let key = vec![0x42; suite.key_len()];
            let aead = AeadKey::new(suite, &key).unwrap();
            let nonce = [9u8; 12];
            let sealed = aead.seal(&nonce, b"aad", b"hello tls");
            assert_eq!(aead.open(&nonce, b"aad", &sealed).unwrap(), b"hello tls");
            assert!(aead.open(&nonce, b"other", &sealed).is_err());
            let mut tampered = sealed;
            tampered[0] ^= 1;
            assert!(aead.open(&nonce, b"aad", &tampered).is_err());
        }
    }

    fn hex32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    fn hex_of(data: &[u8]) -> String {
        data.iter().map(|b| format!("{b:02x}")).collect()
    }
}
