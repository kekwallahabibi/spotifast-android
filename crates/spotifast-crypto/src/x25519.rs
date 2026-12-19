use crate::{constant_time_eq, rand, CryptoError};

/// Field element mod `p = 2^255 - 19` stored in 5 radix-2^51 limbs.
#[derive(Clone, Copy)]
struct Fe([u64; 5]);

const MASK51: u64 = (1u64 << 51) - 1;
const A24: Fe = Fe([121665, 0, 0, 0, 0]);
const BASEPOINT: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 9;
    b
};

impl Fe {
    const ZERO: Fe = Fe([0, 0, 0, 0, 0]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    fn from_bytes(bytes: &[u8; 32]) -> Fe {
        let load8 = |i: usize| -> u64 {
            u64::from_le_bytes([
                bytes[i],
                bytes[i + 1],
                bytes[i + 2],
                bytes[i + 3],
                bytes[i + 4],
                bytes[i + 5],
                bytes[i + 6],
                bytes[i + 7],
            ])
        };
        let t0 = load8(0);
        let t1 = load8(8);
        let t2 = load8(16);
        let mut b3 = [0u8; 8];
        b3.copy_from_slice(&bytes[24..32]);
        b3[7] &= 0x7F; // RFC 7748: mask MSB of u-coordinate
        let t3 = u64::from_le_bytes(b3);

        Fe([
            t0 & MASK51,
            ((t0 >> 51) | (t1 << 13)) & MASK51,
            ((t1 >> 38) | (t2 << 26)) & MASK51,
            ((t2 >> 25) | (t3 << 39)) & MASK51,
            (t3 >> 12) & MASK51,
        ])
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut h = self.reduce();
        // Canonical reduction: compute h + 19 - 2^255
        let mut q = (h[0] + 19) >> 51;
        q = (h[1] + q) >> 51;
        q = (h[2] + q) >> 51;
        q = (h[3] + q) >> 51;
        q = (h[4] + q) >> 51;

        h[0] += 19 * q;
        let mut c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        h[4] &= MASK51;

        let mut out = [0u8; 32];
        let w0 = h[0] | (h[1] << 51);
        let w1 = (h[1] >> 13) | (h[2] << 38);
        let w2 = (h[2] >> 26) | (h[3] << 25);
        let w3 = (h[3] >> 39) | (h[4] << 12);
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out
    }

    #[inline]
    fn reduce(self) -> [u64; 5] {
        let mut h = self.0;
        let mut c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        c = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c * 19;
        c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        h
    }

    #[inline]
    fn add(self, rhs: Fe) -> Fe {
        Fe([
            self.0[0] + rhs.0[0],
            self.0[1] + rhs.0[1],
            self.0[2] + rhs.0[2],
            self.0[3] + rhs.0[3],
            self.0[4] + rhs.0[4],
        ])
    }

    #[inline]
    fn sub(self, rhs: Fe) -> Fe {
        // Add 2*p to prevent underflow (limbs may be up to ~2^52)
        const TWO_P0: u64 = 0x000F_FFFF_FFFF_FFDA;
        const TWO_P: u64 = 0x000F_FFFF_FFFF_FFFE;
        Fe([
            self.0[0] + TWO_P0 - rhs.0[0],
            self.0[1] + TWO_P - rhs.0[1],
            self.0[2] + TWO_P - rhs.0[2],
            self.0[3] + TWO_P - rhs.0[3],
            self.0[4] + TWO_P - rhs.0[4],
        ])
    }

    #[inline]
    fn mul(self, rhs: Fe) -> Fe {
        let a = self.0;
        let b = rhs.0;

        let b1_19 = u128::from(b[1] * 19);
        let b2_19 = u128::from(b[2] * 19);
        let b3_19 = u128::from(b[3] * 19);
        let b4_19 = u128::from(b[4] * 19);

        let a0 = u128::from(a[0]);
        let a1 = u128::from(a[1]);
        let a2 = u128::from(a[2]);
        let a3 = u128::from(a[3]);
        let a4 = u128::from(a[4]);

        let b0 = u128::from(b[0]);
        let b1 = u128::from(b[1]);
        let b2 = u128::from(b[2]);
        let b3 = u128::from(b[3]);
        let b4 = u128::from(b[4]);

        let mut t0 = a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19;
        let mut t1 = a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19;
        let mut t2 = a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19;
        let mut t3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19;
        let mut t4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;

        let mut c = t0 >> 51;
        t0 &= u128::from(MASK51);
        t1 += c;
        c = t1 >> 51;
        t1 &= u128::from(MASK51);
        t2 += c;
        c = t2 >> 51;
        t2 &= u128::from(MASK51);
        t3 += c;
        c = t3 >> 51;
        t3 &= u128::from(MASK51);
        t4 += c;
        c = t4 >> 51;
        t4 &= u128::from(MASK51);
        t0 += c * 19;
        c = t0 >> 51;
        t0 &= u128::from(MASK51);
        t1 += c;

        Fe([t0 as u64, t1 as u64, t2 as u64, t3 as u64, t4 as u64])
    }

    #[inline]
    fn square(self) -> Fe {
        self.mul(self)
    }

    fn invert(self) -> Fe {
        // Fermat's little theorem: self^(2^255 - 21) mod p
        let exp_p_minus_2 = [
            0xEB, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0x7F,
        ];
        let mut res = Fe::ONE;
        let base = self;
        for byte_idx in (0..32).rev() {
            let byte = exp_p_minus_2[byte_idx];
            for bit_idx in (0..8).rev() {
                res = res.square();
                if ((byte >> bit_idx) & 1) != 0 {
                    res = res.mul(base);
                }
            }
        }
        res
    }
}

#[inline]
fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = swap.wrapping_neg();
    for i in 0..5 {
        let t = mask & (a.0[i] ^ b.0[i]);
        a.0[i] ^= t;
        b.0[i] ^= t;
    }
}

