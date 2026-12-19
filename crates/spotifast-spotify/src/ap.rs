//! Spotify Access Point (AP) protocol v0.
//!
//! Discovery resolves AP hosts via `apresolve.spotify.com`; the handshake is a
//! 768-bit Oakley Group 1 Diffie-Hellman exchange wrapped in protobuf messages,
//! after which every packet is framed by two independent Shannon ciphers (one
//! per direction) with a monotonic 32-bit nonce and a 4-byte MAC.

use std::fmt;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

use spotifast_codec::json::JsonValue;
use spotifast_codec::protobuf::{ProtoReader, ProtoValue, ProtoWriter};
use spotifast_crypto::bigint::BigUint;
use spotifast_crypto::rand::random_bytes;
use spotifast_crypto::sha1::hmac_sha1;
use spotifast_crypto::shannon::Shannon;
use spotifast_net::http::HttpClient;

use crate::SpotifyError;

/// Default AP port.
pub const AP_DEFAULT_PORT: u16 = 4070;
/// Access point discovery endpoint.
pub const APRESOLVE_URL: &str = "https://apresolve.spotify.com/?type=accesspoint";

/// Maximum accepted length of a single AP message (defensive bound).
const MAX_AP_MESSAGE: usize = 1 << 20;

/// AP command: Ping.
pub const OP_PING: u8 = 0x04;
/// AP command: RequestKey (audio key request).
pub const OP_REQUEST_KEY: u8 = 0x0c;
/// AP command: AesKey (audio key response).
pub const OP_AES_KEY: u8 = 0x0d;
/// AP command: AesKeyError.
pub const OP_AES_KEY_ERROR: u8 = 0x0e;
/// AP command: CountryCode.
pub const OP_COUNTRY_CODE: u8 = 0x1b;
/// AP command: Pong.
pub const OP_PONG: u8 = 0x49;
/// AP command: PongAck.
pub const OP_PONG_ACK: u8 = 0x4a;
/// AP command: Login.
pub const OP_LOGIN: u8 = 0xab;
/// AP command: APWelcome.
pub const OP_AP_WELCOME: u8 = 0xac;
/// AP command: AuthFailure.
pub const OP_AUTH_FAILURE: u8 = 0xad;

/// Client version string advertised in the AP handshake.
const CLIENT_VERSION: &str = "spotifast-0.1.0";

/// 768-bit MODP group from RFC 2409 (Oakley Group 1), generator 2.
const AP_DH_PRIME_HEX: &str = "\
FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74\
020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437\
4FE1356D6D51C245E485B576625E7EC6F44C42E9A63A3620FFFFFFFFFFFFFFFF";

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// A resolved Access Point host and port.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ApEndpoint {
    /// Hostname or IP address.
    pub host: String,
    /// TCP port (usually [`AP_DEFAULT_PORT`]).
    pub port: u16,
}

impl ApEndpoint {
    /// Creates an endpoint.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    /// Parses the `host:port` form returned by apresolve.
    pub fn parse(text: &str) -> Result<Self, SpotifyError> {
        let (host, port) = text
            .rsplit_once(':')
            .ok_or_else(|| SpotifyError::Protocol(format!("access point '{text}' has no port")))?;
        if host.is_empty() {
            return Err(SpotifyError::Protocol(format!(
                "access point '{text}' has an empty host"
            )));
        }
        let port: u16 = port.parse().map_err(|_| {
            SpotifyError::Protocol(format!("access point '{text}' has an invalid port"))
        })?;
        Ok(Self::new(host, port))
    }
}

impl fmt::Display for ApEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// Queries `apresolve.spotify.com` for usable access points.
pub fn resolve_access_points(http: &HttpClient) -> Result<Vec<ApEndpoint>, SpotifyError> {
    resolve_access_points_at(http, APRESOLVE_URL)
}

/// [`resolve_access_points`] against an explicit discovery URL.
pub fn resolve_access_points_at(
    http: &HttpClient,
    url: &str,
) -> Result<Vec<ApEndpoint>, SpotifyError> {
    let response = http.get(url, &[("Accept", "application/json")])?;
    if response.status != 200 {
        return Err(SpotifyError::Api {
            status: response.status,
            message: "apresolve did not return access points".into(),
        });
    }
    let text = response.text()?.to_string();
    parse_access_points_json(&text)
}

/// Parses `{"accesspoint":["host:4070", ...]}` into deduplicated endpoints.
pub fn parse_access_points_json(text: &str) -> Result<Vec<ApEndpoint>, SpotifyError> {
    let value = spotifast_codec::json::parse(text)?;
    let mut endpoints = Vec::new();
    if let Some(list) = value.get("accesspoint").and_then(JsonValue::as_array) {
        for item in list {
            let Some(text) = item.as_str() else { continue };
            if let Ok(endpoint) = ApEndpoint::parse(text) {
                if !endpoints.contains(&endpoint) {
                    endpoints.push(endpoint);
                }
            }
        }
    }
    if endpoints.is_empty() {
        return Err(SpotifyError::Protocol(
            "apresolve returned no usable access points".into(),
        ));
    }
    Ok(endpoints)
}

