use std::cmp::Ordering;

/// Arbitrary-precision unsigned integer stored as little-endian `u64` limbs.
/// Invariant: no trailing zero limbs (zero is represented by an empty `Vec`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BigUint {
    limbs: Vec<u64>,
}

impl BigUint {
    #[inline]
    pub fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    #[inline]
    pub fn one() -> Self {
        Self { limbs: vec![1] }
    }

    #[inline]
    pub fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else {
            Self { limbs: vec![v] }
        }
    }

    pub fn from_bytes_be(bytes: &[u8]) -> Self {
        let mut start = 0;
        while start < bytes.len() && bytes[start] == 0 {
            start += 1;
        }
        let s = &bytes[start..];
        if s.is_empty() {
            return Self::zero();
        }
        let mut limbs = Vec::with_capacity(s.len().div_ceil(8));
        let mut i = s.len();
        while i > 0 {
            let chunk_start = i.saturating_sub(8);
            let mut buf = [0u8; 8];
            let chunk = &s[chunk_start..i];
            buf[8 - chunk.len()..].copy_from_slice(chunk);
            limbs.push(u64::from_be_bytes(buf));
            i = chunk_start;
        }
        let mut n = Self { limbs };
        n.trim();
        n
    }

    pub fn to_bytes_be(&self) -> Vec<u8> {
        if self.is_zero() {
            return vec![0];
        }
        let mut out = Vec::with_capacity(self.limbs.len() * 8);
        let top = *self.limbs.last().unwrap();
        let top_bytes = top.to_be_bytes();
        let first_nz = top_bytes.iter().position(|&b| b != 0).unwrap_or(7);
        out.extend_from_slice(&top_bytes[first_nz..]);
        for &limb in self.limbs[..self.limbs.len() - 1].iter().rev() {
            out.extend_from_slice(&limb.to_be_bytes());
        }
        out
    }

    pub fn to_bytes_be_padded(&self, len: usize) -> Vec<u8> {
        let raw = self.to_bytes_be();
        if raw.len() >= len {
            return raw[raw.len() - len..].to_vec();
        }
        let mut out = vec![0u8; len];
        out[len - raw.len()..].copy_from_slice(&raw);
        out
    }

    #[inline]
    pub fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    #[inline]
    pub fn is_even(&self) -> bool {
        self.limbs.first().is_none_or(|&l| (l & 1) == 0)
    }

    #[inline]
    pub fn is_odd(&self) -> bool {
        !self.is_even()
    }

    #[inline]
    pub fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 64 + (64 - top.leading_zeros() as usize),
        }
    }

    #[inline]
    pub fn get_bit(&self, idx: usize) -> bool {
        let limb_idx = idx / 64;
        let bit_idx = idx % 64;
        self.limbs
            .get(limb_idx)
            .is_some_and(|&l| ((l >> bit_idx) & 1) != 0)
    }

    #[inline]
    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    pub fn add(&self, other: &BigUint) -> BigUint {
        let max_len = self.limbs.len().max(other.limbs.len());
        let mut out = Vec::with_capacity(max_len + 1);
        let mut carry = 0u128;
        for i in 0..max_len {
            let a = u128::from(*self.limbs.get(i).unwrap_or(&0));
            let b = u128::from(*other.limbs.get(i).unwrap_or(&0));
            let sum = a + b + carry;
            out.push(sum as u64);
            carry = sum >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        let mut r = BigUint { limbs: out };
        r.trim();
        r
    }

    pub fn checked_sub(&self, other: &BigUint) -> Option<BigUint> {
        if self < other {
            return None;
        }
        Some(self.sub(other))
    }

    /// Panics if `self < other`.
    pub fn sub(&self, other: &BigUint) -> BigUint {
        assert!(self >= other, "BigUint underflow in sub");
        let mut out = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0u64;
        for (i, &a) in self.limbs.iter().enumerate() {
            let b = *other.limbs.get(i).unwrap_or(&0);
            let (d1, b1) = a.overflowing_sub(b);
            let (d2, b2) = d1.overflowing_sub(borrow);
            out.push(d2);
            borrow = u64::from(b1 || b2);
        }
        let mut r = BigUint { limbs: out };
        r.trim();
        r
    }

    pub fn mul(&self, other: &BigUint) -> BigUint {
        if self.is_zero() || other.is_zero() {
            return BigUint::zero();
        }
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let a = u128::from(a);
            let mut carry = 0u128;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = u128::from(out[i + j]) + a * u128::from(b) + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + other.limbs.len()] = carry as u64;
        }
        let mut r = BigUint { limbs: out };
        r.trim();
        r
    }

    fn shl_bits(&self, bits: usize) -> BigUint {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let limb_shift = bits / 64;
        let bit_shift = bits % 64;
        let mut out = vec![0u64; self.limbs.len() + limb_shift + 1];
        if bit_shift == 0 {
            out[limb_shift..limb_shift + self.limbs.len()].copy_from_slice(&self.limbs);
        } else {
            let mut carry = 0u64;
            for (i, &l) in self.limbs.iter().enumerate() {
                out[i + limb_shift] = (l << bit_shift) | carry;
                carry = l >> (64 - bit_shift);
            }
            out[limb_shift + self.limbs.len()] = carry;
        }
        let mut r = BigUint { limbs: out };
        r.trim();
        r
    }

    fn shr_bits(&self, bits: usize) -> BigUint {
        let limb_shift = bits / 64;
        if limb_shift >= self.limbs.len() {
            return BigUint::zero();
        }
        let bit_shift = bits % 64;
        if bit_shift == 0 {
            let mut r = BigUint {
                limbs: self.limbs[limb_shift..].to_vec(),
            };
            r.trim();
            return r;
        }
        let new_len = self.limbs.len() - limb_shift;
        let mut out = vec![0u64; new_len];
        for i in 0..new_len {
            let lo = self.limbs[i + limb_shift] >> bit_shift;
            let hi = self
                .limbs
                .get(i + limb_shift + 1)
                .map_or(0, |&next| next << (64 - bit_shift));
            out[i] = lo | hi;
        }
        let mut r = BigUint { limbs: out };
        r.trim();
        r
    }

    fn mul_u64(&self, k: u64) -> BigUint {
        if self.is_zero() || k == 0 {
            return BigUint::zero();
        }
        let k = u128::from(k);
        let mut out = Vec::with_capacity(self.limbs.len() + 1);
        let mut carry = 0u128;
        for &l in &self.limbs {
            let p = u128::from(l) * k + carry;
            out.push(p as u64);
            carry = p >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        BigUint { limbs: out }
    }

    /// Knuth Algorithm D (normalized base-2^64 long division).
    pub fn div_rem(&self, divisor: &BigUint) -> (BigUint, BigUint) {
        assert!(!divisor.is_zero(), "division by zero in BigUint::div_rem");
        match Ord::cmp(self, divisor) {
            Ordering::Less => return (BigUint::zero(), self.clone()),
            Ordering::Equal => return (BigUint::one(), BigUint::zero()),
            Ordering::Greater => {}
        }

        if divisor.limbs.len() == 1 {
            let d = u128::from(divisor.limbs[0]);
            let mut rem = 0u128;
            let mut q = vec![0u64; self.limbs.len()];
            for i in (0..self.limbs.len()).rev() {
                let cur = (rem << 64) | u128::from(self.limbs[i]);
                q[i] = (cur / d) as u64;
                rem = cur % d;
            }
            let mut quot = BigUint { limbs: q };
            quot.trim();
            return (quot, BigUint::from_u64(rem as u64));
        }

        let n = divisor.limbs.len();
        let m = self.limbs.len() - n;
        let shift = divisor.limbs[n - 1].leading_zeros() as usize;

        let v = divisor.shl_bits(shift);
        let mut u = self.shl_bits(shift).limbs;
        u.resize(n + m + 1, 0);

        let v_top = u128::from(v.limbs[n - 1]);
        let v_next = u128::from(v.limbs[n - 2]);
        let mut q = vec![0u64; m + 1];

        for j in (0..=m).rev() {
            let num = (u128::from(u[j + n]) << 64) | u128::from(u[j + n - 1]);
            let mut qhat = num / v_top;
            let mut rhat = num % v_top;
            const BASE: u128 = 1u128 << 64;

            loop {
                if qhat >= BASE || qhat * v_next > (rhat << 64) + u128::from(u[j + n - 2]) {
                    qhat -= 1;
                    rhat += v_top;
                    if rhat >= BASE {
                        break;
                    }
                } else {
                    break;
                }
            }

            // Multiply and subtract: u[j..=j+n] -= qhat * v[0..n]
            let mut borrow: u128 = 0;
            for i in 0..n {
                let prod = qhat * u128::from(v.limbs[i]) + borrow;
                let prod_lo = prod as u64;
                let mut prod_hi = prod >> 64;
                let (diff, b) = u[j + i].overflowing_sub(prod_lo);
                u[j + i] = diff;
                if b {
                    prod_hi += 1;
                }
                borrow = prod_hi;
            }
            let (diff, b) = u[j + n].overflowing_sub(borrow as u64);
            u[j + n] = diff;
            if b {
                // qhat was 1 too large; add back v
                qhat -= 1;
                let mut carry = 0u128;
                for i in 0..n {
                    let sum = u128::from(u[j + i]) + u128::from(v.limbs[i]) + carry;
                    u[j + i] = sum as u64;
                    carry = sum >> 64;
                }
                u[j + n] = u[j + n].wrapping_add(carry as u64);
            }
            q[j] = qhat as u64;
        }

        let mut quot = BigUint { limbs: q };
        quot.trim();
        let mut rem = BigUint {
            limbs: u[..n].to_vec(),
        };
        rem.trim();
        rem = rem.shr_bits(shift);
        (quot, rem)
    }

    pub fn rem(&self, modulus: &BigUint) -> BigUint {
        self.div_rem(modulus).1
    }

    /// Computes `self^exp mod modulus` using CIOS Montgomery multiplication for odd moduli
    /// and binary square-and-multiply for even moduli.
    pub fn modpow(&self, exp: &BigUint, modulus: &BigUint) -> BigUint {
        assert!(!modulus.is_zero(), "modulus must be non-zero");
        if modulus.limbs.len() == 1 && modulus.limbs[0] == 1 {
            return BigUint::zero();
        }
        if exp.is_zero() {
            return BigUint::one();
        }
        let base = self.rem(modulus);
        if base.is_zero() {
            return BigUint::zero();
        }
        if modulus.is_even() {
            return modpow_even(&base, exp, modulus);
        }
        modpow_montgomery(&base, exp, modulus)
    }

    /// Computes the modular multiplicative inverse `self^{-1} mod modulus`, if it exists.
    pub fn modinv(&self, modulus: &BigUint) -> Option<BigUint> {
        if modulus.is_zero() || self.is_zero() {
            return None;
        }
        // Extended Euclidean algorithm tracking signed Bézout coefficient (val, is_neg)
        let mut old_r = modulus.clone();
        let mut r = self.rem(modulus);
        let mut old_t = BigUint::zero();
        let mut old_t_neg = false;
        let mut t = BigUint::one();
        let mut t_neg = false;

        while !r.is_zero() {
            let (q, next_r) = old_r.div_rem(&r);
            old_r = r;
            r = next_r;

            let qt = q.mul(&t);
            // new_t = old_t - q*t
            let (new_t, new_t_neg) = signed_sub(old_t, old_t_neg, qt, t_neg);
            old_t = t;
            old_t_neg = t_neg;
            t = new_t;
            t_neg = new_t_neg;
        }

        if old_r != BigUint::one() {
            return None;
        }
        if old_t_neg && !old_t.is_zero() {
            let m = old_t.rem(modulus);
            if m.is_zero() {
                Some(BigUint::zero())
            } else {
                Some(modulus.sub(&m))
            }
        } else {
            Some(old_t.rem(modulus))
        }
    }

    pub fn add_mod(&self, other: &BigUint, modulus: &BigUint) -> BigUint {
        let sum = self.add(other);
        if &sum >= modulus {
            let s = sum.sub(modulus);
            if &s >= modulus {
                s.rem(modulus)
            } else {
                s
            }
        } else {
            sum
        }
    }

    pub fn sub_mod(&self, other: &BigUint, modulus: &BigUint) -> BigUint {
        let a = if self >= modulus {
            self.rem(modulus)
        } else {
            self.clone()
        };
        let b = if other >= modulus {
            other.rem(modulus)
        } else {
            other.clone()
        };
        if a >= b {
            a.sub(&b)
        } else {
            modulus.sub(&b.sub(&a))
        }
    }

    pub fn mul_mod(&self, other: &BigUint, modulus: &BigUint) -> BigUint {
        self.mul(other).rem(modulus)
    }

    /// Creates a `BigUint` from raw little-endian limbs (trimmed).
    pub fn from_limbs(mut limbs: Vec<u64>) -> Self {
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        Self { limbs }
    }

    /// Helper multiplying by a small scalar `u64` modulo `modulus`.
    pub fn mul_u64_mod(&self, k: u64, modulus: &BigUint) -> BigUint {
        self.mul_u64(k).rem(modulus)
    }
}

