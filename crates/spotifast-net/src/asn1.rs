//! Minimal ASN.1 DER parser.
//!
//! Only the subset needed by X.509 certificates and TLS signatures is
//! implemented: definite lengths, low tag numbers, and recursive parsing of
//! constructed elements. Indefinite lengths (BER) and high-tag-number forms
//! are rejected because DER forbids them.

use crate::NetError;

/// A single parsed DER element borrowing from the input buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerElement<'a> {
    /// Raw identifier octet (class, constructed bit and low tag number).
    pub tag: u8,
    /// Content octets (without tag and length).
    pub value: &'a [u8],
    /// Complete encoding (tag, length and content).
    pub raw: &'a [u8],
    /// Parsed children for constructed elements, empty otherwise.
    pub children: Vec<DerElement<'a>>,
}

fn der_err(msg: impl Into<String>) -> NetError {
    NetError::CertVerify(format!("invalid DER: {}", msg.into()))
}

fn parse_length(data: &[u8]) -> Result<(usize, usize), NetError> {
    let first = *data.first().ok_or_else(|| der_err("truncated length"))?;
    if first < 0x80 {
        Ok((usize::from(first), 1))
    } else if first == 0x80 {
        Err(der_err("indefinite length is not allowed in DER"))
    } else {
        let count = usize::from(first & 0x7f);
        if count > 4 {
            return Err(der_err("length field too large"));
        }
        if data.len() < 1 + count {
            return Err(der_err("truncated long-form length"));
        }
        let mut len = 0usize;
        for &b in &data[1..1 + count] {
            len = (len << 8) | usize::from(b);
        }
        Ok((len, 1 + count))
    }
}

fn parse_children(mut data: &[u8]) -> Result<Vec<DerElement<'_>>, NetError> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let (element, rest) = DerElement::parse_one(data)?;
        out.push(element);
        data = rest;
    }
    Ok(out)
}

impl<'a> DerElement<'a> {
    /// Parses one element, returning it plus the unconsumed remainder.
    pub fn parse_one(data: &'a [u8]) -> Result<(Self, &'a [u8]), NetError> {
        if data.len() < 2 {
            return Err(der_err("truncated header"));
        }
        let tag = data[0];
        if tag & 0x1f == 0x1f {
            return Err(der_err("high-tag-number form unsupported"));
        }
        let (len, len_bytes) = parse_length(&data[1..])?;
        let start = 1 + len_bytes;
        let end = start
            .checked_add(len)
            .ok_or_else(|| der_err("length overflow"))?;
        if end > data.len() {
            return Err(der_err("content exceeds buffer"));
        }
        let value = &data[start..end];
        let raw = &data[..end];
        let children = if tag & 0x20 != 0 {
            parse_children(value)?
        } else {
            Vec::new()
        };
        Ok((
            Self {
                tag,
                value,
                raw,
                children,
            },
            &data[end..],
        ))
    }

    /// Tag class: 0 = universal, 1 = application, 2 = context-specific, 3 = private.
    pub fn class(&self) -> u8 {
        self.tag & 0xc0
    }

    /// Whether the constructed bit is set.
    pub fn is_constructed(&self) -> bool {
        self.tag & 0x20 != 0
    }

    /// Low tag number.
    pub fn tag_number(&self) -> u8 {
        self.tag & 0x1f
    }

    /// Nth child, if present.
    pub fn child(&self, index: usize) -> Option<&DerElement<'a>> {
        self.children.get(index)
    }

    /// First child with an exact raw tag byte.
    pub fn find(&self, tag: u8) -> Option<&DerElement<'a>> {
        self.children.iter().find(|c| c.tag == tag)
    }

    /// Ensures the element has the expected tag byte.
    pub fn expect_tag(&self, tag: u8) -> Result<&Self, NetError> {
        if self.tag == tag {
            Ok(self)
        } else {
            Err(der_err(format!(
                "unexpected tag 0x{:02x}, expected 0x{:02x}",
                self.tag, tag
            )))
        }
    }

    /// Parses this element as an OBJECT IDENTIFIER into dotted notation.
    pub fn as_oid(&self) -> Result<String, NetError> {
        parse_oid(self)
    }

    /// Parses this element as a non-negative INTEGER into big-endian bytes.
    pub fn as_unsigned_integer(&self) -> Result<Vec<u8>, NetError> {
        parse_integer_unsigned(self)
    }

    /// BIT STRING payload without the unused-bits octet.
    pub fn as_bit_string(&self) -> Result<&'a [u8], NetError> {
        self.expect_tag(0x03)?;
        let (&unused, rest) = self
            .value
            .split_first()
            .ok_or_else(|| der_err("empty BIT STRING"))?;
        if unused != 0 {
            return Err(der_err("BIT STRING with unused bits unsupported"));
        }
        Ok(rest)
    }

    /// OCTET STRING payload.
    pub fn as_octet_string(&self) -> Result<&'a [u8], NetError> {
        self.expect_tag(0x04)?;
        Ok(self.value)
    }

    /// BOOLEAN content.
    pub fn as_bool(&self) -> Result<bool, NetError> {
        self.expect_tag(0x01)?;
        match self.value {
            [b] => Ok(*b != 0),
            _ => Err(der_err("malformed BOOLEAN")),
        }
    }

    /// Interprets a directory string as UTF-8 text.
    pub fn as_string(&self) -> Result<String, NetError> {
        match self.tag {
            0x0c | 0x13 | 0x16 => Ok(String::from_utf8_lossy(self.value).into_owned()),
            0x14 => Ok(self.value.iter().map(|&b| char::from(b)).collect()),
            0x1e => {
                if !self.value.len().is_multiple_of(2) {
                    return Err(der_err("malformed BMPString"));
                }
                let units: Vec<u16> = self
                    .value
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16(&units).map_err(|_| der_err("malformed BMPString"))
            }
            other => Err(der_err(format!("unsupported string tag 0x{other:02x}"))),
        }
    }
}