/// RFC 7748 X25519 scalar multiplication on Curve25519.
pub fn x25519(mut scalar: [u8; 32], point: [u8; 32]) -> [u8; 32] {
    scalar[0] &= 248;
    scalar[31] &= 127;
    scalar[31] |= 64;

    let x1 = Fe::from_bytes(&point);
    let mut x2 = Fe::ONE;
    let mut z2 = Fe::ZERO;
    let mut x3 = x1;
    let mut z3 = Fe::ONE;
    let mut swap = 0u64;

    for t in (0..255).rev() {
        let kt = u64::from((scalar[t >> 3] >> (t & 7)) & 1);
        swap ^= kt;
        cswap(swap, &mut x2, &mut x3);
        cswap(swap, &mut z2, &mut z3);
        swap = kt;

        let a = x2.add(z2);
        let aa = a.square();
        let b = x2.sub(z2);
        let bb = b.square();
        let e = aa.sub(bb);
        let c = x3.add(z3);
        let d = x3.sub(z3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x3 = da.add(cb).square();
        z3 = x1.mul(da.sub(cb).square());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(A24.mul(e)));
    }

    cswap(swap, &mut x2, &mut x3);
    cswap(swap, &mut z2, &mut z3);

    x2.mul(z2.invert()).to_bytes()
}

/// Computes `X25519(scalar, 9)`.
pub fn x25519_basepoint(scalar: [u8; 32]) -> [u8; 32] {
    x25519(scalar, BASEPOINT)
}

#[derive(Clone)]
pub struct X25519Keypair {
    secret: [u8; 32],
    pub public: [u8; 32],
}

impl X25519Keypair {
    pub fn generate() -> Self {
        let mut secret = rand::random_bytes::<32>().expect("failed to read /dev/urandom");
        secret[0] &= 248;
        secret[31] &= 127;
        secret[31] |= 64;
        let public = x25519_basepoint(secret);
        Self { secret, public }
    }

    pub fn diffie_hellman(&self, peer_pub: [u8; 32]) -> Result<[u8; 32], CryptoError> {
        let shared = x25519(self.secret, peer_pub);
        if constant_time_eq(&shared, &[0u8; 32]) {
            return Err(CryptoError::InvalidKey);
        }
        Ok(shared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(s: &str) -> [u8; 32] {
        let b = s.as_bytes();
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] =
                u8::from_str_radix(std::str::from_utf8(&b[i * 2..i * 2 + 2]).unwrap(), 16).unwrap();
        }
        out
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn test_rfc7748_vectors() {
        // Test Vector 1
        let s1 = from_hex("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4");
        let u1 = from_hex("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c");
        assert_eq!(
            to_hex(&x25519(s1, u1)),
            "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552"
        );

        // Test Vector 2
        let s2 = from_hex("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d");
        let u2 = from_hex("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493");
        assert_eq!(
            to_hex(&x25519(s2, u2)),
            "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957"
        );
    }

    #[test]
    fn test_rfc7748_dh_alice_bob() {
        let a_priv = from_hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let b_priv = from_hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        let a_pub = x25519_basepoint(a_priv);
        let b_pub = x25519_basepoint(b_priv);
        assert_eq!(
            to_hex(&a_pub),
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        );
        assert_eq!(
            to_hex(&b_pub),
            "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"
        );
        let s1 = x25519(a_priv, b_pub);
        let s2 = x25519(b_priv, a_pub);
        assert_eq!(s1, s2);
        assert_eq!(
            to_hex(&s1),
            "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
        );
    }

    #[test]
    fn test_keypair_and_low_order_rejection() {
        let a = X25519Keypair::generate();
        let b = X25519Keypair::generate();
        assert_eq!(
            a.diffie_hellman(b.public).unwrap(),
            b.diffie_hellman(a.public).unwrap()
        );
        assert_eq!(a.diffie_hellman([0u8; 32]), Err(CryptoError::InvalidKey));
    }
}
