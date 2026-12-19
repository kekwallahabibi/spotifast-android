//! Minimal Protobuf wire-format reader and writer.
//!
//! Supports the four wire types used by Spotify's Access Point protocol:
//! varint (0), 64-bit (1), length-delimited (2) and 32-bit (5). Every read is
//! bounds-checked so truncated or malformed messages produce a
//! [`CodecError::Protobuf`] instead of a panic.

use crate::CodecError;

/// Writes Protobuf-encoded fields into an in-memory buffer.
#[derive(Debug, Default, Clone)]
pub struct ProtoWriter {
    buf: Vec<u8>,
}

impl ProtoWriter {
    /// Creates an empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    fn write_key(&mut self, field: u32, wire_type: u8) {
        debug_assert!(field > 0 && field < (1 << 29), "invalid field number");
        self.write_raw_varint((u64::from(field) << 3) | u64::from(wire_type));
    }

    fn write_raw_varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.buf.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.buf.push(value as u8);
    }

    /// Writes a varint field (wire type 0).
    pub fn write_varint(&mut self, field: u32, value: u64) {
        self.write_key(field, 0);
        self.write_raw_varint(value);
    }

    /// Writes a length-delimited byte field (wire type 2).
    pub fn write_bytes(&mut self, field: u32, value: &[u8]) {
        self.write_key(field, 2);
        self.write_raw_varint(value.len() as u64);
        self.buf.extend_from_slice(value);
    }

    /// Writes a length-delimited UTF-8 string field (wire type 2).
    pub fn write_string(&mut self, field: u32, value: &str) {
        self.write_bytes(field, value.as_bytes());
    }

    /// Writes a boolean as a varint field (wire type 0).
    pub fn write_bool(&mut self, field: u32, value: bool) {
        self.write_varint(field, u64::from(value));
    }

    /// Writes a 32-bit fixed field (wire type 5), little-endian on the wire.
    pub fn write_fixed32(&mut self, field: u32, value: u32) {
        self.write_key(field, 5);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a 64-bit fixed field (wire type 1), little-endian on the wire.
    pub fn write_fixed64(&mut self, field: u32, value: u64) {
        self.write_key(field, 1);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Consumes the writer and returns the encoded bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// A decoded Protobuf field value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoValue<'a> {
    /// Wire type 0.
    Varint(u64),
    /// Wire type 1.
    Fixed64(u64),
    /// Wire type 2.
    Bytes(&'a [u8]),
    /// Wire type 5.
    Fixed32(u32),
}

/// A single decoded Protobuf field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoField<'a> {
    /// Field number from the key.
    pub number: u32,
    /// Decoded value.
    pub value: ProtoValue<'a>,
}

/// Reads Protobuf fields from a byte slice.
#[derive(Debug, Clone)]
pub struct ProtoReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    /// Creates a reader over `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Number of bytes not yet consumed.
    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn read_varint(&mut self) -> Result<u64, CodecError> {
        let mut value = 0u64;
        for shift in 0..10 {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or_else(|| CodecError::Protobuf("truncated varint".into()))?;
            self.pos += 1;
            if shift == 9 && byte > 1 {
                return Err(CodecError::Protobuf("varint overflows u64".into()));
            }
            value |= u64::from(byte & 0x7f) << (7 * shift);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(CodecError::Protobuf(
            "varint is longer than 10 bytes".into(),
        ))
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], CodecError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.data.len())
            .ok_or_else(|| {
                CodecError::Protobuf(format!(
                    "truncated field: need {len} bytes, have {}",
                    self.remaining()
                ))
            })?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// Reads the next field, or `None` at the end of the message.
    pub fn next_field(&mut self) -> Result<Option<ProtoField<'a>>, CodecError> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let key = self.read_varint()?;
        let number = (key >> 3) as u32;
        let wire_type = (key & 0x7) as u8;
        if number == 0 {
            return Err(CodecError::Protobuf("field number 0 is invalid".into()));
        }
        let value = match wire_type {
            0 => ProtoValue::Varint(self.read_varint()?),
            1 => {
                let bytes = self.read_exact(8)?;
                let mut arr = [0u8; 8];
                arr.copy_from_slice(bytes);
                ProtoValue::Fixed64(u64::from_le_bytes(arr))
            }
            2 => {
                let len = self.read_varint()?;
                let len = usize::try_from(len)
                    .map_err(|_| CodecError::Protobuf("field length overflows usize".into()))?;
                ProtoValue::Bytes(self.read_exact(len)?)
            }
            5 => {
                let bytes = self.read_exact(4)?;
                let mut arr = [0u8; 4];
                arr.copy_from_slice(bytes);
                ProtoValue::Fixed32(u32::from_le_bytes(arr))
            }
            _ => {
                return Err(CodecError::Protobuf(format!(
                    "unsupported wire type {wire_type}"
                )))
            }
        };
        Ok(Some(ProtoField { number, value }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(data: &[u8]) -> Vec<(u32, ProtoValue<'_>)> {
        let mut reader = ProtoReader::new(data);
        let mut fields = Vec::new();
        while let Some(field) = reader.next_field().expect("valid protobuf") {
            fields.push((field.number, field.value));
        }
        fields
    }

    #[test]
    fn roundtrips_all_wire_types() {
        let mut w = ProtoWriter::new();
        w.write_varint(1, 300);
        w.write_bytes(2, &[0xde, 0xad, 0xbe, 0xef]);
        w.write_string(3, "spotify");
        w.write_bool(4, true);
        w.write_bool(5, false);
        w.write_fixed32(6, 0x1234_5678);
        w.write_fixed64(7, 0x0123_4567_89ab_cdef);
        let bytes = w.into_bytes();

        let fields = decode_all(&bytes);
        assert_eq!(fields.len(), 7);
        assert_eq!(fields[0], (1, ProtoValue::Varint(300)));
        assert_eq!(fields[1], (2, ProtoValue::Bytes(&[0xde, 0xad, 0xbe, 0xef])));
        assert_eq!(fields[2], (3, ProtoValue::Bytes(b"spotify")));
        assert_eq!(fields[3], (4, ProtoValue::Varint(1)));
        assert_eq!(fields[4], (5, ProtoValue::Varint(0)));
        assert_eq!(fields[5], (6, ProtoValue::Fixed32(0x1234_5678)));
        assert_eq!(fields[6], (7, ProtoValue::Fixed64(0x0123_4567_89ab_cdef)));
    }

    #[test]
    fn roundtrips_max_varint() {
        let mut w = ProtoWriter::new();
        w.write_varint(9, u64::MAX);
        let bytes = w.into_bytes();
        let fields = decode_all(&bytes);
        assert_eq!(fields[0], (9, ProtoValue::Varint(u64::MAX)));
    }

    #[test]
    fn handles_nested_message_bytes() {
        let mut inner = ProtoWriter::new();
        inner.write_string(1, "hi");
        let inner_bytes = inner.into_bytes();

        let mut outer = ProtoWriter::new();
        outer.write_bytes(10, &inner_bytes);
        let outer_bytes = outer.into_bytes();
        let fields = decode_all(&outer_bytes);
        let ProtoValue::Bytes(payload) = fields[0].1 else {
            panic!("expected bytes");
        };
        let nested = decode_all(payload);
        assert_eq!(nested[0], (1, ProtoValue::Bytes(b"hi")));
    }

    #[test]
    fn rejects_truncated_input() {
        let mut w = ProtoWriter::new();
        w.write_bytes(1, &[1, 2, 3, 4]);
        let bytes = w.into_bytes();
        assert!(ProtoReader::new(&bytes[..bytes.len() - 1])
            .next_field()
            .is_err());

        assert!(ProtoReader::new(&[0x08]).next_field().is_err());
        assert!(ProtoReader::new(&[0x08, 0x80]).next_field().is_err());
    }

    #[test]
    fn rejects_invalid_keys_and_wire_types() {
        // field number 0
        assert!(ProtoReader::new(&[0x00, 0x01]).next_field().is_err());
        // wire type 3 (start group, unsupported)
        assert!(ProtoReader::new(&[0x0b]).next_field().is_err());
        // wire type 4 (end group, unsupported)
        assert!(ProtoReader::new(&[0x0c]).next_field().is_err());
        // wire type 7
        assert!(ProtoReader::new(&[0x0f]).next_field().is_err());
    }

    #[test]
    fn empty_message_yields_none() {
        let mut reader = ProtoReader::new(&[]);
        assert_eq!(reader.next_field().unwrap(), None);
        assert_eq!(reader.remaining(), 0);
    }
}
