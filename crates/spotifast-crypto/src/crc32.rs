const IEEE_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

const OGG_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Reflected CRC-32/ISO-HDLC (IEEE 802.3), poly `0xEDB88320`, init `0xFFFFFFFF`, xorout `0xFFFFFFFF`.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ IEEE_TABLE[idx];
    }
    !crc
}

/// Unreflected CRC-32 used by Ogg pages (RFC 3533), poly `0x04C11DB7`, init `0`, xorout `0`.
pub fn crc32_ogg(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        let idx = (((crc >> 24) ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc << 8) ^ OGG_TABLE[idx];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32_ogg_bitwise(data: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in data {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ 0x04C1_1DB7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    #[test]
    fn test_crc32_ieee_standard_vectors() {
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32_ieee(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
    }

    #[test]
    fn test_crc32_ogg_standard_vectors() {
        assert_eq!(crc32_ogg(b""), 0x0000_0000);
        assert_eq!(crc32_ogg(b"123456789"), 0x89A1_897F);
        assert_eq!(
            crc32_ogg(b"OggS\x00\x02"),
            crc32_ogg_bitwise(b"OggS\x00\x02")
        );
        let sample: Vec<u8> = (0..=255).collect();
        assert_eq!(crc32_ogg(&sample), crc32_ogg_bitwise(&sample));
    }
}
