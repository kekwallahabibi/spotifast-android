use crate::bigint::BigUint;
use crate::sha256::sha256;

const P_BYTES: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
];

const B_BYTES: [u8; 32] = [
    0x5A, 0xC6, 0x35, 0xD8, 0xAA, 0x3A, 0x93, 0xE7, 0xB3, 0xEB, 0xBD, 0x55, 0x76, 0x98, 0x86, 0xBC,
    0x65, 0x1D, 0x06, 0xB0, 0xCC, 0x53, 0xB0, 0xF6, 0x3B, 0xCE, 0x3C, 0x3E, 0x27, 0xD2, 0x60, 0x4B,
];

const N_BYTES: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63, 0x25, 0x51,
];

const GX_BYTES: [u8; 32] = [
    0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47, 0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4, 0x40, 0xF2,
    0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0, 0xF4, 0xA1, 0x39, 0x45, 0xD8, 0x98, 0xC2, 0x96,
];

const GY_BYTES: [u8; 32] = [
    0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B, 0x8E, 0xE7, 0xEB, 0x4A, 0x7C, 0x0F, 0x9E, 0x16,
    0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE, 0xCB, 0xB6, 0x40, 0x68, 0x37, 0xBF, 0x51, 0xF5,
];

struct Curve {
    p: BigUint,
}

#[derive(Clone)]
struct JacobianPoint {
    x: BigUint,
    y: BigUint,
    z: BigUint,
}

impl JacobianPoint {
    fn infinity() -> Self {
        Self {
            x: BigUint::zero(),
            y: BigUint::one(),
            z: BigUint::zero(),
        }
    }

    fn from_affine(x: BigUint, y: BigUint) -> Self {
        Self {
            x,
            y,
            z: BigUint::one(),
        }
    }

    fn is_infinity(&self) -> bool {
        self.z.is_zero()
    }
}

impl Curve {
    fn p256() -> Self {
        Self {
            p: BigUint::from_bytes_be(&P_BYTES),
        }
    }

    fn is_on_curve(&self, x: &BigUint, y: &BigUint) -> bool {
        if x >= &self.p || y >= &self.p {
            return false;
        }
        let b = BigUint::from_bytes_be(&B_BYTES);
        let lhs = y.mul_mod(y, &self.p);
        let x2 = x.mul_mod(x, &self.p);
        let x3 = x2.mul_mod(x, &self.p);
        // a = -3 (mod p), so x^3 - 3x + b
        let three_x = x.mul_u64_mod(3, &self.p);
        let rhs = x3.sub_mod(&three_x, &self.p).add_mod(&b, &self.p);
        lhs == rhs
    }

