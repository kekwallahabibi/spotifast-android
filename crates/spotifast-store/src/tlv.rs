//! Bounds-checked binary TLV helpers shared by the [`crate::model`] codecs.
//!
//! Message layout: `[version u8][type tag u8][payload: varint length + bytes]`.
//! The length prefix means any truncation is detected before parsing fields,
//! and every read below is bounds checked against the remaining input.

use crate::StoreError;

/// Format version written into every serialized message.
pub(crate) const VERSION: u8 = 1;

/// A value that can be written as (and read from) a TLV field stream.
pub(crate) trait TlvPayload: Sized {
    /// Type tag used when the payload is framed as a standalone message.
    const TYPE_TAG: u8;

    fn write_payload(&self, w: &mut TlvWriter);

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError>;
}

/// Serializes a value into a versioned, type-tagged message.
pub(crate) fn encode_message<T: TlvPayload>(type_tag: u8, value: &T) -> Vec<u8> {
    let mut payload = TlvWriter::new();
    value.write_payload(&mut payload);

    let mut out = TlvWriter::new();
    out.write_u8(VERSION);
    out.write_u8(type_tag);
    out.write_bytes(&payload.into_bytes());
    out.into_bytes()
}

/// Parses a versioned, type-tagged message produced by [`encode_message`].
pub(crate) fn decode_message<T: TlvPayload>(
    data: &[u8],
    expected_tag: u8,
) -> Result<T, StoreError> {
    let mut reader = TlvReader::new(data);
    let version = reader.read_u8()?;
    if version != VERSION {
        return Err(StoreError::Corrupt(format!(
            "unsupported TLV version {version}"
        )));
    }
    let tag = reader.read_u8()?;
    if tag != expected_tag {
        return Err(StoreError::Corrupt(format!(
            "unexpected type tag {tag:#04x} (expected {expected_tag:#04x})"
        )));
    }
    let payload = reader.read_bytes()?;
    reader.finish()?;

    let mut payload_reader = TlvReader::new(payload);
    let value = T::read_payload(&mut payload_reader)?;
    payload_reader.finish()?;
    Ok(value)
}

/// Writes `value` as one length-prefixed TLV field with the given tag.
pub(crate) fn write_field<T: TlvPayload>(w: &mut TlvWriter, tag: u8, value: &T) {
    let mut payload = TlvWriter::new();
    value.write_payload(&mut payload);
    w.field(tag, &payload.into_bytes());
}

/// Reads exactly one `T` from a field payload, rejecting trailing garbage.
pub(crate) fn read_field<T: TlvPayload>(payload: &[u8]) -> Result<T, StoreError> {
    let mut reader = TlvReader::new(payload);
    let value = T::read_payload(&mut reader)?;
    reader.finish()?;
    Ok(value)
}

/// Interprets a field payload as a single varint.
pub(crate) fn payload_varint(payload: &[u8]) -> Result<u64, StoreError> {
    let mut reader = TlvReader::new(payload);
    let value = reader.read_varint()?;
    reader.finish()?;
    Ok(value)
}

/// Interprets a field payload as a single `u32`.
pub(crate) fn payload_u32(payload: &[u8]) -> Result<u32, StoreError> {
    let value = payload_varint(payload)?;
    u32::try_from(value).map_err(|_| StoreError::Corrupt(format!("u32 out of range: {value}")))
}

/// Interprets a field payload as a single `u16`.
pub(crate) fn payload_u16(payload: &[u8]) -> Result<u16, StoreError> {
    let value = payload_varint(payload)?;
    u16::try_from(value).map_err(|_| StoreError::Corrupt(format!("u16 out of range: {value}")))
}

/// Interprets a field payload as a single boolean byte.
pub(crate) fn payload_bool(payload: &[u8]) -> Result<bool, StoreError> {
    match payload {
        [0] => Ok(false),
        [1] => Ok(true),
        [other] => Err(StoreError::Corrupt(format!("invalid bool byte {other}"))),
        _ => Err(StoreError::Corrupt(
            "invalid bool payload length".to_string(),
        )),
    }
}

