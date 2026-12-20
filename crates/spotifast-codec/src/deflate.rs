//! DEFLATE (RFC 1951), zlib (RFC 1950) and gzip (RFC 1952) support.
//!
//! The decompressor handles stored, fixed-Huffman and dynamic-Huffman blocks
//! and enforces a [`MAX_OUTPUT_SIZE`] cap against decompression bombs. The
//! compressor only emits stored (uncompressed) blocks, which is exactly what
//! the PNG encoder needs for fast, dependency-free output.

use crate::CodecError;
use spotifast_crypto::crc32::crc32_ieee;

/// Maximum number of bytes [`inflate`] (and the wrapped variants) may produce.
pub const MAX_OUTPUT_SIZE: usize = 64 * 1024 * 1024;

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn truncated() -> CodecError {
    CodecError::Deflate("unexpected end of DEFLATE stream".into())
}

/// LSB-first bit reader over a byte slice.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn read_bit(&mut self) -> Result<u32, CodecError> {
        if self.bits == 0 {
            let byte = *self.data.get(self.pos).ok_or_else(truncated)?;
            self.pos += 1;
            self.buf = u32::from(byte);
            self.bits = 8;
        }
        let bit = self.buf & 1;
        self.buf >>= 1;
        self.bits -= 1;
        Ok(bit)
    }

    fn read_bits(&mut self, n: u32) -> Result<u32, CodecError> {
        let mut value = 0u32;
        for i in 0..n {
            value |= self.read_bit()? << i;
        }
        Ok(value)
    }

    /// Discards buffered bits so the next read starts on a byte boundary.
    fn align_to_byte(&mut self) {
        self.bits = 0;
        self.buf = 0;
    }
}

