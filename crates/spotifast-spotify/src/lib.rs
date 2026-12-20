#![forbid(unsafe_code)]
//! Spotify client for Spotifast: OAuth 2.0 PKCE, the Access Point protocol,
//! CDN audio delivery and the Web API.
//!
//! Everything is implemented in 100% safe Rust on top of the workspace crates:
//! `spotifast-crypto` (Shannon, SHA-1, AES-CTR, bigint DH), `spotifast-codec`
//! (protobuf/JSON), `spotifast-net` (HTTP/TLS) and `spotifast-store` (tiered
//! cache, data model, demo content).

pub mod ap;
pub mod auth;
pub mod cdn;
pub mod client;
pub mod web_api;

#[cfg(test)]
mod test_support;

use std::fmt;

use spotifast_codec::CodecError;
use spotifast_crypto::CryptoError;
use spotifast_net::NetError;

pub use ap::{
    gid_to_base62, resolve_access_points, spotify_base62_to_gid, ApEndpoint, ApSession, ApWelcome,
};
pub use auth::{
    authorize_url, exchange_code, refresh_token, AuthTokens, OAuthConfig, PkceChallenge,
};
pub use cdn::{CdnChunkFetcher, SPOTIFY_AUDIO_IV};
pub use client::SpotifyClient;
pub use web_api::SpotifyWebApi;

/// Errors produced by the Spotify client stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpotifyError {
    /// The networking stack failed (DNS, TLS, HTTP, timeout, ...).
    Net(NetError),
    /// A JSON or protobuf payload could not be decoded.
    Codec(CodecError),
    /// A cryptographic primitive failed.
    Crypto(CryptoError),
    /// Authentication was rejected or is missing.
    Auth(String),
    /// The refresh token is no longer valid (expired, revoked or reused).
    ///
    /// The stored grant is dead: discard the credentials and run a fresh
    /// login. Never retry it.
    InvalidGrant(String),
    /// The Web API asked us to slow down (`429`).
    RateLimited {
        /// Value of the `Retry-After` header in seconds, when present.
        retry_after_secs: Option<u64>,
        /// True when the body reported `QUOTA_EXCEEDED`: the call rate itself
        /// must be redesigned, retrying harder cannot help.
        quota_exceeded: bool,
    },
    /// The Web API answered with a non-success status.
    Api {
        /// HTTP status code.
        status: u16,
        /// Server-provided message (if any).
        message: String,
    },
    /// The Access Point protocol was violated (bad framing, bad MAC, ...).
    Protocol(String),
}

impl fmt::Display for SpotifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Net(err) => write!(f, "network error: {err}"),
            Self::Codec(err) => write!(f, "codec error: {err}"),
            Self::Crypto(err) => write!(f, "crypto error: {err}"),
            Self::Auth(msg) => write!(f, "authentication error: {msg}"),
            Self::InvalidGrant(msg) => {
                write!(f, "authorization grant is no longer valid: {msg}")
            }
            Self::RateLimited {
                retry_after_secs,
                quota_exceeded,
            } => {
                write!(f, "spotify rate limit hit")?;
                if let Some(secs) = retry_after_secs {
                    write!(f, ", retry after {secs} s")?;
                }
                if *quota_exceeded {
                    write!(f, " (quota exceeded: reduce the call rate)")?;
                }
                Ok(())
            }
            Self::Api { status, message } => {
                write!(f, "spotify api error (status {status}): {message}")
            }
            Self::Protocol(msg) => write!(f, "access point protocol error: {msg}"),
        }
    }
}

impl std::error::Error for SpotifyError {}

impl From<NetError> for SpotifyError {
    fn from(err: NetError) -> Self {
        Self::Net(err)
    }
}

impl From<CodecError> for SpotifyError {
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

impl From<CryptoError> for SpotifyError {
    fn from(err: CryptoError) -> Self {
        Self::Crypto(err)
    }
}

impl From<std::io::Error> for SpotifyError {
    fn from(err: std::io::Error) -> Self {
        Self::Net(NetError::from(err))
    }
}

impl From<spotifast_store::StoreError> for SpotifyError {
    fn from(err: spotifast_store::StoreError) -> Self {
        Self::Auth(format!("credential store error: {err}"))
    }
}

/// Seconds since the Unix epoch (0 if the clock is before 1970).
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