fn signed_sub(a: BigUint, a_neg: bool, b: BigUint, b_neg: bool) -> (BigUint, bool) {
    // Computes a - b
    if a_neg == b_neg {
        // Same sign: magnitude |a - b|
        if a >= b {
            let d = a.sub(&b);
            (d, a_neg)
        } else {
            let d = b.sub(&a);
            (d, !a_neg)
        }
    } else {
        // Opposite sign: magnitude a + b, sign of a
        (a.add(&b), a_neg)
    }
}

fn modpow_even(base: &BigUint, exp: &BigUint, modulus: &BigUint) -> BigUint {
    let mut res = BigUint::one();
    let mut b = base.clone();
    let bits = exp.bit_len();
    for i in 0..bits {
        if exp.get_bit(i) {
            res = res.mul(&b).rem(modulus);
        }
        if i + 1 < bits {
            b = b.mul(&b).rem(modulus);
        }
    }
    res
}

/// Computes `-m0^{-1} mod 2^64` for odd `m0` via Newton's method.
fn mont_inv_neg(m0: u64) -> u64 {
    let mut inv = m0;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

#[inline]
fn ge_slice(a: &[u64], b: &[u64]) -> bool {
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

#[inline]
fn sub_in_place(a: &mut [u64], b: &[u64]) {
    let mut borrow = 0u64;
    for (ai, &bi) in a.iter_mut().zip(b.iter()) {
        let (d1, b1) = ai.overflowing_sub(bi);
        let (d2, b2) = d1.overflowing_sub(borrow);
        *ai = d2;
        borrow = u64::from(b1 || b2);
    }
}

/// Koç–Acar–Kaliski CIOS Montgomery multiplication: `a * b * R^{-1} mod m`.
/// `a`, `b`, `m` all have length `n`, with `m` odd and `a, b < m`.
fn mont_mul(a: &[u64], b: &[u64], m: &[u64], n0: u64, t: &mut [u64], out: &mut [u64]) {
    let n = m.len();
    t[..n + 2].fill(0);

    for &bi_u64 in b.iter().take(n) {
        let bi = u128::from(bi_u64);
        let mut c = 0u128;
        for j in 0..n {
            let p = u128::from(t[j]) + u128::from(a[j]) * bi + c;
            t[j] = p as u64;
            c = p >> 64;
        }
        let p = u128::from(t[n]) + c;
        t[n] = p as u64;
        t[n + 1] = (p >> 64) as u64;

        let u = u128::from(t[0].wrapping_mul(n0));
        let p0 = u128::from(t[0]) + u * u128::from(m[0]);
        let mut c = p0 >> 64;
        for j in 1..n {
            let p = u128::from(t[j]) + u * u128::from(m[j]) + c;
            t[j - 1] = p as u64;
            c = p >> 64;
        }
        let p = u128::from(t[n]) + c;
        t[n - 1] = p as u64;
        t[n] = t[n + 1].wrapping_add((p >> 64) as u64);
        t[n + 1] = 0;
    }

    if t[n] != 0 || ge_slice(&t[..n], m) {
        sub_in_place(&mut t[..n], m);
    }
    out[..n].copy_from_slice(&t[..n]);
}

fn modpow_montgomery(base: &BigUint, exp: &BigUint, modulus: &BigUint) -> BigUint {
    let n = modulus.limbs.len();
    let m = &modulus.limbs;
    let n0 = mont_inv_neg(m[0]);

    // R = 2^(64*n), R^2 mod m
    let mut r_limbs = vec![0u64; n + 1];
    r_limbs[n] = 1;
    let r = BigUint { limbs: r_limbs };
    let r_mod_m = r.rem(modulus);
    let r2_mod_m = r_mod_m.mul(&r_mod_m).rem(modulus);

    let to_padded = |x: &BigUint| -> Vec<u64> {
        let mut v = vec![0u64; n];
        v[..x.limbs.len()].copy_from_slice(&x.limbs);
        v
    };

    let base_p = to_padded(base);
    let r_p = to_padded(&r_mod_m);
    let r2_p = to_padded(&r2_mod_m);
    let mut t = vec![0u64; n + 2];

    let mut base_mont = vec![0u64; n];
    mont_mul(&base_p, &r2_p, m, n0, &mut t, &mut base_mont);

    let bits = exp.bit_len();
    // Use 4-bit fixed window when exponent has enough bits to amortize table build
    if bits >= 64 {
        let mut table = vec![vec![0u64; n]; 16];
        table[0].copy_from_slice(&r_p);
        table[1].copy_from_slice(&base_mont);
        for i in 2..16 {
            let (prev_slice, cur_slice) = table.split_at_mut(i);
            mont_mul(
                &prev_slice[i - 1],
                &base_mont,
                m,
                n0,
                &mut t,
                &mut cur_slice[0],
            );
        }

        let mut acc = r_p;
        let mut tmp = vec![0u64; n];
        let total_nibbles = bits.div_ceil(4);
        for nib_idx in (0..total_nibbles).rev() {
            let bit_off = nib_idx * 4;
            for _ in 0..4 {
                mont_mul(&acc, &acc, m, n0, &mut t, &mut tmp);
                std::mem::swap(&mut acc, &mut tmp);
            }
            let mut w = 0usize;
            for k in 0..4 {
                if exp.get_bit(bit_off + k) {
                    w |= 1 << k;
                }
            }
            if w != 0 {
                mont_mul(&acc, &table[w], m, n0, &mut t, &mut tmp);
                std::mem::swap(&mut acc, &mut tmp);
            }
        }

        let mut one = vec![0u64; n];
        one[0] = 1;
        let mut out = vec![0u64; n];
        mont_mul(&acc, &one, m, n0, &mut t, &mut out);
        BigUint::from_limbs(out)
    } else {
        let mut acc = r_p;
        let mut tmp = vec![0u64; n];
        for i in (0..bits).rev() {
            mont_mul(&acc, &acc, m, n0, &mut t, &mut tmp);
            std::mem::swap(&mut acc, &mut tmp);
            if exp.get_bit(i) {
                mont_mul(&acc, &base_mont, m, n0, &mut t, &mut tmp);
                std::mem::swap(&mut acc, &mut tmp);
            }
        }
        let mut one = vec![0u64; n];
        one[0] = 1;
        let mut out = vec![0u64; n];
        mont_mul(&acc, &one, m, n0, &mut t, &mut out);
        BigUint::from_limbs(out)
    }
}

impl PartialOrd for BigUint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(Ord::cmp(self, other))
    }
}