/// Canonical Huffman decoding table (counts + symbol list, puff-style).
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self, CodecError> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len > 15 {
                return Err(CodecError::Deflate("Huffman code length > 15".into()));
            }
            counts[len as usize] += 1;
        }
        counts[0] = 0;
        let mut left = 1i32;
        for &count in counts.iter().skip(1) {
            left <<= 1;
            left -= i32::from(count);
            if left < 0 {
                return Err(CodecError::Deflate("over-subscribed Huffman code".into()));
            }
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + counts[len];
        }
        let symbol_count = lengths.iter().filter(|&&len| len > 0).count();
        let mut symbols = vec![0u16; symbol_count];
        for (symbol, &len) in lengths.iter().enumerate() {
            if len > 0 {
                symbols[offsets[len as usize] as usize] = symbol as u16;
                offsets[len as usize] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, CodecError> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=15 {
            code |= reader.read_bit()? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let symbol = self
                    .symbols
                    .get((index + (code - first)) as usize)
                    .ok_or_else(|| CodecError::Deflate("invalid Huffman code".into()))?;
                return Ok(*symbol);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(CodecError::Deflate("invalid Huffman code".into()))
    }
}

fn fixed_tables() -> Result<(Huffman, Huffman), CodecError> {
    let mut lit_lengths = [0u8; 288];
    for (symbol, len) in lit_lengths.iter_mut().enumerate() {
        *len = match symbol {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let lit = Huffman::build(&lit_lengths)?;
    let dist = Huffman::build(&[5u8; 32])?;
    Ok((lit, dist))
}

fn read_dynamic_tables(reader: &mut BitReader<'_>) -> Result<(Huffman, Huffman), CodecError> {
    const CODE_LENGTH_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(CodecError::Deflate("invalid HLIT/HDIST".into()));
    }
    let mut code_length_lengths = [0u8; 19];
    for &slot in CODE_LENGTH_ORDER.iter().take(hclen) {
        code_length_lengths[slot] = reader.read_bits(3)? as u8;
    }
    let code_length_table = Huffman::build(&code_length_lengths)?;

    let total = hlit + hdist;
    let mut lengths = vec![0u8; total];
    let mut i = 0;
    while i < total {
        let symbol = code_length_table.decode(reader)?;
        match symbol {
            0..=15 => {
                lengths[i] = symbol as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err(CodecError::Deflate(
                        "repeat code 16 without previous length".into(),
                    ));
                }
                let previous = lengths[i - 1];
                let repeat = 3 + reader.read_bits(2)? as usize;
                if i + repeat > total {
                    return Err(CodecError::Deflate("code length repeat overflows".into()));
                }
                for _ in 0..repeat {
                    lengths[i] = previous;
                    i += 1;
                }
            }
            17 => {
                let repeat = 3 + reader.read_bits(3)? as usize;
                if i + repeat > total {
                    return Err(CodecError::Deflate("code length repeat overflows".into()));
                }
                i += repeat;
            }
            18 => {
                let repeat = 11 + reader.read_bits(7)? as usize;
                if i + repeat > total {
                    return Err(CodecError::Deflate("code length repeat overflows".into()));
                }
                i += repeat;
            }
            _ => return Err(CodecError::Deflate("invalid code length symbol".into())),
        }
    }
    if lengths[256] == 0 {
        return Err(CodecError::Deflate("missing end-of-block code".into()));
    }
    let lit = Huffman::build(&lengths[..hlit])?;
    let dist = Huffman::build(&lengths[hlit..])?;
    Ok((lit, dist))
}

fn push_output(out: &mut Vec<u8>, byte: u8, limit: usize) -> Result<(), CodecError> {
    if out.len() >= limit {
        return Err(CodecError::LimitExceeded(format!(
            "DEFLATE output exceeds {limit} bytes"
        )));
    }
    out.push(byte);
    Ok(())
}

fn inflate_huffman_block(
    reader: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    lit: &Huffman,
    dist: &Huffman,
    limit: usize,
) -> Result<(), CodecError> {
    loop {
        let symbol = lit.decode(reader)?;
        match symbol {
            0..=255 => push_output(out, symbol as u8, limit)?,
            256 => return Ok(()),
            257..=285 => {
                let idx = (symbol - 257) as usize;
                let length = usize::from(LENGTH_BASE[idx])
                    + reader.read_bits(u32::from(LENGTH_EXTRA[idx]))? as usize;
                let dist_symbol = dist.decode(reader)? as usize;
                if dist_symbol >= DIST_BASE.len() {
                    return Err(CodecError::Deflate("invalid distance code".into()));
                }
                let distance = usize::from(DIST_BASE[dist_symbol])
                    + reader.read_bits(u32::from(DIST_EXTRA[dist_symbol]))? as usize;
                if distance > out.len() {
                    return Err(CodecError::Deflate(
                        "distance points before start of output".into(),
                    ));
                }
                if length > limit.saturating_sub(out.len()) {
                    return Err(CodecError::LimitExceeded(format!(
                        "DEFLATE output exceeds {limit} bytes"
                    )));
                }
                let start = out.len() - distance;
                for k in 0..length {
                    let byte = out[start + k];
                    out.push(byte);
                }
            }
            _ => return Err(CodecError::Deflate("invalid literal/length symbol".into())),
        }
    }
}

fn inflate_stored_block(
    reader: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<(), CodecError> {
    reader.align_to_byte();
    let len = reader.read_bits(16)? as usize;
    let nlen = reader.read_bits(16)? as usize;
    if len != (!nlen & 0xffff) {
        return Err(CodecError::Deflate("stored block LEN/NLEN mismatch".into()));
    }
    if len > limit.saturating_sub(out.len()) {
        return Err(CodecError::LimitExceeded(format!(
            "DEFLATE output exceeds {limit} bytes"
        )));
    }
    for _ in 0..len {
        out.push(reader.read_bits(8)? as u8);
    }
    Ok(())
}

/// Inflates a raw DEFLATE stream and also reports how many input bytes were
/// consumed (needed to find the gzip trailer).
fn inflate_inner(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), CodecError> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::new();
    loop {
        let is_final = reader.read_bit()? == 1;
        let block_type = reader.read_bits(2)?;
        match block_type {
            0 => inflate_stored_block(&mut reader, &mut out, limit)?,
            1 => {
                let (lit, dist) = fixed_tables()?;
                inflate_huffman_block(&mut reader, &mut out, &lit, &dist, limit)?;
            }
            2 => {
                let (lit, dist) = read_dynamic_tables(&mut reader)?;
                inflate_huffman_block(&mut reader, &mut out, &lit, &dist, limit)?;
            }
            _ => return Err(CodecError::Deflate("invalid block type 3".into())),
        }
        if is_final {
            break;
        }
    }
    Ok((out, reader.pos))
}

/// Inflates a raw DEFLATE stream (RFC 1951).
///
/// # Errors
///
/// Returns [`CodecError::Deflate`] for malformed input and
/// [`CodecError::LimitExceeded`] if the output would exceed [`MAX_OUTPUT_SIZE`].
pub fn inflate(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    inflate_limited(data, MAX_OUTPUT_SIZE)
}

/// [`inflate`] with an explicit output cap.
///
/// The cap is enforced while inflating, so a small compressed bomb can never
/// allocate past `limit` (a network caller passes its own response budget).
pub fn inflate_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, CodecError> {
    inflate_inner(data, limit).map(|(out, _)| out)
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

/// Inflates a zlib-wrapped stream (RFC 1950) and verifies its Adler-32.
pub fn inflate_zlib(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    inflate_zlib_limited(data, MAX_OUTPUT_SIZE)
}

/// [`inflate_zlib`] with an explicit output cap.
pub fn inflate_zlib_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, CodecError> {
    if data.len() < 6 {
        return Err(CodecError::Deflate("zlib stream too short".into()));
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0f != 8 {
        return Err(CodecError::Deflate(
            "zlib: unsupported compression method".into(),
        ));
    }
    if cmf >> 4 > 7 {
        return Err(CodecError::Deflate("zlib: invalid window size".into()));
    }
    if (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return Err(CodecError::Deflate(
            "zlib: invalid header check bits".into(),
        ));
    }
    if flg & 0x20 != 0 {
        return Err(CodecError::Deflate(
            "zlib: preset dictionaries are not supported".into(),
        ));
    }
    let (out, _) = inflate_inner(&data[2..data.len() - 4], limit)?;
    let expected = u32::from_be_bytes(
        data[data.len() - 4..]
            .try_into()
            .map_err(|_| CodecError::Deflate("zlib: missing Adler-32".into()))?,
    );
    if adler32(&out) != expected {
        return Err(CodecError::Deflate("zlib: Adler-32 mismatch".into()));
    }
    Ok(out)
}

/// Decompresses a gzip stream (RFC 1952) and verifies CRC-32 and ISIZE.
///
/// Concatenated gzip members are supported, as is trailing zero padding.
pub fn gunzip(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    gunzip_limited(data, MAX_OUTPUT_SIZE)
}

/// [`gunzip`] with an explicit output cap shared by all members.
pub fn gunzip_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, CodecError> {
    let mut pos = 0usize;
    let mut out = Vec::new();
    loop {
        if pos >= data.len() {
            break;
        }
        if data.len() - pos < 2 || data[pos] != 0x1f || data[pos + 1] != 0x8b {
            // Trailing zero padding is tolerated; anything else is corruption.
            if data[pos..].iter().all(|&b| b == 0) {
                break;
            }
            return Err(CodecError::Deflate(
                "gzip: trailing garbage after final member".into(),
            ));
        }
        let member_start = pos;
        if data.len() - pos < 10 {
            return Err(CodecError::Deflate("gzip: truncated header".into()));
        }
        if data[pos + 2] != 8 {
            return Err(CodecError::Deflate(
                "gzip: unsupported compression method".into(),
            ));
        }
        let flags = data[pos + 3];
        if flags & 0xe0 != 0 {
            return Err(CodecError::Deflate("gzip: reserved flags set".into()));
        }
        pos += 10;
        if flags & 0x04 != 0 {
            if data.len() - pos < 2 {
                return Err(CodecError::Deflate("gzip: truncated FEXTRA".into()));
            }
            let xlen = usize::from(u16::from_le_bytes([data[pos], data[pos + 1]]));
            pos += 2;
            if data.len() - pos < xlen {
                return Err(CodecError::Deflate("gzip: truncated FEXTRA".into()));
            }
            pos += xlen;
        }
        for flag in [0x08u8, 0x10] {
            if flags & flag != 0 {
                while pos < data.len() && data[pos] != 0 {
                    pos += 1;
                }
                if pos >= data.len() {
                    return Err(CodecError::Deflate(
                        "gzip: unterminated name/comment".into(),
                    ));
                }
                pos += 1;
            }
        }
        if flags & 0x02 != 0 {
            if data.len() - pos < 2 {
                return Err(CodecError::Deflate("gzip: truncated FHCRC".into()));
            }
            let expected = u16::from_le_bytes([data[pos], data[pos + 1]]);
            let actual = (crc32_ieee(&data[member_start..pos]) & 0xffff) as u16;
            if expected != actual {
                return Err(CodecError::Deflate("gzip: header CRC mismatch".into()));
            }
            pos += 2;
        }
        let remaining = limit.saturating_sub(out.len());
        let (member, consumed) =
            inflate_inner(&data[pos..], remaining).map_err(|err| match err {
                CodecError::LimitExceeded(_) => {
                    CodecError::LimitExceeded(format!("gzip output exceeds {limit} bytes"))
                }
                other => other,
            })?;
        pos += consumed;
        if data.len() - pos < 8 {
            return Err(CodecError::Deflate("gzip: truncated trailer".into()));
        }
        let expected_crc = u32::from_le_bytes(
            data[pos..pos + 4]
                .try_into()
                .map_err(|_| CodecError::Deflate("gzip: bad CRC field".into()))?,
        );
        let expected_size = u32::from_le_bytes(
            data[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| CodecError::Deflate("gzip: bad ISIZE field".into()))?,
        );
        pos += 8;
        if crc32_ieee(&member) != expected_crc {
            return Err(CodecError::Deflate("gzip: CRC-32 mismatch".into()));
        }
        if expected_size != member.len() as u32 {
            return Err(CodecError::Deflate("gzip: ISIZE mismatch".into()));
        }
        if member.len() > limit.saturating_sub(out.len()) {
            return Err(CodecError::LimitExceeded(format!(
                "gzip output exceeds {limit} bytes"
            )));
        }
        out.extend_from_slice(&member);
    }
    Ok(out)
}

/// Wraps `data` in stored (uncompressed) DEFLATE blocks.
pub fn deflate_store(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 5);
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
        return out;
    }
    let mut chunks = data.chunks(65535).peekable();
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        out.push(u8::from(last)); // BFINAL in bit 0, BTYPE = 00 (stored)
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

/// Wraps `data` in stored DEFLATE blocks inside a zlib container with a
/// correct Adler-32 trailer.
pub fn deflate_zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 11);
    out.extend_from_slice(&[0x78, 0x01]);
    out.extend_from_slice(&deflate_store(data));
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_roundtrip_edge_sizes() {
        for size in [0usize, 1, 2, 100, 65534, 65535, 65536, 131_071] {
            let data: Vec<u8> = (0..size).map(|i| (i * 37 % 251) as u8).collect();
            let compressed = deflate_store(&data);
            assert_eq!(inflate(&compressed).unwrap(), data, "size {size}");
        }
    }

    #[test]
    fn zlib_stored_roundtrip() {
        for size in [0usize, 1, 1000, 70_000] {
            let data: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
            let compressed = deflate_zlib_store(&data);
            assert_eq!(inflate_zlib(&compressed).unwrap(), data, "size {size}");
        }
    }

    #[test]
    fn inflates_real_gzip_fixture() {
        // Generated with: printf '...' | gzip -9
        let gz: &[u8] = include_bytes!("../tests/fixtures/dynamic.gz");
        let expected = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dynamic.txt"
        ))
        .unwrap();
        assert_eq!(gunzip(gz).unwrap(), expected.as_bytes());
    }

    #[test]
    fn inflates_fixed_huffman_fixture() {
        // Generated with python zlib strategy Z_FIXED.
        let zlib_data: &[u8] = include_bytes!("../tests/fixtures/fixed.zlib");
        let expected = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dynamic.txt"
        ))
        .unwrap();
        assert_eq!(inflate_zlib(zlib_data).unwrap(), expected.as_bytes());
    }

    #[test]
    fn limited_variants_stop_at_the_cap() {
        let gz: &[u8] = include_bytes!("../tests/fixtures/dynamic.gz");
        let expected = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dynamic.txt"
        ))
        .unwrap();
        // Exactly the payload size still succeeds...
        assert_eq!(
            gunzip_limited(gz, expected.len()).unwrap(),
            expected.as_bytes()
        );
        // ...one byte less is refused while inflating.
        let err = gunzip_limited(gz, expected.len() - 1).unwrap_err();
        assert!(matches!(err, CodecError::LimitExceeded(_)), "{err}");

        let zlib: &[u8] = include_bytes!("../tests/fixtures/fixed.zlib");
        assert!(matches!(
            inflate_zlib_limited(zlib, 8).unwrap_err(),
            CodecError::LimitExceeded(_)
        ));
        let stored = deflate_store(&[7u8; 32]);
        assert!(matches!(
            inflate_limited(&stored, 16).unwrap_err(),
            CodecError::LimitExceeded(_)
        ));
    }

    #[test]
    fn gunzip_handles_concatenated_members_and_padding() {
        let gz1: &[u8] = include_bytes!("../tests/fixtures/dynamic.gz");
        let gz2: &[u8] = include_bytes!("../tests/fixtures/fixed.gz");
        let mut joined = Vec::new();
        joined.extend_from_slice(gz1);
        joined.extend_from_slice(gz2);
        joined.extend_from_slice(&[0, 0, 0]);
        let expected = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dynamic.txt"
        ))
        .unwrap();
        let out = gunzip(&joined).unwrap();
        assert_eq!(out, [expected.as_bytes(), expected.as_bytes()].concat());
    }

    #[test]
    fn gunzip_with_optional_header_fields() {
        // gzip -N -c keeps the file name; this fixture was produced with
        // `gzip -9 -N` and therefore carries FNAME.
        let gz: &[u8] = include_bytes!("../tests/fixtures/with_name.gz");
        let expected = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dynamic.txt"
        ))
        .unwrap();
        assert_eq!(gunzip(gz).unwrap(), expected.as_bytes());
    }

    #[test]
    fn rejects_corrupted_streams() {
        // Truncated stored stream.
        let compressed = deflate_store(b"hello world");
        assert!(inflate(&compressed[..compressed.len() - 3]).is_err());
        // Bad NLEN.
        let mut bad = deflate_store(b"abc");
        bad[2] ^= 0xff;
        assert!(inflate(&bad).is_err());
        // Bad block type.
        assert!(inflate(&[0b111]).is_err());
        // Bad zlib header check.
        let good = deflate_zlib_store(b"abc");
        let mut bad_header = good.clone();
        bad_header[1] ^= 0x01;
        assert!(inflate_zlib(&bad_header).is_err());
        // Corrupted Adler-32.
        let mut bad_adler = good.clone();
        let last = bad_adler.len() - 1;
        bad_adler[last] ^= 0xff;
        assert!(inflate_zlib(&bad_adler).is_err());
        // Corrupted gzip CRC.
        let mut gz = Vec::new();
        gz.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
        gz.extend_from_slice(&deflate_store(b"abc"));
        gz.extend_from_slice(&0u32.to_le_bytes()); // wrong CRC
        gz.extend_from_slice(&3u32.to_le_bytes());
        assert!(gunzip(&gz).is_err());
        // Corrupted gzip ISIZE.
        gz.truncate(gz.len() - 4);
        gz.extend_from_slice(&crc32_ieee(b"abc").to_le_bytes());
        gz.extend_from_slice(&4u32.to_le_bytes());
        assert!(gunzip(&gz).is_err());
    }

    #[test]
    fn gunzip_rejects_truncation() {
        let gz: &[u8] = include_bytes!("../tests/fixtures/dynamic.gz");
        for cut in [1usize, 5, 10, gz.len() / 2, gz.len() - 1] {
            assert!(gunzip(&gz[..cut]).is_err(), "cut at {cut}");
        }
    }
}
