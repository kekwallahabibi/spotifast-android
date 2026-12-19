use crate::constant_time_eq;

const N: usize = 16;
const FOLD: usize = N;
const INITKONST: u32 = 0x6996_c53a;
const KEYP: usize = 13;

/// Greg Rose / Spotify Shannon stream cipher with integrated 32-bit CRC MAC.
#[derive(Clone)]
pub struct Shannon {
    r: [u32; N],
    crc: [u32; N],
    init_r: [u32; N],
    konst: u32,
    sbuf: u32,
    mbuf: u32,
    nbuf: usize,
}

#[inline]
fn sbox1(mut w: u32) -> u32 {
    w ^= w.rotate_left(5) | w.rotate_left(7);
    w ^= w.rotate_left(19) | w.rotate_left(22);
    w
}

#[inline]
fn sbox2(mut w: u32) -> u32 {
    w ^= w.rotate_left(7) | w.rotate_left(22);
    w ^= w.rotate_left(5) | w.rotate_left(19);
    w
}

impl Shannon {
    /// Initializes a Shannon cipher instance with the given key bytes.
    pub fn new(key: &[u8]) -> Self {
        let mut s = Self {
            r: [0; N],
            crc: [0; N],
            init_r: [0; N],
            konst: INITKONST,
            sbuf: 0,
            mbuf: 0,
            nbuf: 0,
        };
        s.init_state();
        s.load_key(key);
        s.gen_konst();
        s.save_state();
        s.nbuf = 0;
        s
    }

    fn init_state(&mut self) {
        self.r[0] = 1;
        self.r[1] = 1;
        for i in 2..N {
            self.r[i] = self.r[i - 1].wrapping_add(self.r[i - 2]);
        }
        self.konst = INITKONST;
    }

    fn save_state(&mut self) {
        self.init_r = self.r;
    }

    fn reload_state(&mut self) {
        self.r = self.init_r;
    }

    #[inline]
    fn gen_konst(&mut self) {
        self.konst = self.r[0];
    }

    #[inline]
    fn add_key(&mut self, k: u32) {
        self.r[KEYP] ^= k;
    }

    fn cycle(&mut self) {
        let mut t = self.r[12] ^ self.r[13] ^ self.konst;
        t = sbox1(t) ^ self.r[0].rotate_left(1);
        for i in 0..N - 1 {
            self.r[i] = self.r[i + 1];
        }
        self.r[N - 1] = t;
        t = sbox2(self.r[2] ^ self.r[15]);
        self.r[0] ^= t;
        self.sbuf = t ^ self.r[8] ^ self.r[12];
    }

    fn crc_func(&mut self, i: u32) {
        let t = self.crc[0] ^ self.crc[2] ^ self.crc[15] ^ i;
        for j in 0..N - 1 {
            self.crc[j] = self.crc[j + 1];
        }
        self.crc[N - 1] = t;
    }

    #[inline]
    fn mac_func(&mut self, i: u32) {
        self.crc_func(i);
        self.r[KEYP] ^= i;
    }

    fn diffuse(&mut self) {
        for _ in 0..FOLD {
            self.cycle();
        }
    }

    fn load_key(&mut self, key: &[u8]) {
        let (chunks, rem) = key.as_chunks::<4>();
        for chunk in chunks {
            let k = u32::from_le_bytes(*chunk);
            self.add_key(k);
            self.cycle();
        }
        if !rem.is_empty() {
            let mut x = 0u32;
            for (j, &b) in rem.iter().enumerate() {
                x |= u32::from(b) << (j * 8);
            }
            self.add_key(x);
            self.cycle();
        }
        self.add_key(key.len() as u32);
        self.cycle();
        self.crc = self.r;
        self.diffuse();
        for i in 0..N {
            self.r[i] ^= self.crc[i];
        }
    }

    /// Loads a 32-bit big-endian packet nonce (Spotify AP framing convention).
    pub fn nonce(&mut self, nonce: u32) {
        self.nonce_bytes(&nonce.to_be_bytes());
    }

    /// Loads an arbitrary byte-slice nonce.
    pub fn nonce_bytes(&mut self, nonce: &[u8]) {
        self.reload_state();
        self.konst = INITKONST;
        self.load_key(nonce);
        self.gen_konst();
        self.nbuf = 0;
        self.mbuf = 0;
    }

    /// Encrypts `buf` in place and accumulates plaintext into the MAC.
    pub fn encrypt(&mut self, mut buf: &mut [u8]) {
        if self.nbuf != 0 {
            while self.nbuf != 0 && !buf.is_empty() {
                self.mbuf ^= u32::from(buf[0]) << (32 - self.nbuf);
                buf[0] ^= ((self.sbuf >> (32 - self.nbuf)) & 0xFF) as u8;
                buf = &mut buf[1..];
                self.nbuf -= 8;
            }
            if self.nbuf != 0 {
                return;
            }
            self.mac_func(self.mbuf);
        }

        while buf.len() >= 4 {
            self.cycle();
            let mut t = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            self.mac_func(t);
            t ^= self.sbuf;
            buf[..4].copy_from_slice(&t.to_le_bytes());
            buf = &mut buf[4..];
        }

        if !buf.is_empty() {
            self.cycle();
            self.mbuf = 0;
            self.nbuf = 32;
            while !buf.is_empty() {
                self.mbuf ^= u32::from(buf[0]) << (32 - self.nbuf);
                buf[0] ^= ((self.sbuf >> (32 - self.nbuf)) & 0xFF) as u8;
                buf = &mut buf[1..];
                self.nbuf -= 8;
            }
        }
    }