impl Ord for BigUint {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.limbs.len().cmp(&other.limbs.len()) {
            Ordering::Equal => {
                for (a, b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
                    match a.cmp(b) {
                        Ordering::Equal => continue,
                        ord => return ord,
                    }
                }
                Ordering::Equal
            }
            ord => ord,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_arithmetic_and_bytes() {
        let a = BigUint::from_bytes_be(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05]);
        let b = BigUint::from_u64(7);
        assert_eq!(
            a.to_bytes_be_padded(10),
            [0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0x05]
        );

        let sum = a.add(&b);
        assert_eq!(sum.sub(&b), a);
        assert_eq!(a.checked_sub(&sum), None);

        let prod = a.mul(&b);
        let (q, r) = prod.div_rem(&b);
        assert_eq!(q, a);
        assert!(r.is_zero());

        let (q2, r2) = a.div_rem(&b);
        assert_eq!(q2.mul(&b).add(&r2), a);
        assert!(r2 < b);
    }

    #[test]
    fn test_mont_inv_neg() {
        for m0 in [3u64, 5, 7, 17, 0xffff_ffff_ffff_ffc5, u64::MAX] {
            let n0 = mont_inv_neg(m0);
            assert_eq!(m0.wrapping_mul(n0), u64::MAX);
        }
    }

