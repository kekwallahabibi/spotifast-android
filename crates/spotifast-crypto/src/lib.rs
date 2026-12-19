#![forbid(unsafe_code)]

pub mod aes;
pub mod base64;
pub mod bigint;
pub mod chacha20;
pub mod crc32;
pub mod p256;
pub mod rand;
pub mod rsa;
pub mod sha1;
pub mod sha256;
pub mod shannon;
pub mod x25519;

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    InvalidTag,
    InvalidKey,
    InvalidInput,
    RngError(String),
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CryptoError::InvalidTag => write!(f, "invalid authentication tag"),
            CryptoError::InvalidKey => write!(f, "invalid cryptographic key"),
            CryptoError::InvalidInput => write!(f, "invalid cryptographic input"),
            CryptoError::RngError(msg) => write!(f, "CSPRNG error: {msg}"),
        }
    }
}

impl std::error::Error for CryptoError {}

#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"spotifast", b"spotifast"));
        assert!(!constant_time_eq(b"spotifast", b"spotifasu"));
        assert!(!constant_time_eq(b"spotifast", b"spotifas"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn test_crypto_error_display() {
        assert!(!CryptoError::InvalidTag.to_string().is_empty());
        assert!(!CryptoError::InvalidKey.to_string().is_empty());
        assert!(!CryptoError::InvalidInput.to_string().is_empty());
        assert!(CryptoError::RngError("boom".into())
            .to_string()
            .contains("boom"));
    }
}