// ---------------------------------------------------------------------------
// Spotify IDs (base62 <-> 128-bit GID)
// ---------------------------------------------------------------------------

const BASE62_ALPHABET: &[u8; 62] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// Decodes a 22 character Spotify ID into its 16-byte global ID.
pub fn spotify_base62_to_gid(id: &str) -> Result<[u8; 16], SpotifyError> {
    if id.len() != 22 {
        return Err(SpotifyError::Protocol(format!(
            "spotify id must be 22 characters, got {}",
            id.len()
        )));
    }
    let mut value: u128 = 0;
    for byte in id.bytes() {
        let digit = BASE62_ALPHABET
            .iter()
            .position(|&candidate| candidate == byte)
            .ok_or_else(|| {
                SpotifyError::Protocol(format!("invalid base62 character '{}'", char::from(byte)))
            })? as u128;
        value = value
            .checked_mul(62)
            .and_then(|shifted| shifted.checked_add(digit))
            .ok_or_else(|| SpotifyError::Protocol("spotify id overflows 128 bits".into()))?;
    }
    Ok(value.to_be_bytes())
}

/// Encodes a 16-byte global ID as a 22 character Spotify ID.
pub fn gid_to_base62(gid: &[u8; 16]) -> String {
    let mut value = u128::from_be_bytes(*gid);
    let mut out = [b'0'; 22];
    for slot in out.iter_mut().rev() {
        *slot = BASE62_ALPHABET[(value % 62) as usize];
        value /= 62;
    }
    String::from_utf8(out.to_vec()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Protobuf helpers
// ---------------------------------------------------------------------------

fn field_bytes(data: &[u8], number: u32) -> Option<&[u8]> {
    let mut reader = ProtoReader::new(data);
    while let Ok(Some(field)) = reader.next_field() {
        if field.number == number {
            if let ProtoValue::Bytes(bytes) = field.value {
                return Some(bytes);
            }
        }
    }
    None
}

fn field_varint(data: &[u8], number: u32) -> Option<u64> {
    let mut reader = ProtoReader::new(data);
    while let Ok(Some(field)) = reader.next_field() {
        if field.number == number {
            if let ProtoValue::Varint(value) = field.value {
                return Some(value);
            }
        }
    }
    None
}

fn nested_bytes<'a>(data: &'a [u8], path: &[u32]) -> Option<&'a [u8]> {
    let mut current = data;
    for &number in path {
        current = field_bytes(current, number)?;
    }
    Some(current)
}