    /// Jacobian doubling for short Weierstrass curve with `a = -3` (P-256).
    fn double(&self, pt: &JacobianPoint) -> JacobianPoint {
        if pt.is_infinity() || pt.y.is_zero() {
            return JacobianPoint::infinity();
        }
        let p = &self.p;
        let z2 = pt.z.mul_mod(&pt.z, p);
        let x_minus_z2 = pt.x.sub_mod(&z2, p);
        let x_plus_z2 = pt.x.add_mod(&z2, p);
        // M = 3 * (X - Z^2) * (X + Z^2)
        let m = x_minus_z2.mul_mod(&x_plus_z2, p).mul_u64_mod(3, p);
        let y2 = pt.y.mul_mod(&pt.y, p);
        // S = 4 * X * Y^2
        let s = pt.x.mul_mod(&y2, p).mul_u64_mod(4, p);
        let two_s = s.add_mod(&s, p);
        // X3 = M^2 - 2*S
        let x3 = m.mul_mod(&m, p).sub_mod(&two_s, p);
        // Y3 = M * (S - X3) - 8 * Y^4
        let y4 = y2.mul_mod(&y2, p);
        let eight_y4 = y4.mul_u64_mod(8, p);
        let y3 = m.mul_mod(&s.sub_mod(&x3, p), p).sub_mod(&eight_y4, p);
        // Z3 = 2 * Y * Z
        let z3 = pt.y.mul_mod(&pt.z, p).mul_u64_mod(2, p);
        JacobianPoint {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn add(&self, a: &JacobianPoint, b: &JacobianPoint) -> JacobianPoint {
        if a.is_infinity() {
            return b.clone();
        }
        if b.is_infinity() {
            return a.clone();
        }
        let p = &self.p;
        let z1z1 = a.z.mul_mod(&a.z, p);
        let z2z2 = b.z.mul_mod(&b.z, p);
        let u1 = a.x.mul_mod(&z2z2, p);
        let u2 = b.x.mul_mod(&z1z1, p);
        let s1 = a.y.mul_mod(&b.z, p).mul_mod(&z2z2, p);
        let s2 = b.y.mul_mod(&a.z, p).mul_mod(&z1z1, p);

        if u1 == u2 {
            if s1 == s2 {
                return self.double(a);
            }
            return JacobianPoint::infinity();
        }

        let h = u2.sub_mod(&u1, p);
        let h2 = h.mul_mod(&h, p);
        let h3 = h2.mul_mod(&h, p);
        let r = s2.sub_mod(&s1, p);
        let u1h2 = u1.mul_mod(&h2, p);
        let two_u1h2 = u1h2.add_mod(&u1h2, p);

        let x3 = r.mul_mod(&r, p).sub_mod(&h3, p).sub_mod(&two_u1h2, p);
        let y3 = r
            .mul_mod(&u1h2.sub_mod(&x3, p), p)
            .sub_mod(&s1.mul_mod(&h3, p), p);
        let z3 = a.z.mul_mod(&b.z, p).mul_mod(&h, p);
        JacobianPoint {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    #[cfg(test)]
    fn scalar_mul(&self, k: &BigUint, pt: &JacobianPoint) -> JacobianPoint {
        let mut res = JacobianPoint::infinity();
        let bits = k.bit_len();
        for i in (0..bits).rev() {
            res = self.double(&res);
            if k.get_bit(i) {
                res = self.add(&res, pt);
            }
        }
        res
    }

    /// Computes `u1 * G + u2 * Q` using Shamir's trick for ~2x speedup.
    fn shamir_mul(
        &self,
        u1: &BigUint,
        g: &JacobianPoint,
        u2: &BigUint,
        q: &JacobianPoint,
    ) -> JacobianPoint {
        let gq = self.add(g, q);
        let mut res = JacobianPoint::infinity();
        let bits = u1.bit_len().max(u2.bit_len());
        for i in (0..bits).rev() {
            res = self.double(&res);
            match (u1.get_bit(i), u2.get_bit(i)) {
                (true, false) => res = self.add(&res, g),
                (false, true) => res = self.add(&res, q),
                (true, true) => res = self.add(&res, &gq),
                (false, false) => {}
            }
        }
        res
    }
}

/// Verifies an ECDSA signature `(r, s)` over SHA-256(`msg`) using NIST P-256 (`secp256r1`).
/// `pubkey_uncompressed_65` must be a 65-byte uncompressed SEC1 point (`0x04 || X || Y`).
pub fn verify_ecdsa_p256_sha256(
    pubkey_uncompressed_65: &[u8],
    msg: &[u8],
    r: &[u8],
    s: &[u8],
) -> bool {
    if pubkey_uncompressed_65.len() != 65 || pubkey_uncompressed_65[0] != 0x04 {
        return false;
    }
    let curve = Curve::p256();
    let n = BigUint::from_bytes_be(&N_BYTES);

    let r_int = BigUint::from_bytes_be(r);
    let s_int = BigUint::from_bytes_be(s);
    if r_int.is_zero() || r_int >= n || s_int.is_zero() || s_int >= n {
        return false;
    }

    let qx = BigUint::from_bytes_be(&pubkey_uncompressed_65[1..33]);
    let qy = BigUint::from_bytes_be(&pubkey_uncompressed_65[33..65]);
    if !curve.is_on_curve(&qx, &qy) {
        return false;
    }

    let z = BigUint::from_bytes_be(&sha256(msg)).rem(&n);
    let Some(w) = s_int.modinv(&n) else {
        return false;
    };
    let u1 = z.mul_mod(&w, &n);
    let u2 = r_int.mul_mod(&w, &n);

    let g = JacobianPoint::from_affine(
        BigUint::from_bytes_be(&GX_BYTES),
        BigUint::from_bytes_be(&GY_BYTES),
    );
    let q = JacobianPoint::from_affine(qx, qy);
    let pt = curve.shamir_mul(&u1, &g, &u2, &q);
    if pt.is_infinity() {
        return false;
    }

    let z2 = pt.z.mul_mod(&pt.z, &curve.p);
    let Some(z2_inv) = z2.modinv(&curve.p) else {
        return false;
    };
    let x1 = pt.x.mul_mod(&z2_inv, &curve.p);
    x1.rem(&n) == r_int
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

    fn sign_for_test(d: &BigUint, k: &BigUint, msg: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let curve = Curve::p256();
        let n = BigUint::from_bytes_be(&N_BYTES);
        let g = JacobianPoint::from_affine(
            BigUint::from_bytes_be(&GX_BYTES),
            BigUint::from_bytes_be(&GY_BYTES),
        );

        let to_affine = |pt: &JacobianPoint| -> (BigUint, BigUint) {
            let z2 = pt.z.mul_mod(&pt.z, &curve.p);
            let z3 = z2.mul_mod(&pt.z, &curve.p);
            let x = pt.x.mul_mod(&z2.modinv(&curve.p).unwrap(), &curve.p);
            let y = pt.y.mul_mod(&z3.modinv(&curve.p).unwrap(), &curve.p);
            (x, y)
        };

        let (qx, qy) = to_affine(&curve.scalar_mul(d, &g));
        let mut pubkey = vec![0x04];
        pubkey.extend_from_slice(&qx.to_bytes_be_padded(32));
        pubkey.extend_from_slice(&qy.to_bytes_be_padded(32));

        let (kx, _) = to_affine(&curve.scalar_mul(k, &g));
        let r = kx.rem(&n);
        let z = BigUint::from_bytes_be(&sha256(msg)).rem(&n);
        let k_inv = k.modinv(&n).unwrap();
        let s = k_inv.mul_mod(&z.add_mod(&r.mul_mod(d, &n), &n), &n);

        (pubkey, r.to_bytes_be_padded(32), s.to_bytes_be_padded(32))
    }

    #[test]
    fn test_p256_generator_on_curve() {
        let curve = Curve::p256();
        let gx = BigUint::from_bytes_be(&GX_BYTES);
        let gy = BigUint::from_bytes_be(&GY_BYTES);
        assert!(curve.is_on_curve(&gx, &gy));
        assert!(!curve.is_on_curve(&gx, &gy.add(&BigUint::one())));

        // n * G == infinity
        let n = BigUint::from_bytes_be(&N_BYTES);
        let g = JacobianPoint::from_affine(gx, gy);
        assert!(curve.scalar_mul(&n, &g).is_infinity());
    }

    #[test]
    fn test_rfc6979_p256_sha256_vector() {
        // RFC 6979 A.2.5 (P-256, SHA-256, message = "sample")
        let pubkey = from_hex(
            "04\
             60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6\
             7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299",
        );
        let r = from_hex("efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716");
        let s = from_hex("f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8");
        assert!(verify_ecdsa_p256_sha256(&pubkey, b"sample", &r, &s));
        assert!(!verify_ecdsa_p256_sha256(&pubkey, b"Sample", &r, &s));
    }

    #[test]
    fn test_p256_validation_and_negative_cases() {
        let d = BigUint::from_bytes_be(&from_hex(
            "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
        ));
        let k = BigUint::from_bytes_be(&from_hex(
            "a6e3c57dd01abe90086538398355dd4c3b17aa873382b0f24d6129493d8aad60",
        ));
        let msg = b"test";
        let (pubkey, r, s) = sign_for_test(&d, &k, msg);
        assert!(verify_ecdsa_p256_sha256(&pubkey, msg, &r, &s));

        // Bad prefix / length
        let mut bad_prefix = pubkey.clone();
        bad_prefix[0] = 0x02;
        assert!(!verify_ecdsa_p256_sha256(&bad_prefix, msg, &r, &s));
        assert!(!verify_ecdsa_p256_sha256(&pubkey[..64], msg, &r, &s));

        // Off-curve point
        let mut off_curve = pubkey.clone();
        off_curve[64] ^= 1;
        assert!(!verify_ecdsa_p256_sha256(&off_curve, msg, &r, &s));

        // Out-of-range r, s
        assert!(!verify_ecdsa_p256_sha256(&pubkey, msg, &[0u8; 32], &s));
        assert!(!verify_ecdsa_p256_sha256(&pubkey, msg, &r, &[0u8; 32]));
        assert!(!verify_ecdsa_p256_sha256(&pubkey, msg, &N_BYTES, &s));
        assert!(!verify_ecdsa_p256_sha256(&pubkey, msg, &r, &N_BYTES));
    }
}
