//! Pure-Rust codecs used across Spotifast.
//!
//! - [`json`]: RFC 8259 parser/serializer
//! - [`protobuf`]: minimal Protobuf wire format reader/writer
//! - [`deflate`]: RFC 1951 inflate, RFC 1950 zlib, RFC 1952 gzip
//! - [`image`]: JPEG & PNG decoders, PNG encoder, bilinear resize
//!
//! Every module is written in 100% safe Rust with zero external crates.

#![forbid(unsafe_code)]

pub mod deflate;
pub mod image;
pub mod json;
pub mod protobuf;

use std::fmt;

/// Errors produced by the codec crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// Malformed JSON input.
    Json(String),
    /// Malformed Protobuf input.
    Protobuf(String),
    /// Malformed or unsupported DEFLATE/zlib/gzip input.
    Deflate(String),
    /// Malformed or unsupported image input.
    Image(String),
    /// A configured safety limit was exceeded.
    LimitExceeded(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Json(msg) => write!(f, "json error: {msg}"),
            CodecError::Protobuf(msg) => write!(f, "protobuf error: {msg}"),
            CodecError::Deflate(msg) => write!(f, "deflate error: {msg}"),
            CodecError::Image(msg) => write!(f, "image error: {msg}"),
            CodecError::LimitExceeded(msg) => write!(f, "limit exceeded: {msg}"),
        }
    }
}

impl std::error::Error for CodecError {}
