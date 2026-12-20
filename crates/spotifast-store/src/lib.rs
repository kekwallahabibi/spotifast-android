#![forbid(unsafe_code)]
//! Spotifast storage layer: shared data model, compact binary codecs, a
//! thread-safe in-memory LRU cache, an atomic on-disk cache and a tiered cache
//! that combines both. Everything here is pure Rust using only `std` plus the
//! workspace-internal `spotifast-crypto` and `spotifast-codec` crates.

pub mod bench_fixtures;
pub mod cache;
pub mod l1_cache;
pub mod l2_disk;
pub mod model;
pub mod secure_file;

mod tlv;

#[cfg(test)]
mod test_support;

use std::fmt;

/// Errors produced by the storage layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// An underlying filesystem or I/O operation failed.
    Io(String),
    /// Stored or received bytes are malformed, truncated or fail integrity checks.
    Corrupt(String),
}

impl StoreError {
    /// Convenience constructor for an I/O error from any displayable error.
    pub fn io(error: impl fmt::Display) -> Self {
        Self::Io(error.to_string())
    }

    /// Convenience constructor for a corruption error.
    pub fn corrupt(reason: impl Into<String>) -> Self {
        Self::Corrupt(reason.into())
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "storage io error: {message}"),
            Self::Corrupt(message) => write!(f, "storage data corrupt: {message}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}
