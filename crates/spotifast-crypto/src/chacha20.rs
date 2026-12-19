use crate::{constant_time_eq, CryptoError};

#[inline]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut initial = [0u32; 16];
    initial[0] = 0x6170_7865;
    initial[1] = 0x3320_646e;
    initial[2] = 0x7962_2d32;
    initial[3] = 0x6b20_6574;
    for i in 0..8 {
        initial[4 + i] =
            u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    }
    initial[12] = counter;
    for i in 0..3 {
        initial[13 + i] = u32::from_le_bytes([
            nonce[i * 4],
            nonce[i * 4 + 1],
            nonce[i * 4 + 2],
            nonce[i * 4 + 3],
        ]);
    }

    let mut state = initial;
    for _ in 0..10 {
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = state[i].wrapping_add(initial[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn chacha20_xor(key: &[u8; 32], mut counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    for chunk in data.chunks_mut(64) {
        let ks = chacha20_block(key, counter, nonce);
        for (b, &k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= k;
        }
        counter = counter.wrapping_add(1);
    }
}

struct Poly1305 {
    r: [u64; 5],
    s: [u64; 4],
    h: [u64; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let mut rb = [0u8; 16];
        rb.copy_from_slice(&key[..16]);
        // Clamp r per RFC 8439 §2.5
        rb[3] &= 15;
        rb[7] &= 15;
        rb[11] &= 15;
        rb[15] &= 15;
        rb[4] &= 252;
        rb[8] &= 252;
        rb[12] &= 252;

        let t0 = u64::from(u32::from_le_bytes([rb[0], rb[1], rb[2], rb[3]]));
        let t1 = u64::from(u32::from_le_bytes([rb[4], rb[5], rb[6], rb[7]]));
        let t2 = u64::from(u32::from_le_bytes([rb[8], rb[9], rb[10], rb[11]]));
        let t3 = u64::from(u32::from_le_bytes([rb[12], rb[13], rb[14], rb[15]]));

        let r = [
            t0 & 0x3ff_ffff,
            ((t0 >> 26) | (t1 << 6)) & 0x3ff_ffff,
            ((t1 >> 20) | (t2 << 12)) & 0x3ff_ffff,
            ((t2 >> 14) | (t3 << 18)) & 0x3ff_ffff,
            (t3 >> 8) & 0x3ff_ffff,
        ];

        let s = [
            u64::from(u32::from_le_bytes([key[16], key[17], key[18], key[19]])),
            u64::from(u32::from_le_bytes([key[20], key[21], key[22], key[23]])),
            u64::from(u32::from_le_bytes([key[24], key[25], key[26], key[27]])),
            u64::from(u32::from_le_bytes([key[28], key[29], key[30], key[31]])),
        ];

        Self {
            r,
            s,
            h: [0; 5],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    fn process_block(&mut self, block: &[u8; 16], final_byte: u64) {
        let t0 = u64::from(u32::from_le_bytes([block[0], block[1], block[2], block[3]]));
        let t1 = u64::from(u32::from_le_bytes([block[4], block[5], block[6], block[7]]));
        let t2 = u64::from(u32::from_le_bytes([
            block[8], block[9], block[10], block[11],
        ]));
        let t3 = u64::from(u32::from_le_bytes([
            block[12], block[13], block[14], block[15],
        ]));

        let h0 = u128::from(self.h[0] + (t0 & 0x3ff_ffff));
        let h1 = u128::from(self.h[1] + (((t0 >> 26) | (t1 << 6)) & 0x3ff_ffff));
        let h2 = u128::from(self.h[2] + (((t1 >> 20) | (t2 << 12)) & 0x3ff_ffff));
        let h3 = u128::from(self.h[3] + (((t2 >> 14) | (t3 << 18)) & 0x3ff_ffff));
        let h4 = u128::from(self.h[4] + (t3 >> 8) + (final_byte << 24));

        let r0 = u128::from(self.r[0]);
        let r1 = u128::from(self.r[1]);
        let r2 = u128::from(self.r[2]);
        let r3 = u128::from(self.r[3]);
        let r4 = u128::from(self.r[4]);

        let s1 = r1 * 5;
        let s2 = r2 * 5;
        let s3 = r3 * 5;
        let s4 = r4 * 5;

        let mut d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        d0 &= 0x3ff_ffff;
        d1 += c;
        c = d1 >> 26;
        d1 &= 0x3ff_ffff;
        d2 += c;
        c = d2 >> 26;
        d2 &= 0x3ff_ffff;
        d3 += c;
        c = d3 >> 26;
        d3 &= 0x3ff_ffff;
        d4 += c;
        c = d4 >> 26;
        d4 &= 0x3ff_ffff;
        d0 += c * 5;
        c = d0 >> 26;
        d0 &= 0x3ff_ffff;
        d1 += c;

        self.h = [d0 as u64, d1 as u64, d2 as u64, d3 as u64, d4 as u64];
    }

    fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let blk = self.buf;
                self.process_block(&blk, 1);
                self.buf_len = 0;
            }
        }
        while data.len() >= 16 {
            let mut blk = [0u8; 16];
            blk.copy_from_slice(&data[..16]);
            self.process_block(&blk, 1);
            data = &data[16..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn update_pad16(&mut self, data: &[u8]) {
        self.update(data);
        let rem = data.len() % 16;
        if rem != 0 {
            let zeros = [0u8; 16];
            self.update(&zeros[..16 - rem]);
        }
    }

    fn finalize(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let mut blk = [0u8; 16];
            blk[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            blk[self.buf_len] = 1;
            self.process_block(&blk, 0);
        }

        // Fully reduce h mod (2^130 - 5)
        let mut h = self.h;
        let mut c = h[1] >> 26;
        h[1] &= 0x3ff_ffff;
        h[2] += c;
        c = h[2] >> 26;
        h[2] &= 0x3ff_ffff;
        h[3] += c;
        c = h[3] >> 26;
        h[3] &= 0x3ff_ffff;
        h[4] += c;
        c = h[4] >> 26;
        h[4] &= 0x3ff_ffff;
        h[0] += c * 5;
        c = h[0] >> 26;
        h[0] &= 0x3ff_ffff;
        h[1] += c;

        // Compute h - p = h + 5 - 2^130
        let mut g = [0u64; 5];
        let mut gc = 5u64;
        for i in 0..4 {
            let sum = h[i] + gc;
            g[i] = sum & 0x3ff_ffff;
            gc = sum >> 26;
        }
        g[4] = (h[4] + gc).wrapping_sub(1 << 26);

        // Select g if h >= p (MSB of g[4] is 0)
        let mask = (g[4] >> 63).wrapping_sub(1); // all 1s if h >= p, else 0
        for i in 0..5 {
            h[i] = (h[i] & !mask) | (g[i] & mask);
        }

        // Pack into 4x 32-bit limbs
        let f0 = (h[0] | (h[1] << 26)) & 0xffff_ffff;
        let f1 = ((h[1] >> 6) | (h[2] << 20)) & 0xffff_ffff;
        let f2 = ((h[2] >> 12) | (h[3] << 14)) & 0xffff_ffff;
        let f3 = ((h[3] >> 18) | (h[4] << 8)) & 0xffff_ffff;

        // Add s mod 2^128
        let mut acc = f0 + self.s[0];
        let o0 = acc as u32;
        acc = (acc >> 32) + f1 + self.s[1];
        let o1 = acc as u32;
        acc = (acc >> 32) + f2 + self.s[2];
        let o2 = acc as u32;
        acc = (acc >> 32) + f3 + self.s[3];
        let o3 = acc as u32;

        let mut tag = [0u8; 16];
        tag[0..4].copy_from_slice(&o0.to_le_bytes());
        tag[4..8].copy_from_slice(&o1.to_le_bytes());
        tag[8..12].copy_from_slice(&o2.to_le_bytes());
        tag[12..16].copy_from_slice(&o3.to_le_bytes());
        tag
    }
}

fn poly1305_aead_tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&block0[..32]);
    let mut mac = Poly1305::new(&otk);
    mac.update_pad16(aad);
    mac.update_pad16(ct);
    mac.update(&(aad.len() as u64).to_le_bytes());
    mac.update(&(ct.len() as u64).to_le_bytes());
    mac.finalize()
}

pub fn chacha20_poly1305_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let mut ct = plaintext.to_vec();
    chacha20_xor(key, 1, nonce, &mut ct);
    let tag = poly1305_aead_tag(key, nonce, aad, &ct);
    (ct, tag)
}

pub fn chacha20_poly1305_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>, CryptoError> {
    let expected = poly1305_aead_tag(key, nonce, aad, ciphertext);
    if !constant_time_eq(&expected, tag) {
        return Err(CryptoError::InvalidTag);
    }
    let mut pt = ciphertext.to_vec();
    chacha20_xor(key, 1, nonce, &mut pt);
    Ok(pt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        (0..b.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(std::str::from_utf8(&b[i..i + 2]).unwrap(), 16).unwrap())
            .collect()
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn test_rfc8439_chacha20_poly1305() {
        let key: [u8; 32] = from_hex(
            "808182838485868788898a8b8c8d8e8f\
             909192939495969798999a9b9c9d9e9f",
        )
        .try_into()
        .unwrap();
        let nonce: [u8; 12] = from_hex("070000004041424344454647").try_into().unwrap();
        let aad = from_hex("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct = from_hex(
            "d31a8d34648e60db7b86afbc53ef7ec2\
             a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b\
             1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58\
             fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b\
             6116",
        );

        let (ct, tag) = chacha20_poly1305_encrypt(&key, &nonce, &aad, plaintext);
        assert_eq!(ct, expected_ct);
        assert_eq!(to_hex(&tag), "1ae10b594f09e26a7e902ecbd0600691");

        let pt = chacha20_poly1305_decrypt(&key, &nonce, &aad, &ct, &tag).unwrap();
        assert_eq!(pt, plaintext);

        let mut bad_tag = tag;
        bad_tag[15] ^= 0x80;
        assert_eq!(
            chacha20_poly1305_decrypt(&key, &nonce, &aad, &ct, &bad_tag),
            Err(CryptoError::InvalidTag)
        );
    }

    #[test]
    fn test_rfc8439_poly1305_standalone() {
        let key: [u8; 32] = from_hex(
            "85d6be7857556d337f4452fe42d506a8\
             0103808afb0db2fd4abff6af4149f51b",
        )
        .try_into()
        .unwrap();
        let mut mac = Poly1305::new(&key);
        mac.update(b"Cryptographic Forum Research Group");
        assert_eq!(to_hex(&mac.finalize()), "a8061dc1305136c6c22b8baf0c0127a9");
    }
}