    /// Decrypts `buf` in place and accumulates recovered plaintext into the MAC.
    pub fn decrypt(&mut self, mut buf: &mut [u8]) {
        if self.nbuf != 0 {
            while self.nbuf != 0 && !buf.is_empty() {
                buf[0] ^= ((self.sbuf >> (32 - self.nbuf)) & 0xFF) as u8;
                self.mbuf ^= u32::from(buf[0]) << (32 - self.nbuf);
                buf = &mut buf[1..];
                self.nbuf -= 8;
            }
            if self.nbuf != 0 {
                return;
            }
            self.mac_func(self.mbuf);
        }

        while buf.len() >= 4 {
            self.cycle();
            let t = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) ^ self.sbuf;
            self.mac_func(t);
            buf[..4].copy_from_slice(&t.to_le_bytes());
            buf = &mut buf[4..];
        }

        if !buf.is_empty() {
            self.cycle();
            self.mbuf = 0;
            self.nbuf = 32;
            while !buf.is_empty() {
                buf[0] ^= ((self.sbuf >> (32 - self.nbuf)) & 0xFF) as u8;
                self.mbuf ^= u32::from(buf[0]) << (32 - self.nbuf);
                buf = &mut buf[1..];
                self.nbuf -= 8;
            }
        }
    }

    /// Finalizes the MAC and writes `mac.len()` tag bytes into `mac`.
    pub fn finish(&mut self, mac: &mut [u8]) {
        if self.nbuf != 0 {
            self.mac_func(self.mbuf);
        }
        self.cycle();
        self.add_key(INITKONST ^ ((self.nbuf as u32) << 3));
        self.nbuf = 0;
        for i in 0..N {
            self.r[i] ^= self.crc[i];
        }
        self.diffuse();
        let mut out = mac;
        while out.len() >= 4 {
            self.cycle();
            out[..4].copy_from_slice(&self.sbuf.to_le_bytes());
            out = &mut out[4..];
        }
        if !out.is_empty() {
            self.cycle();
            for (i, b) in out.iter_mut().enumerate() {
                *b = ((self.sbuf >> (i * 8)) & 0xFF) as u8;
            }
        }
    }

    /// Finalizes the MAC and compares it in constant time with `mac`.
    pub fn check_mac(&mut self, mac: &[u8]) -> bool {
        let mut expected = vec![0u8; mac.len()];
        self.finish(&mut expected);
        constant_time_eq(&expected, mac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn test_shannon_roundtrip_and_chunking() {
        let key = b"test key 1234567890";
        let plaintext = b"Spotify AP Shannon packet payload test with odd length!";

        let mut enc = Shannon::new(key);
        enc.nonce(42);
        let mut ct = plaintext.to_vec();
        enc.encrypt(&mut ct);
        assert_ne!(ct, plaintext);
        let mut mac = [0u8; 4];
        enc.finish(&mut mac);

        // Single-shot decrypt & check_mac
        let mut dec = Shannon::new(key);
        dec.nonce(42);
        let mut recovered = ct.clone();
        dec.decrypt(&mut recovered);
        assert_eq!(recovered, plaintext);
        assert!(dec.check_mac(&mac));

        // Chunked (1-byte, 3-byte, 7-byte) encrypt produces identical ciphertext & MAC
        let mut enc_chunked = Shannon::new(key);
        enc_chunked.nonce(42);
        let mut ct_chunked = plaintext.to_vec();
        let mut pos = 0;
        for step in [1usize, 3, 2, 5, 7, 1, 4, 100] {
            if pos >= ct_chunked.len() {
                break;
            }
            let end = (pos + step).min(ct_chunked.len());
            enc_chunked.encrypt(&mut ct_chunked[pos..end]);
            pos = end;
        }
        assert_eq!(ct_chunked, ct);
        assert!(enc_chunked.check_mac(&mac));

        // Tampered ciphertext fails MAC check
        let mut bad_ct = ct.clone();
        bad_ct[5] ^= 0x01;
        let mut dec_bad = Shannon::new(key);
        dec_bad.nonce(42);
        dec_bad.decrypt(&mut bad_ct);
        assert!(!dec_bad.check_mac(&mac));
    }

    #[test]
    fn test_shannon_nonce_separation_and_determinism() {
        let key = [0x11u8; 32];
        let mut s1 = Shannon::new(&key);
        let mut s2 = Shannon::new(&key);
        s1.nonce(0);
        s2.nonce(1);
        let mut b1 = [0u8; 32];
        let mut b2 = [0u8; 32];
        s1.encrypt(&mut b1);
        s2.encrypt(&mut b2);
        assert_ne!(b1, b2);

        // Re-nonce resets state identically
        s2.nonce(0);
        let mut b3 = [0u8; 32];
        s2.encrypt(&mut b3);
        assert_eq!(b1, b3);
    }

    #[test]
    fn test_shannon_empty_and_short_messages() {
        let key = b"shortkey";
        for len in 0..=17 {
            let msg: Vec<u8> = (0..len).map(|i| (i * 37) as u8).collect();
            let mut enc = Shannon::new(key);
            enc.nonce(len as u32);
            let mut ct = msg.clone();
            enc.encrypt(&mut ct);
            let mut mac = [0u8; 16];
            enc.finish(&mut mac);

            let mut dec = Shannon::new(key);
            dec.nonce(len as u32);
            dec.decrypt(&mut ct);
            assert_eq!(ct, msg);
            assert!(dec.check_mac(&mac), "len={len} mac={}", to_hex(&mac));
        }
    }
}
