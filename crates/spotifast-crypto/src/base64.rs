use crate::CryptoError;

const STD_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode_with(data: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let (chunks, rem) = data.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(alphabet[((n >> 18) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 12) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 6) & 0x3F) as usize] as char);
        out.push(alphabet[(n & 0x3F) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(alphabet[((n >> 18) & 0x3F) as usize] as char);
            out.push(alphabet[((n >> 12) & 0x3F) as usize] as char);
            if pad {
                out.push('=');
                out.push('=');
            }
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(alphabet[((n >> 18) & 0x3F) as usize] as char);
            out.push(alphabet[((n >> 12) & 0x3F) as usize] as char);
            out.push(alphabet[((n >> 6) & 0x3F) as usize] as char);
            if pad {
                out.push('=');
            }
        }
        _ => {}
    }
    out
}

#[inline]
fn decode_std_byte(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[inline]
fn decode_url_byte(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

pub fn encode(data: &[u8]) -> String {
    encode_with(data, STD_ALPHABET, true)
}

pub fn encode_url_nopad(data: &[u8]) -> String {
    encode_with(data, URL_ALPHABET, false)
}

pub fn decode(input: &str) -> Result<Vec<u8>, CryptoError> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|&b| !b.is_ascii_whitespace())
        .collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(CryptoError::InvalidInput);
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let num_chunks = chunks.len();
    for (i, chunk) in chunks.iter().enumerate() {
        let is_last = i + 1 == num_chunks;
        let c0 = decode_std_byte(chunk[0]).ok_or(CryptoError::InvalidInput)?;
        let c1 = decode_std_byte(chunk[1]).ok_or(CryptoError::InvalidInput)?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (c1 & 0x0F) != 0 {
                    return Err(CryptoError::InvalidInput);
                }
                let n = (u32::from(c0) << 18) | (u32::from(c1) << 12);
                out.push(((n >> 16) & 0xFF) as u8);
            }
            (b'=', _) => return Err(CryptoError::InvalidInput),
            (b2, b'=') if is_last => {
                let c2 = decode_std_byte(b2).ok_or(CryptoError::InvalidInput)?;
                if (c2 & 0x03) != 0 {
                    return Err(CryptoError::InvalidInput);
                }
                let n = (u32::from(c0) << 18) | (u32::from(c1) << 12) | (u32::from(c2) << 6);
                out.push(((n >> 16) & 0xFF) as u8);
                out.push(((n >> 8) & 0xFF) as u8);
            }
            (_, b'=') => return Err(CryptoError::InvalidInput),
            (b2, b3) => {
                let c2 = decode_std_byte(b2).ok_or(CryptoError::InvalidInput)?;
                let c3 = decode_std_byte(b3).ok_or(CryptoError::InvalidInput)?;
                let n = (u32::from(c0) << 18)
                    | (u32::from(c1) << 12)
                    | (u32::from(c2) << 6)
                    | u32::from(c3);
                out.push(((n >> 16) & 0xFF) as u8);
                out.push(((n >> 8) & 0xFF) as u8);
                out.push((n & 0xFF) as u8);
            }
        }
    }
    Ok(out)
}

pub fn decode_url_nopad(input: &str) -> Result<Vec<u8>, CryptoError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let rem_len = bytes.len() % 4;
    if rem_len == 1 {
        return Err(CryptoError::InvalidInput);
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3 + 2);
    let (chunks, rem) = bytes.as_chunks::<4>();
    for chunk in chunks {
        let c0 = decode_url_byte(chunk[0]).ok_or(CryptoError::InvalidInput)?;
        let c1 = decode_url_byte(chunk[1]).ok_or(CryptoError::InvalidInput)?;
        let c2 = decode_url_byte(chunk[2]).ok_or(CryptoError::InvalidInput)?;
        let c3 = decode_url_byte(chunk[3]).ok_or(CryptoError::InvalidInput)?;
        let n =
            (u32::from(c0) << 18) | (u32::from(c1) << 12) | (u32::from(c2) << 6) | u32::from(c3);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
        out.push((n & 0xFF) as u8);
    }
    match rem.len() {
        2 => {
            let c0 = decode_url_byte(rem[0]).ok_or(CryptoError::InvalidInput)?;
            let c1 = decode_url_byte(rem[1]).ok_or(CryptoError::InvalidInput)?;
            if (c1 & 0x0F) != 0 {
                return Err(CryptoError::InvalidInput);
            }
            let n = (u32::from(c0) << 18) | (u32::from(c1) << 12);
            out.push(((n >> 16) & 0xFF) as u8);
        }
        3 => {
            let c0 = decode_url_byte(rem[0]).ok_or(CryptoError::InvalidInput)?;
            let c1 = decode_url_byte(rem[1]).ok_or(CryptoError::InvalidInput)?;
            let c2 = decode_url_byte(rem[2]).ok_or(CryptoError::InvalidInput)?;
            if (c2 & 0x03) != 0 {
                return Err(CryptoError::InvalidInput);
            }
            let n = (u32::from(c0) << 18) | (u32::from(c1) << 12) | (u32::from(c2) << 6);
            out.push(((n >> 16) & 0xFF) as u8);
            out.push(((n >> 8) & 0xFF) as u8);
        }
        _ => {}
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rfc4648_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for &(raw, enc) in cases {
            assert_eq!(encode(raw), enc);
            assert_eq!(decode(enc).unwrap(), raw);
        }
    }

    #[test]
    fn test_base64_whitespace_and_errors() {
        assert_eq!(decode("Zm9v\nYmFy\r\n").unwrap(), b"foobar");
        assert!(decode("abc").is_err());
        assert!(decode("Zg==AAAA").is_err());
        assert!(decode("Zg=A").is_err());
        assert!(decode("Zh==").is_err());
        assert!(decode("Zm9=").is_err());
    }

    #[test]
    fn test_base64_url_nopad() {
        let data = [0xfb, 0xff, 0xfe, 0x00, 0x3f];
        let enc = encode_url_nopad(&data);
        assert!(!enc.contains('+'));
        assert!(!enc.contains('/'));
        assert!(!enc.contains('='));
        assert_eq!(enc, "-__-AD8");
        assert_eq!(decode_url_nopad(&enc).unwrap(), data);
        assert!(decode_url_nopad("a").is_err());
        assert!(decode_url_nopad("Zg==").is_err());
        assert!(decode_url_nopad("a+b/").is_err());
    }
}