fn hex_decode(input: &str) -> Vec<u8> {
    input
        .as_bytes()
        .chunks(2)
        .filter(|pair| pair.len() == 2)
        .map(|pair| {
            let hi = char::from(pair[0]).to_digit(16).unwrap_or(0);
            let lo = char::from(pair[1]).to_digit(16).unwrap_or(0);
            ((hi << 4) | lo) as u8
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Diffie-Hellman
// ---------------------------------------------------------------------------

fn dh_prime() -> BigUint {
    BigUint::from_bytes_be(&hex_decode(AP_DH_PRIME_HEX))
}

fn random_dh_secret() -> Result<BigUint, SpotifyError> {
    loop {
        let bytes = random_bytes::<96>()?;
        let value = BigUint::from_bytes_be(&bytes);
        // Reject degenerate exponents (0, 1, tiny values).
        if value.bit_len() >= 512 {
            return Ok(value);
        }
    }
}

fn dh_public(secret: &BigUint) -> [u8; 96] {
    let bytes = BigUint::from_u64(2)
        .modpow(secret, &dh_prime())
        .to_bytes_be_padded(96);
    let mut out = [0u8; 96];
    out.copy_from_slice(&bytes);
    out
}

fn dh_shared(peer_public: &[u8], secret: &BigUint) -> [u8; 96] {
    let bytes = BigUint::from_bytes_be(peer_public)
        .modpow(secret, &dh_prime())
        .to_bytes_be_padded(96);
    let mut out = [0u8; 96];
    out.copy_from_slice(&bytes);
    out
}

// ---------------------------------------------------------------------------
// Handshake messages
// ---------------------------------------------------------------------------

fn build_build_info() -> Vec<u8> {
    let mut writer = ProtoWriter::new();
    writer.write_varint(1, 0); // product: client
    writer.write_varint(2, 0); // brand
    writer.write_varint(3, 5); // platform: linux
    writer.write_string(4, CLIENT_VERSION);
    writer.into_bytes()
}

/// ClientHello protobuf body.
fn build_client_hello(client_public: &[u8; 96], client_nonce: &[u8; 16]) -> Vec<u8> {
    let mut diffie_hellman = ProtoWriter::new();
    diffie_hellman.write_bytes(1, client_public);
    diffie_hellman.write_varint(2, 1); // server_keys_known

    let mut login_crypto_hello = ProtoWriter::new();
    login_crypto_hello.write_bytes(1, &diffie_hellman.into_bytes());

    let mut hello = ProtoWriter::new();
    hello.write_bytes(10, &build_build_info());
    hello.write_varint(20, 0); // fingerprint: SHA1
    hello.write_varint(30, 0); // cryptosuite: Shannon
    hello.write_bytes(50, &login_crypto_hello.into_bytes());
    hello.write_bytes(60, client_nonce);
    hello.write_bytes(70, &[0u8; 100]); // padding
    hello.write_bytes(80, &[]); // feature_set (empty message)
    hello.into_bytes()
}

#[derive(Debug)]
struct ApChallengeResponse {
    server_public: [u8; 96],
    server_nonce: Vec<u8>,
}

fn parse_ap_response(body: &[u8]) -> Result<ApChallengeResponse, SpotifyError> {
    if let Some(failure) = field_bytes(body, 30) {
        return Err(SpotifyError::Auth(format_auth_failure(failure)));
    }
    let challenge = field_bytes(body, 10).ok_or_else(|| {
        SpotifyError::Protocol("APResponseMessage is missing the challenge".into())
    })?;
    let diffie_hellman = nested_bytes(challenge, &[10, 10]).ok_or_else(|| {
        SpotifyError::Protocol("APChallenge is missing the Diffie-Hellman challenge".into())
    })?;
    let server_public_bytes = field_bytes(diffie_hellman, 1)
        .ok_or_else(|| SpotifyError::Protocol("challenge is missing gs".into()))?;
    let server_public: [u8; 96] = server_public_bytes.try_into().map_err(|_| {
        SpotifyError::Protocol(format!(
            "gs has unexpected length {} (expected 96)",
            server_public_bytes.len()
        ))
    })?;
    let server_nonce = field_bytes(challenge, 50).unwrap_or_default().to_vec();
    Ok(ApChallengeResponse {
        server_public,
        server_nonce,
    })
}

fn format_auth_failure(data: &[u8]) -> String {
    let code = field_varint(data, 1).unwrap_or(0);
    let hostname = field_bytes(data, 2)
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .unwrap_or_default();
    if hostname.is_empty() {
        format!("AP login failed (error code {code})")
    } else {
        format!("AP login failed (error code {code}, hostname {hostname})")
    }
}

/// ClientResponsePlaintext protobuf body: the challenge HMAC nested at
/// `10 -> 1 -> 1` plus an empty crypto response at field 30.
fn build_client_response(challenge_hmac: &[u8; 20]) -> Vec<u8> {
    let mut diffie_hellman = ProtoWriter::new();
    diffie_hellman.write_bytes(1, challenge_hmac);

    let mut login_crypto_response = ProtoWriter::new();
    login_crypto_response.write_bytes(1, &diffie_hellman.into_bytes());

    let mut plaintext = ProtoWriter::new();
    plaintext.write_bytes(10, &login_crypto_response.into_bytes());
    plaintext.write_bytes(30, &[]);
    plaintext.into_bytes()
}

struct HandshakeKeys {
    challenge_hmac: [u8; 20],
    send_key: [u8; 32],
    recv_key: [u8; 32],
}

/// Derives the challenge HMAC and the two directional Shannon keys:
/// `block_i = HMAC-SHA1(shared, accumulator || i)` for `i in 1..=5`,
/// `hmac = HMAC-SHA1(blocks[0..20], accumulator)`, `send = blocks[20..52]`,
/// `recv = blocks[52..84]`.
fn derive_handshake_keys(shared_secret: &[u8; 96], accumulator: &[u8]) -> HandshakeKeys {
    let mut blocks = Vec::with_capacity(100);
    for round in 1u8..=5 {
        let mut message = Vec::with_capacity(accumulator.len() + 1);
        message.extend_from_slice(accumulator);
        message.push(round);
        blocks.extend_from_slice(&hmac_sha1(shared_secret, &message));
    }
    let challenge_hmac = hmac_sha1(&blocks[0..20], accumulator);
    let mut send_key = [0u8; 32];
    send_key.copy_from_slice(&blocks[20..52]);
    let mut recv_key = [0u8; 32];
    recv_key.copy_from_slice(&blocks[52..84]);
    HandshakeKeys {
        challenge_hmac,
        send_key,
        recv_key,
    }
}

// ---------------------------------------------------------------------------
// Shannon packet framing
// ---------------------------------------------------------------------------

/// Encrypts/decrypts AP packets with two independent Shannon contexts.
struct PacketCipher {
    send: Shannon,
    recv: Shannon,
    send_nonce: u32,
    recv_nonce: u32,
}

impl PacketCipher {
    fn send(
        &mut self,
        stream: &mut TcpStream,
        cmd: u8,
        payload: &[u8],
    ) -> Result<(), SpotifyError> {
        let len = u16::try_from(payload.len())
            .map_err(|_| SpotifyError::Protocol("AP packet exceeds 64 KiB".into()))?;
        let mut frame = Vec::with_capacity(3 + payload.len());
        frame.push(cmd);
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(payload);
        self.send.nonce(self.send_nonce);
        self.send.encrypt(&mut frame);
        let mut mac = [0u8; 4];
        self.send.finish(&mut mac);
        frame.extend_from_slice(&mac);
        stream.write_all(&frame)?;
        stream.flush()?;
        self.send_nonce = self.send_nonce.wrapping_add(1);
        Ok(())
    }

    fn recv(&mut self, stream: &mut TcpStream) -> Result<(u8, Vec<u8>), SpotifyError> {
        let mut header = [0u8; 3];
        stream.read_exact(&mut header)?;
        self.recv.nonce(self.recv_nonce);
        self.recv.decrypt(&mut header);
        let cmd = header[0];
        let len = usize::from(u16::from_be_bytes([header[1], header[2]]));
        let mut body = vec![0u8; len + 4];
        stream.read_exact(&mut body)?;
        let (payload, mac) = body.split_at_mut(len);
        self.recv.decrypt(payload);
        if !self.recv.check_mac(mac) {
            return Err(SpotifyError::Protocol("Shannon MAC mismatch".into()));
        }
        self.recv_nonce = self.recv_nonce.wrapping_add(1);
        Ok((cmd, payload.to_vec()))
    }
}

// ---------------------------------------------------------------------------
// AP welcome / auth failure
// ---------------------------------------------------------------------------

/// The server's `APWelcome` response after a successful login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApWelcome {
    /// Canonical account name chosen by Spotify.
    pub canonical_username: String,
    /// Account type enum (premium, free, ...).
    pub account_type: i32,
    /// Reusable credentials blob (opaque).
    pub credentials: Vec<u8>,
    /// Preferred locale advertised by the server.
    pub preferred_locale: String,
    /// Raw protobuf payload, kept for forward compatibility.
    pub raw: Vec<u8>,
}

impl ApWelcome {
    /// Decodes an `APWelcome` protobuf payload.
    pub fn from_protobuf(data: &[u8]) -> Result<Self, SpotifyError> {
        let canonical_username = field_bytes(data, 1)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .ok_or_else(|| {
                SpotifyError::Protocol("APWelcome is missing canonical_username".into())
            })?;
        Ok(Self {
            canonical_username,
            account_type: field_varint(data, 2).unwrap_or(0) as i32,
            credentials: field_bytes(data, 3).unwrap_or_default().to_vec(),
            preferred_locale: field_bytes(data, 5)
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default(),
            raw: data.to_vec(),
        })
    }

    /// Encodes this welcome message (used by the loopback test server).
    pub fn to_protobuf(&self) -> Vec<u8> {
        let mut writer = ProtoWriter::new();
        writer.write_string(1, &self.canonical_username);
        writer.write_varint(2, self.account_type as u64);
        if !self.credentials.is_empty() {
            writer.write_bytes(3, &self.credentials);
        }
        if !self.preferred_locale.is_empty() {
            writer.write_string(5, &self.preferred_locale);
        }
        writer.into_bytes()
    }
}

// ---------------------------------------------------------------------------
// ApSession
// ---------------------------------------------------------------------------

/// An authenticated (or authenticatable) Access Point connection.
pub struct ApSession {
    stream: TcpStream,
    cipher: PacketCipher,
    endpoint: ApEndpoint,
    server_nonce: Vec<u8>,
    country_code: Option<String>,
    key_seq: u32,
}

impl ApSession {
    /// Connects to `endpoint` and performs the full v0 handshake.
    pub fn connect(endpoint: &ApEndpoint) -> Result<Self, SpotifyError> {
        let stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))?;
        Self::connect_stream(stream)
    }

    /// Connects to `host:port`.
    pub fn connect_to(host: &str, port: u16) -> Result<Self, SpotifyError> {
        Self::connect(&ApEndpoint::new(host, port))
    }

    /// Performs the handshake over an established TCP stream.
    pub fn connect_stream(mut stream: TcpStream) -> Result<Self, SpotifyError> {
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        stream.set_write_timeout(Some(Duration::from_secs(15)))?;
        stream.set_nodelay(true)?;

        let secret = random_dh_secret()?;
        let client_public = dh_public(&secret);
        let client_nonce = random_bytes::<16>()?;

        let hello_body = build_client_hello(&client_public, &client_nonce);
        let mut hello_wire = Vec::with_capacity(6 + hello_body.len());
        hello_wire.extend_from_slice(&[0x00, 0x04]);
        hello_wire.extend_from_slice(&((6 + hello_body.len()) as u32).to_be_bytes());
        hello_wire.extend_from_slice(&hello_body);
        stream.write_all(&hello_wire)?;
        stream.flush()?;

        let mut length_bytes = [0u8; 4];
        stream.read_exact(&mut length_bytes)?;
        let length = u32::from_be_bytes(length_bytes) as usize;
        if !(4..=MAX_AP_MESSAGE).contains(&length) {
            return Err(SpotifyError::Protocol(format!(
                "APResponse length {length} is out of bounds"
            )));
        }
        let mut response_body = vec![0u8; length - 4];
        stream.read_exact(&mut response_body)?;
        let mut response_wire = Vec::with_capacity(length);
        response_wire.extend_from_slice(&length_bytes);
        response_wire.extend_from_slice(&response_body);

        let challenge = parse_ap_response(&response_body)?;
        let shared_secret = dh_shared(&challenge.server_public, &secret);

        let mut accumulator = hello_wire;
        accumulator.extend_from_slice(&response_wire);
        let keys = derive_handshake_keys(&shared_secret, &accumulator);

        let response_body = build_client_response(&keys.challenge_hmac);
        let mut response_wire = Vec::with_capacity(4 + response_body.len());
        response_wire.extend_from_slice(&((4 + response_body.len()) as u32).to_be_bytes());
        response_wire.extend_from_slice(&response_body);
        stream.write_all(&response_wire)?;
        stream.flush()?;

        let endpoint = stream
            .peer_addr()
            .map(|addr| ApEndpoint::new(addr.ip().to_string(), addr.port()))
            .unwrap_or_else(|_| ApEndpoint::new("unknown", 0));
        Ok(Self {
            stream,
            cipher: PacketCipher {
                send: Shannon::new(&keys.send_key),
                recv: Shannon::new(&keys.recv_key),
                send_nonce: 0,
                recv_nonce: 0,
            },
            endpoint,
            server_nonce: challenge.server_nonce,
            country_code: None,
            key_seq: 0,
        })
    }

    /// Endpoint this session is connected to.
    pub fn endpoint(&self) -> &ApEndpoint {
        &self.endpoint
    }

    /// Server nonce received during the handshake.
    pub fn server_nonce(&self) -> &[u8] {
        &self.server_nonce
    }

    /// Country code announced by the server, if any.
    pub fn country_code(&self) -> Option<&str> {
        self.country_code.as_deref()
    }

    /// Sends one Shannon-framed packet.
    pub fn send_packet(&mut self, cmd: u8, payload: &[u8]) -> Result<(), SpotifyError> {
        self.cipher.send(&mut self.stream, cmd, payload)
    }

    /// Receives one Shannon-framed packet.
    pub fn recv_packet(&mut self) -> Result<(u8, Vec<u8>), SpotifyError> {
        self.cipher.recv(&mut self.stream)
    }

    /// Receives packets until something other than Ping/CountryCode arrives,
    /// answering Pings with Pongs and remembering the country code.
    pub fn recv_packet_handling_ping(&mut self) -> Result<(u8, Vec<u8>), SpotifyError> {
        loop {
            let (cmd, payload) = self.recv_packet()?;
            match cmd {
                OP_PING => self.send_packet(OP_PONG, &payload)?,
                OP_COUNTRY_CODE => {
                    self.country_code = Some(String::from_utf8_lossy(&payload).into_owned());
                }
                OP_PONG_ACK => {}
                _ => return Ok((cmd, payload)),
            }
        }
    }

    /// Logs in with a Spotify access token and waits for `APWelcome`.
    pub fn authenticate_token(
        &mut self,
        username: &str,
        access_token: &str,
    ) -> Result<ApWelcome, SpotifyError> {
        let mut auth_data = Vec::with_capacity(username.len() + 1 + access_token.len());
        auth_data.extend_from_slice(username.as_bytes());
        auth_data.push(0);
        auth_data.extend_from_slice(access_token.as_bytes());

        let mut login = ProtoWriter::new();
        login.write_string(10, username);
        login.write_bytes(20, &auth_data);
        login.write_string(40, "AUTHENTICATION_SPOTIFY_TOKEN");
        login.write_string(50, CLIENT_VERSION);
        self.send_packet(OP_LOGIN, &login.into_bytes())?;

        let (cmd, payload) = self.recv_packet_handling_ping()?;
        match cmd {
            OP_AP_WELCOME => ApWelcome::from_protobuf(&payload),
            OP_AUTH_FAILURE => Err(SpotifyError::Auth(format_auth_failure(&payload))),
            other => Err(SpotifyError::Protocol(format!(
                "unexpected packet 0x{other:02x} during login"
            ))),
        }
    }

    /// Requests the AES-128 key for one audio file.
    pub fn request_audio_key(
        &mut self,
        track_gid: [u8; 16],
        file_id: [u8; 20],
    ) -> Result<[u8; 16], SpotifyError> {
        let seq = self.key_seq;
        self.key_seq = self.key_seq.wrapping_add(1);

        let mut payload = Vec::with_capacity(42);
        payload.extend_from_slice(&file_id);
        payload.extend_from_slice(&track_gid);
        payload.extend_from_slice(&seq.to_be_bytes());
        payload.extend_from_slice(&[0x00, 0x00]);
        self.send_packet(OP_REQUEST_KEY, &payload)?;

        loop {
            let (cmd, data) = self.recv_packet_handling_ping()?;
            match cmd {
                OP_AES_KEY => {
                    if data.len() < 20 {
                        return Err(SpotifyError::Protocol(format!(
                            "AesKey payload too short: {} bytes",
                            data.len()
                        )));
                    }
                    let received_seq = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                    if received_seq != seq {
                        continue; // stale response for an earlier request
                    }
                    let mut key = [0u8; 16];
                    key.copy_from_slice(&data[4..20]);
                    return Ok(key);
                }
                OP_AES_KEY_ERROR => {
                    let code = field_varint(&data[4.min(data.len())..], 1).unwrap_or(0);
                    return Err(SpotifyError::Auth(format!(
                        "audio key request failed (error code {code})"
                    )));
                }
                other => {
                    return Err(SpotifyError::Protocol(format!(
                        "unexpected packet 0x{other:02x} while waiting for the audio key"
                    )))
                }
            }
        }
    }

    /// Closes the TCP connection.
    pub fn close(self) -> std::io::Result<()> {
        self.stream.shutdown(Shutdown::Both)
    }
}