/// Interprets a field payload as one length-prefixed UTF-8 string.
pub(crate) fn payload_str(payload: &[u8]) -> Result<String, StoreError> {
    let mut reader = TlvReader::new(payload);
    let value = reader.read_str()?;
    reader.finish()?;
    Ok(value)
}

/// Growable TLV writer.
pub(crate) struct TlvWriter {
    buf: Vec<u8>,
}

impl TlvWriter {
    pub(crate) fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub(crate) fn write_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// LEB128 varint, little endian groups of 7 bits.
    pub(crate) fn write_varint(&mut self, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    /// Length-prefixed raw bytes.
    pub(crate) fn write_bytes(&mut self, data: &[u8]) {
        self.write_varint(data.len() as u64);
        self.buf.extend_from_slice(data);
    }

    /// Length-prefixed UTF-8 string.
    pub(crate) fn write_str(&mut self, value: &str) {
        self.write_bytes(value.as_bytes());
    }

    /// Writes an optional string field only when present.
    pub(crate) fn write_opt_str(&mut self, tag: u8, value: &Option<String>) {
        if let Some(value) = value {
            self.field_str(tag, value);
        }
    }

    /// Writes one tagged field with an already encoded payload.
    pub(crate) fn field(&mut self, tag: u8, payload: &[u8]) {
        self.write_u8(tag);
        self.write_bytes(payload);
    }

    /// Writes one tagged varint field.
    pub(crate) fn field_varint(&mut self, tag: u8, value: u64) {
        let mut payload = TlvWriter::new();
        payload.write_varint(value);
        self.field(tag, &payload.into_bytes());
    }

    /// Writes one tagged boolean field.
    pub(crate) fn field_bool(&mut self, tag: u8, value: bool) {
        self.field(tag, &[u8::from(value)]);
    }

    /// Writes one tagged string field.
    pub(crate) fn field_str(&mut self, tag: u8, value: &str) {
        let mut payload = TlvWriter::new();
        payload.write_str(value);
        self.field(tag, &payload.into_bytes());
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// Bounds-checked TLV reader.
pub(crate) struct TlvReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> TlvReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, StoreError> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or_else(|| StoreError::Corrupt("unexpected end of TLV data".to_string()))?;
        self.pos += 1;
        Ok(byte)
    }

    /// LEB128 varint with overflow detection (max 10 bytes for `u64`).
    pub(crate) fn read_varint(&mut self) -> Result<u64, StoreError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.read_u8()?;
            let low = u64::from(byte & 0x7f);
            if shift >= 64 || (shift == 63 && low > 1) {
                return Err(StoreError::Corrupt("varint overflow".to_string()));
            }
            value |= low << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    /// Length-prefixed byte slice, checked against the remaining input.
    pub(crate) fn read_bytes(&mut self) -> Result<&'a [u8], StoreError> {
        let len = self.read_varint()?;
        let len = usize::try_from(len)
            .map_err(|_| StoreError::Corrupt("TLV length does not fit usize".to_string()))?;
        if len > self.remaining() {
            return Err(StoreError::Corrupt(format!(
                "TLV length {len} exceeds remaining {} bytes",
                self.remaining()
            )));
        }
        let out = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }

    /// Length-prefixed UTF-8 string.
    pub(crate) fn read_str(&mut self) -> Result<String, StoreError> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| StoreError::Corrupt("invalid UTF-8 in TLV string".to_string()))
    }

    /// Reads one tagged field, returning `(tag, payload)`.
    pub(crate) fn field_payload(&mut self) -> Result<(u8, &'a [u8]), StoreError> {
        let tag = self.read_u8()?;
        let payload = self.read_bytes()?;
        Ok((tag, payload))
    }

    /// Ensures the reader consumed the input exactly.
    pub(crate) fn finish(self) -> Result<(), StoreError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(StoreError::Corrupt(format!(
                "trailing bytes after TLV message: {}",
                self.remaining()
            )))
        }
    }
}