/// Parses a complete DER buffer into one element, rejecting trailing data.
pub fn parse_der(data: &[u8]) -> Result<DerElement<'_>, NetError> {
    let (element, rest) = DerElement::parse_one(data)?;
    if !rest.is_empty() {
        return Err(der_err("trailing data after DER element"));
    }
    Ok(element)
}

/// Decodes an OBJECT IDENTIFIER element into dotted notation.
pub fn parse_oid(element: &DerElement<'_>) -> Result<String, NetError> {
    element.expect_tag(0x06)?;
    let bytes = element.value;
    let first = *bytes
        .first()
        .ok_or_else(|| der_err("empty OBJECT IDENTIFIER"))?;
    let (arc1, arc2) = if first < 40 {
        (0u64, u64::from(first))
    } else if first < 80 {
        (1, u64::from(first) - 40)
    } else {
        (2, u64::from(first) - 80)
    };
    let mut out = format!("{arc1}.{arc2}");
    let mut value: u64 = 0;
    let mut in_arc = false;
    for &b in &bytes[1..] {
        value = value
            .checked_shl(7)
            .ok_or_else(|| der_err("OID arc overflow"))?
            | u64::from(b & 0x7f);
        in_arc = true;
        if b & 0x80 == 0 {
            out.push('.');
            out.push_str(&value.to_string());
            value = 0;
            in_arc = false;
        }
    }
    if in_arc {
        return Err(der_err("truncated OBJECT IDENTIFIER"));
    }
    Ok(out)
}

/// Decodes a non-negative INTEGER element into big-endian magnitude bytes.
///
/// Leading zero octets are stripped; zero is returned as `[0]`.
pub fn parse_integer_unsigned(element: &DerElement<'_>) -> Result<Vec<u8>, NetError> {
    element.expect_tag(0x02)?;
    let mut bytes = element.value;
    let first = *bytes.first().ok_or_else(|| der_err("empty INTEGER"))?;
    if first & 0x80 != 0 {
        return Err(der_err("negative INTEGER"));
    }
    while bytes.first() == Some(&0) {
        bytes = &bytes[1..];
    }
    if bytes.is_empty() {
        Ok(vec![0])
    } else {
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_nested_sequence() {
        // SEQUENCE { INTEGER 258, OID 1.2.840.113549.1.1.11, UTF8String "hi" }
        let der = from_hex("30 13 02 02 01 02 06 09 2a 86 48 86 f7 0d 01 01 0b 0c 02 68 69");
        let el = parse_der(&der).unwrap();
        assert_eq!(el.tag, 0x30);
        assert_eq!(el.children.len(), 3);
        assert_eq!(el.children[0].as_unsigned_integer().unwrap(), vec![1, 2]);
        assert_eq!(parse_oid(&el.children[1]).unwrap(), "1.2.840.113549.1.1.11");
        assert_eq!(el.children[2].as_string().unwrap(), "hi");
        assert_eq!(el.raw, der.as_slice());
    }

    #[test]
    fn parses_long_form_length() {
        let mut der = vec![0x04, 0x81, 0xc8];
        der.extend(std::iter::repeat_n(0xabu8, 200));
        let el = parse_der(&der).unwrap();
        assert_eq!(el.tag, 0x04);
        assert_eq!(el.value.len(), 200);
    }

    #[test]
    fn rejects_indefinite_length() {
        let der = [0x30, 0x80, 0x00, 0x00];
        assert!(parse_der(&der).is_err());
    }

    #[test]
    fn rejects_truncated_content() {
        let der = [0x04, 0x05, 0x01, 0x02];
        assert!(parse_der(&der).is_err());
    }

    #[test]
    fn rejects_trailing_data() {
        let der = [0x05, 0x00, 0x05, 0x00];
        assert!(parse_der(&der).is_err());
    }

    #[test]
    fn strips_integer_leading_zeros() {
        let der = [0x02, 0x03, 0x00, 0x01, 0x00];
        let el = parse_der(&der).unwrap();
        assert_eq!(el.as_unsigned_integer().unwrap(), vec![1, 0]);
        let zero = parse_der(&[0x02, 0x01, 0x00]).unwrap();
        assert_eq!(zero.as_unsigned_integer().unwrap(), vec![0]);
    }

    #[test]
    fn rejects_negative_integer() {
        let der = [0x02, 0x01, 0x80];
        let el = parse_der(&der).unwrap();
        assert!(el.as_unsigned_integer().is_err());
    }

    #[test]
    fn decodes_two_arc_oid() {
        let der = [0x06, 0x01, 0x71]; // 2.33
        let el = parse_der(&der).unwrap();
        assert_eq!(parse_oid(&el).unwrap(), "2.33");
    }

    #[test]
    fn bitstring_skips_unused_octet() {
        let der = [0x03, 0x03, 0x00, 0xaa, 0xbb];
        let el = parse_der(&der).unwrap();
        assert_eq!(el.as_bit_string().unwrap(), &[0xaa, 0xbb]);
    }
}