    #[test]
    fn test_modpow_small_and_even() {
        let b = BigUint::from_u64(4);
        let e = BigUint::from_u64(13);
        let m = BigUint::from_u64(497);
        assert_eq!(b.modpow(&e, &m), BigUint::from_u64(445));

        // Even modulus
        let m_even = BigUint::from_u64(1000);
        assert_eq!(
            BigUint::from_u64(3).modpow(&BigUint::from_u64(20), &m_even),
            BigUint::from_u64(401)
        );
    }

    #[test]
    fn test_modinv() {
        let a = BigUint::from_u64(17);
        let m = BigUint::from_u64(3120);
        let inv = a.modinv(&m).unwrap();
        assert_eq!(a.mul_mod(&inv, &m), BigUint::one());
        assert_eq!(inv, BigUint::from_u64(2753));
        assert_eq!(BigUint::from_u64(6).modinv(&BigUint::from_u64(9)), None);
    }

    #[test]
    fn test_spotify_oakley_group1_dh_roundtrip() {
        // RFC 2409 Group 1 (768-bit MODP prime used by Spotify AP)
        let p_hex = "\
            FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
            29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
            EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
            E485B576625E7EC6F44C42E9A63A3620FFFFFFFFFFFFFFFF";
        let p_bytes: Vec<u8> = (0..p_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&p_hex[i..i + 2], 16).unwrap())
            .collect();
        let p = BigUint::from_bytes_be(&p_bytes);
        let g = BigUint::from_u64(2);
        let a = BigUint::from_bytes_be(&[0x13; 95]);
        let b = BigUint::from_bytes_be(&[0x37; 95]);

        let ga = g.modpow(&a, &p);
        let gb = g.modpow(&b, &p);
        let z1 = gb.modpow(&a, &p);
        let z2 = ga.modpow(&b, &p);
        assert_eq!(z1, z2);
        assert_eq!(z1.to_bytes_be_padded(96).len(), 96);
    }
}
