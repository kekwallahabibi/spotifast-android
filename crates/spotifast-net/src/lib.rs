//! Pure-Rust networking stack for Spotifast.
//!
//! - [`asn1`]: minimal DER parser used by the X.509 and TLS layers
//! - [`x509`]: certificate parsing, trust stores and chain verification
//! - [`tls13`]: RFC 8446 TLS 1.3 client (AES-GCM and ChaCha20-Poly1305)
//! - [`url`]: URL parsing plus percent/form encoding
//! - [`http`]: HTTP/1.1 client with a persistent keep-alive connection pool
//! - [`oauth_server`]: loopback redirect server for the OAuth PKCE flow
//!
//! Zero external crates, 100% safe Rust.

#![forbid(unsafe_code)]

pub mod asn1;
pub mod http;
pub mod oauth_server;
pub mod tls13;
pub mod url;
pub mod x509;

use std::fmt;
use std::io;

/// Errors produced by the networking stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    /// Underlying socket or file-system I/O failure.
    Io(String),
    /// TLS protocol failure (bad record, unsupported parameter, alert, ...).
    Tls(String),
    /// Certificate or hostname verification failure.
    CertVerify(String),
    /// Malformed or failed HTTP exchange.
    Http(String),
    /// Malformed URL or percent-encoding.
    Url(String),
    /// An operation exceeded its deadline.
    Timeout,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::Io(msg) => write!(f, "io error: {msg}"),
            NetError::Tls(msg) => write!(f, "tls error: {msg}"),
            NetError::CertVerify(msg) => write!(f, "certificate verification failed: {msg}"),
            NetError::Http(msg) => write!(f, "http error: {msg}"),
            NetError::Url(msg) => write!(f, "url error: {msg}"),
            NetError::Timeout => write!(f, "operation timed out"),
        }
    }
}

impl std::error::Error for NetError {}

impl From<io::Error> for NetError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => NetError::Timeout,
            _ => NetError::Io(err.to_string()),
        }
    }
}

impl From<spotifast_codec::CodecError> for NetError {
    fn from(err: spotifast_codec::CodecError) -> Self {
        NetError::Http(format!("content decoding failed: {err}"))
    }
}

impl From<spotifast_crypto::CryptoError> for NetError {
    fn from(err: spotifast_crypto::CryptoError) -> Self {
        NetError::Tls(format!("crypto failure: {err}"))
    }
}
