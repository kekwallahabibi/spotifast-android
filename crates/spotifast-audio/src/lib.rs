//! Pure-Rust audio engine crate for Spotifast.
//!
//! Zero external crate dependencies (only `std` + `spotifast-crypto`).
//! `unsafe` is denied across the entire crate except inside [`ringbuf`] for the
//! lock-free `UnsafeCell`-backed single-producer single-consumer ring buffer.

#![deny(unsafe_code)]

pub mod dsp;
pub mod engine;
pub mod ogg;
#[allow(unsafe_code)]
pub mod ringbuf;
pub mod vorbis;
mod vorbis_tables;
pub mod wav;

use std::fmt;

/// Unified error type for demuxing, decoding, WAV I/O, and audio sinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    InvalidOgg(String),
    InvalidVorbis(String),
    InvalidWav(String),
    Sink(String),
    Io(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::InvalidOgg(msg) => write!(f, "invalid Ogg stream: {msg}"),
            AudioError::InvalidVorbis(msg) => write!(f, "invalid Vorbis stream: {msg}"),
            AudioError::InvalidWav(msg) => write!(f, "invalid WAV stream: {msg}"),
            AudioError::Sink(msg) => write!(f, "audio sink error: {msg}"),
            AudioError::Io(msg) => write!(f, "audio I/O error: {msg}"),
        }
    }
}

impl std::error::Error for AudioError {}

impl From<std::io::Error> for AudioError {
    fn from(err: std::io::Error) -> Self {
        AudioError::Io(err.to_string())
    }
}