impl fmt::Debug for ApSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApSession")
            .field("endpoint", &self.endpoint)
            .field("country_code", &self.country_code)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn base62_gid_roundtrip() {
        let ids = [
            "4uLU6hMCjMI75M1A2tKUQC",
            "0aaaaaaaaaaaaaaaaaaaaa",
            "0000000000000000000000",
            "0zzzzzzzzzzzzzzzzzzzzz",
        ];
        for id in ids {
            let gid = spotify_base62_to_gid(id).unwrap();
            assert_eq!(gid_to_base62(&gid), id, "roundtrip failed for {id}");
        }
    }

    #[test]
    fn base62_matches_known_encoding() {
        // gid = 0x000...001 encodes as 21 zeros followed by '1'.
        let mut gid = [0u8; 16];
        gid[15] = 1;
        assert_eq!(gid_to_base62(&gid), "0000000000000000000001");
        // 62 -> '10'.
        gid[15] = 62;
        assert_eq!(gid_to_base62(&gid), "0000000000000000000010");
    }

    #[test]
    fn base62_rejects_bad_input() {
        assert!(spotify_base62_to_gid("short").is_err());
        assert!(spotify_base62_to_gid("!!!!!!!!!!!!!!!!!!!!!!").is_err());
        // 62^22 does not fit into 128 bits.
        assert!(spotify_base62_to_gid("zzzzzzzzzzzzzzzzzzzzzz").is_err());
    }

    #[test]
    fn client_hello_framing_and_fields() {
        let public = [0x11u8; 96];
        let nonce = [0x22u8; 16];
        let body = build_client_hello(&public, &nonce);
        assert_eq!(nested_bytes(&body, &[50, 1, 1]), Some(&public[..]));
        assert!(nested_bytes(&body, &[50, 1, 2]).is_none());
        assert_eq!(field_varint(&body, 20), Some(0));
        assert_eq!(field_varint(&body, 30), Some(0));
        assert_eq!(field_bytes(&body, 60), Some(&nonce[..]));
        assert_eq!(field_bytes(&body, 70).map(|p| p.len()), Some(100));
        assert!(field_bytes(&body, 10).is_some());
        assert!(field_bytes(&body, 80).is_some());

        let mut wire = Vec::new();
        wire.extend_from_slice(&[0x00, 0x04]);
        wire.extend_from_slice(&((6 + body.len()) as u32).to_be_bytes());
        wire.extend_from_slice(&body);
        assert_eq!(&wire[..2], &[0x00, 0x04]);
        assert_eq!(
            u32::from_be_bytes(wire[2..6].try_into().unwrap()) as usize,
            wire.len()
        );
    }

    #[test]
    fn client_response_nesting_is_exact() {
        let hmac = [0xaau8; 20];
        let body = build_client_response(&hmac);
        let expected: Vec<u8> = {
            let mut v = vec![0x52, 0x18]; // field 10 (key 82), 24-byte message
            v.extend_from_slice(&[0x0a, 0x16]); // field 1, 22-byte message
            v.extend_from_slice(&[0x0a, 0x14]); // field 1, 20-byte hmac
            v.extend_from_slice(&hmac);
            v.extend_from_slice(&[0xf2, 0x01, 0x00]); // field 30, empty message
            v
        };
        assert_eq!(body, expected);
        assert_eq!(nested_bytes(&body, &[10, 1, 1]), Some(&hmac[..]));
    }

    #[test]
    fn handshake_key_derivation_splits_blocks_correctly() {
        let shared = [0x37u8; 96];
        let accumulator = b"clienthello||apresponse";
        let keys = derive_handshake_keys(&shared, accumulator);

        let mut blocks = Vec::new();
        for round in 1u8..=5 {
            let mut message = accumulator.to_vec();
            message.push(round);
            blocks.extend_from_slice(&hmac_sha1(&shared, &message));
        }
        assert_eq!(keys.challenge_hmac, hmac_sha1(&blocks[0..20], accumulator));
        assert_eq!(&keys.send_key[..], &blocks[20..52]);
        assert_eq!(&keys.recv_key[..], &blocks[52..84]);
        assert_ne!(keys.send_key, keys.recv_key);
    }

    #[test]
    fn ap_response_parsing_handles_welcome_and_failure() {
        let gs = [0x33u8; 96];
        let mut dh = ProtoWriter::new();
        dh.write_bytes(1, &gs);
        dh.write_varint(2, 3);
        dh.write_bytes(3, &[9u8; 64]);
        let mut crypto = ProtoWriter::new();
        crypto.write_bytes(10, &dh.into_bytes());
        let mut challenge = ProtoWriter::new();
        challenge.write_bytes(10, &crypto.into_bytes());
        challenge.write_bytes(50, &[0x44u8; 16]);
        let mut response = ProtoWriter::new();
        response.write_bytes(10, &challenge.into_bytes());
        let parsed = parse_ap_response(&response.into_bytes()).unwrap();
        assert_eq!(parsed.server_public, gs);
        assert_eq!(parsed.server_nonce, vec![0x44u8; 16]);

        let mut failure = ProtoWriter::new();
        failure.write_varint(1, 7);
        failure.write_string(2, "ap.example");
        let mut response = ProtoWriter::new();
        response.write_bytes(30, &failure.into_bytes());
        let err = parse_ap_response(&response.into_bytes()).unwrap_err();
        assert!(err.to_string().contains("error code 7"));
        assert!(err.to_string().contains("ap.example"));
    }

    #[test]
    fn backend_prime_is_the_rfc2409_group() {
        let prime = dh_prime();
        assert_eq!(prime.bit_len(), 768);
        assert_eq!(prime.to_bytes_be_padded(96).len(), 96);
        // Generator 2 must produce a non-trivial 96-byte public value.
        let public = dh_public(&BigUint::from_u64(0x1234_5678));
        assert_eq!(public.len(), 96);
        assert_ne!(public, [0u8; 96]);
        // Shared secret agrees from both sides.
        let a = BigUint::from_u64(123_456_789);
        let b = BigUint::from_u64(987_654_321);
        let pub_a = dh_public(&a);
        let pub_b = dh_public(&b);
        assert_eq!(dh_shared(&pub_b, &a), dh_shared(&pub_a, &b));
    }

    #[test]
    fn access_point_json_parsing() {
        let json = r#"{"accesspoint":["ap1.spotify.com:4070","ap2.spotify.com:80","ap1.spotify.com:4070","bad"]}"#;
        let endpoints = parse_access_points_json(json).unwrap();
        assert_eq!(
            endpoints,
            vec![
                ApEndpoint::new("ap1.spotify.com", 4070),
                ApEndpoint::new("ap2.spotify.com", 80),
            ]
        );
        assert!(parse_access_points_json(r#"{"accesspoint":[]}"#).is_err());
        assert!(parse_access_points_json("not json").is_err());
    }

    #[test]
    fn live_resolve_access_points() {
        // Real query against apresolve.spotify.com; skipped when the sandbox
        // has no network so the suite stays hermetic offline.
        let http = HttpClient::new();
        match resolve_access_points(&http) {
            Ok(endpoints) => {
                assert!(!endpoints.is_empty());
                assert!(endpoints.iter().all(|e| !e.host.is_empty() && e.port > 0));
            }
            Err(err) => eprintln!("skipping live apresolve test (network unavailable): {err}"),
        }
    }

    // -- loopback AP server --------------------------------------------------

    struct MockApReport {
        pong_payload: Vec<u8>,
    }

    fn spawn_mock_ap_server() -> (ApEndpoint, thread::JoinHandle<MockApReport>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();

            // ClientHello
            let mut prefix = [0u8; 6];
            stream.read_exact(&mut prefix).unwrap();
            assert_eq!(&prefix[..2], &[0x00, 0x04]);
            let declared = u32::from_be_bytes(prefix[2..6].try_into().unwrap()) as usize;
            let mut hello_body = vec![0u8; declared - 6];
            stream.read_exact(&mut hello_body).unwrap();
            let mut hello_wire = prefix.to_vec();
            hello_wire.extend_from_slice(&hello_body);
            let client_public = nested_bytes(&hello_body, &[50, 1, 1]).unwrap().to_vec();
            assert_eq!(client_public.len(), 96);

            // Server DH (fixed exponent keeps the test deterministic).
            let prime = dh_prime();
            let server_secret = BigUint::from_bytes_be(&[0x5au8; 96]);
            let server_public = BigUint::from_u64(2)
                .modpow(&server_secret, &prime)
                .to_bytes_be_padded(96);
            let shared_vec = BigUint::from_bytes_be(&client_public)
                .modpow(&server_secret, &prime)
                .to_bytes_be_padded(96);
            let mut shared = [0u8; 96];
            shared.copy_from_slice(&shared_vec);

            // APResponseMessage
            let server_nonce = [0x42u8; 16];
            let mut dh = ProtoWriter::new();
            dh.write_bytes(1, &server_public);
            dh.write_varint(2, 0);
            dh.write_bytes(3, &[0x99u8; 64]);
            let mut crypto_challenge = ProtoWriter::new();
            crypto_challenge.write_bytes(10, &dh.into_bytes());
            let mut challenge = ProtoWriter::new();
            challenge.write_bytes(10, &crypto_challenge.into_bytes());
            challenge.write_bytes(50, &server_nonce);
            let mut response = ProtoWriter::new();
            response.write_bytes(10, &challenge.into_bytes());
            let response_body = response.into_bytes();
            let length = (4 + response_body.len()) as u32;
            stream.write_all(&length.to_be_bytes()).unwrap();
            stream.write_all(&response_body).unwrap();
            let mut response_wire = length.to_be_bytes().to_vec();
            response_wire.extend_from_slice(&response_body);

            // Keys
            let mut accumulator = hello_wire;
            accumulator.extend_from_slice(&response_wire);
            let keys = derive_handshake_keys(&shared, &accumulator);

            // ClientResponsePlaintext
            let mut length_bytes = [0u8; 4];
            stream.read_exact(&mut length_bytes).unwrap();
            let length = u32::from_be_bytes(length_bytes) as usize;
            let mut client_response = vec![0u8; length - 4];
            stream.read_exact(&mut client_response).unwrap();
            let hmac = nested_bytes(&client_response, &[10, 1, 1]).unwrap();
            assert_eq!(hmac, &keys.challenge_hmac);

            // Server perspective: we send with the client's recv key.
            let mut cipher = PacketCipher {
                send: Shannon::new(&keys.recv_key),
                recv: Shannon::new(&keys.send_key),
                send_nonce: 0,
                recv_nonce: 0,
            };

            let (cmd, _) = cipher.recv(&mut stream).unwrap();
            assert_eq!(cmd, OP_LOGIN);
            let welcome = ApWelcome {
                canonical_username: "mock-user".into(),
                account_type: 1,
                credentials: vec![1, 2, 3],
                preferred_locale: "en".into(),
                raw: Vec::new(),
            };
            cipher.send(&mut stream, OP_COUNTRY_CODE, b"DE").unwrap();
            cipher
                .send(&mut stream, OP_AP_WELCOME, &welcome.to_protobuf())
                .unwrap();

            let (cmd, request) = cipher.recv(&mut stream).unwrap();
            assert_eq!(cmd, OP_REQUEST_KEY);
            assert_eq!(request.len(), 42);
            assert_eq!(&request[36..40], &0u32.to_be_bytes());
            cipher.send(&mut stream, OP_PING, b"pi").unwrap();
            let mut aes_key = Vec::new();
            aes_key.extend_from_slice(&0u32.to_be_bytes());
            aes_key.extend_from_slice(&[0x5au8; 16]);
            cipher.send(&mut stream, OP_AES_KEY, &aes_key).unwrap();

            let (cmd, pong) = cipher.recv(&mut stream).unwrap();
            assert_eq!(cmd, OP_PONG);
            MockApReport { pong_payload: pong }
        });
        (ApEndpoint::new("127.0.0.1", address.port()), handle)
    }

    #[test]
    fn loopback_handshake_login_and_audio_key() {
        let (endpoint, server) = spawn_mock_ap_server();
        let mut session = ApSession::connect(&endpoint).unwrap();
        assert_eq!(session.server_nonce(), &[0x42u8; 16]);
        let welcome = session
            .authenticate_token("mock-user", "token-123")
            .unwrap();
        assert_eq!(welcome.canonical_username, "mock-user");
        assert_eq!(welcome.account_type, 1);
        assert_eq!(welcome.credentials, vec![1, 2, 3]);
        assert_eq!(session.country_code(), Some("DE"));
        let key = session
            .request_audio_key([0x11u8; 16], [0x22u8; 20])
            .unwrap();
        assert_eq!(key, [0x5au8; 16]);
        let report = server.join().unwrap();
        assert_eq!(report.pong_payload, b"pi");
        session.close().unwrap();
    }

    #[test]
    fn shannon_packet_nonces_are_monotonic_and_mac_checked() {
        // Two Shannon contexts with the same key stay in sync packet by packet.
        let key = [0x24u8; 32];
        let mut sender = Shannon::new(&key);
        let mut receiver = Shannon::new(&key);
        let plaintext = [0xabu8, 0x00, 0x04, 1, 2, 3, 4];
        for nonce in 0..3u32 {
            let mut frame = plaintext.to_vec();
            sender.nonce(nonce);
            sender.encrypt(&mut frame);
            let mut mac = [0u8; 4];
            sender.finish(&mut mac);

            receiver.nonce(nonce);
            receiver.decrypt(&mut frame);
            assert_eq!(frame, plaintext);
            assert!(receiver.check_mac(&mac));

            // Tampered ciphertext replayed under the same MAC must be rejected.
            let mut tampered = plaintext.to_vec();
            let mut shannon = Shannon::new(&key);
            shannon.nonce(nonce);
            shannon.encrypt(&mut tampered);
            tampered[0] ^= 0x01;
            let mut replay = Shannon::new(&key);
            replay.nonce(nonce);
            replay.decrypt(&mut tampered);
            assert!(!replay.check_mac(&mac));
        }
    }
}
