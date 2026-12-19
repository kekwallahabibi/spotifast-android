use crate::bigint::BigUint;
use crate::constant_time_eq;
use crate::sha256::{sha256, sha384};

const DIGEST_INFO_SHA256: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

const DIGEST_INFO_SHA384: [u8; 19] = [
    0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02, 0x05,
    0x00, 0x04, 0x30,
];

#[derive(Clone, Copy)]
enum HashAlg {
    Sha256,
    Sha384,
}

impl HashAlg {
    fn digest_len(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha384 => 48,
        }
    }

    fn hash(self, data: &[u8]) -> Vec<u8> {
        match self {
            HashAlg::Sha256 => sha256(data).to_vec(),
            HashAlg::Sha384 => sha384(data).to_vec(),
        }
    }
}

fn rsa_verify_raw(n: &[u8], e: &[u8], sig: &[u8]) -> Option<(BigUint, BigUint, usize)> {
    let n_int = BigUint::from_bytes_be(n);
    let e_int = BigUint::from_bytes_be(e);
    let k = n_int.bit_len().div_ceil(8);
    if k == 0 || n_int.is_even() || n_int <= BigUint::one() {
        return None;
    }
    if e_int <= BigUint::one() || e_int.is_even() || e_int >= n_int {
        return None;
    }
    if sig.len() != k {
        return None;
    }
    let s_int = BigUint::from_bytes_be(sig);
    if s_int >= n_int {
        return None;
    }
    let em_int = s_int.modpow(&e_int, &n_int);
    Some((em_int, n_int, k))
}

fn verify_pkcs1(n: &[u8], e: &[u8], msg: &[u8], sig: &[u8], alg: HashAlg) -> bool {
    let Some((em_int, _, k)) = rsa_verify_raw(n, e, sig) else {
        return false;
    };
    let (prefix, digest) = match alg {
        HashAlg::Sha256 => (&DIGEST_INFO_SHA256[..], sha256(msg).to_vec()),
        HashAlg::Sha384 => (&DIGEST_INFO_SHA384[..], sha384(msg).to_vec()),
    };
    let t_len = prefix.len() + digest.len();
    if k < t_len + 11 {
        return false;
    }

    let mut expected = Vec::with_capacity(k);
    expected.push(0x00);
    expected.push(0x01);
    expected.resize(k - t_len - 1, 0xFF);
    expected.push(0x00);
    expected.extend_from_slice(prefix);
    expected.extend_from_slice(&digest);

    let em = em_int.to_bytes_be_padded(k);
    constant_time_eq(&em, &expected)
}

fn mgf1(seed: &[u8], mask_len: usize, alg: HashAlg) -> Vec<u8> {
    let mut out = Vec::with_capacity(mask_len + alg.digest_len());
    let mut buf = Vec::with_capacity(seed.len() + 4);
    buf.extend_from_slice(seed);
    let mut counter: u32 = 0;
    while out.len() < mask_len {
        buf.truncate(seed.len());
        buf.extend_from_slice(&counter.to_be_bytes());
        let h = alg.hash(&buf);
        out.extend_from_slice(&h);
        counter = counter.wrapping_add(1);
    }
    out.truncate(mask_len);
    out
}

fn verify_pss(n: &[u8], e: &[u8], msg: &[u8], sig: &[u8], alg: HashAlg) -> bool {
    let Some((em_int, n_int, k)) = rsa_verify_raw(n, e, sig) else {
        return false;
    };
    let mod_bits = n_int.bit_len();
    if mod_bits == 0 {
        return false;
    }
    let em_bits = mod_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let h_len = alg.digest_len();
    let s_len = h_len; // TLS 1.3 RFC 8446 §4.2.3 requires salt_len == hash_len

    if em_len < h_len + s_len + 2 {
        return false;
    }

    let em_full = em_int.to_bytes_be_padded(k);
    let em = if em_len < k {
        // When modBits ≡ 1 (mod 8), the leading byte must be 0x00.
        if em_full[0] != 0 {
            return false;
        }
        &em_full[k - em_len..]
    } else {
        &em_full[..]
    };

    if em[em_len - 1] != 0xBC {
        return false;
    }

    let db_len = em_len - h_len - 1;
    let masked_db = &em[..db_len];
    let h = &em[db_len..db_len + h_len];

    let leading_zero_bits = 8 * em_len - em_bits;
    let top_mask = if leading_zero_bits == 0 {
        0xFFu8
    } else {
        0xFFu8 >> leading_zero_bits
    };
    if (masked_db[0] & !top_mask) != 0 {
        return false;
    }

    let db_mask = mgf1(h, db_len, alg);
    let mut db = vec![0u8; db_len];
    for i in 0..db_len {
        db[i] = masked_db[i] ^ db_mask[i];
    }
    db[0] &= top_mask;

    let pad_zeros = em_len - h_len - s_len - 2;
    if db[..pad_zeros].iter().any(|&b| b != 0) {
        return false;
    }
    if db[pad_zeros] != 0x01 {
        return false;
    }

    let salt = &db[db_len - s_len..];
    let m_hash = alg.hash(msg);
    let mut m_prime = Vec::with_capacity(8 + h_len + s_len);
    m_prime.extend_from_slice(&[0u8; 8]);
    m_prime.extend_from_slice(&m_hash);
    m_prime.extend_from_slice(salt);
    let h_prime = alg.hash(&m_prime);

    constant_time_eq(h, &h_prime)
}

pub fn verify_rsa_pkcs1_sha256(n: &[u8], e: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    verify_pkcs1(n, e, msg, sig, HashAlg::Sha256)
}

pub fn verify_rsa_pkcs1_sha384(n: &[u8], e: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    verify_pkcs1(n, e, msg, sig, HashAlg::Sha384)
}

pub fn verify_rsa_pss_sha256(n: &[u8], e: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    verify_pss(n, e, msg, sig, HashAlg::Sha256)
}

pub fn verify_rsa_pss_sha384(n: &[u8], e: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    verify_pss(n, e, msg, sig, HashAlg::Sha384)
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

    const OPENSSL_RSA2048_N: &str = "\
        c636319fc999527e9473342d6708d439a641fd49a058984f33641b0cb09a1326\
        099ef9e8f65a964275ec4dbb466a02599f296be907d9d32456b24efb2da92906\
        26ffabbaf2cd28596eb72a618a159a5ed435dc6d354f2481267108422c6efb11\
        a401df5b82663d67b8408e446f35a101b130b5a71e807978c7d9ed8c926a377c\
        c65eeb9140df3ed7db65d8f8ec5898ce725e075ebce3209695e72901053cd1ea\
        0b917e4533d43aa7dc16e964f47b1ef8e9fc90bc6848be3650b5b18cc73cf1f6\
        5259d0e51a0fb58a422602edb72b65cff3b2bc83b2356d0da4e959d2b4392cb2\
        4ef12098085628f7234a7ae88b181bc38d78dd4a50b6f2410b3cd2bbba1a8a69";

    const OPENSSL_RSA2048_E: &[u8] = &[0x01, 0x00, 0x01];

    #[test]
    fn test_rsa_pkcs1_openssl_2048_vectors() {
        let n = from_hex(OPENSSL_RSA2048_N);
        let msg = b"Spotifast TLS 1.3 CertificateVerify test message";

        let sig256 = from_hex(
            "1823dd48b7fde795e4eb11b50b6d7961c61056a23ebb8f9186f17cd7692584f0\
             9d6de0b696ea046b1bb35cfb1b081431675deba77eb7093e77b9353a40b56202\
             50efe9a5e947834ab7f5b2348b56d8ce7768e6fb410fa160258c18f932721773\
             af252f4e1077403cde8663c2cace5ff32363df62fe37ac758280e688f48eb04e\
             bdec92cf2dd63014f8da4fdf60ce3acc1c298ff9b876c64e16b4674667bcdc82\
             df13c091c72e7b703a41f4377e9e4366e7fc7edc0b36be704ae2c9e61f20e7f8\
             aa9511c4df4bc0c47a0d176063cd6ca01f40b07669528c17c95f40958a41c0d6\
             f11405aa49b8e28a49e06a7dceff433b43f433c93b5ea2d6cb5c64eecf1fed71",
        );
        assert!(verify_rsa_pkcs1_sha256(&n, OPENSSL_RSA2048_E, msg, &sig256));
        assert!(!verify_rsa_pkcs1_sha256(
            &n,
            OPENSSL_RSA2048_E,
            b"tampered",
            &sig256
        ));
        let mut bad_sig = sig256.clone();
        bad_sig[255] ^= 1;
        assert!(!verify_rsa_pkcs1_sha256(
            &n,
            OPENSSL_RSA2048_E,
            msg,
            &bad_sig
        ));
        assert!(!verify_rsa_pkcs1_sha256(
            &n,
            OPENSSL_RSA2048_E,
            msg,
            &sig256[..255]
        ));

        let sig384 = from_hex(
            "92c1676eb27e8e1e0515432e86b41d0cb784dbd28f80ae9a252bf2161d7c2009\
             ea949b8a6b607b577b34445e0d76484fbb45ea242589b059dfdb892bd3dd37f2\
             713130984d3cb6e31023f7e12b35d72b4221a34e4b984599536dc860779a1d2d\
             f52627b1caf2ec6c1b20453cef9020d61d30b886f63635e58dc1217c47d45a1b\
             ba9d020a0f90590e1b38688422f5a20ebd2d12100f3d24be55bc900fc33ddb2a\
             02ad119bec638a6f73a4478ca815addf5293c04c50d2c0b332b32ea64d3350fd\
             38dc1202fdebbbe2ee11c86c630da467b6cf9d80ce0bf0ade25ea21f78717dd3\
             0633abf1006ed33b6fe9aa1a17b97ea65010357b07d4a825673ff6a54890ccc9",
        );
        assert!(verify_rsa_pkcs1_sha384(&n, OPENSSL_RSA2048_E, msg, &sig384));
        assert!(!verify_rsa_pkcs1_sha384(
            &n,
            OPENSSL_RSA2048_E,
            b"tampered",
            &sig384
        ));
        assert!(!verify_rsa_pkcs1_sha256(
            &n,
            OPENSSL_RSA2048_E,
            msg,
            &sig384
        ));
    }

    #[test]
    fn test_rsa_pss_openssl_2048_vectors() {
        let n = from_hex(OPENSSL_RSA2048_N);
        let msg = b"Spotifast TLS 1.3 CertificateVerify test message";

        let pss256 = from_hex(
            "9512e7287b3f0b11b835610ac6d18d71a5e6b026d4bea4c8de9a6c636f66cd96\
             69adaf94b591743baf88d7a44cfc0874dba4aa91871da30e7b63d8ae1c40d289\
             1b3a4eba55f83b90dce929b4043a0414394f93c5e9e740e4266304552829311d\
             cb0fe5719d433debbf7502e040e09a72eaba1bdf32d957bfec86bd1465607cb4\
             fa857e620e0c637698a36b29cc81ab85bfcee29f7e8fbe1c2d739d153f7c2c12\
             8177562f93fab2174f4b40bf3a5bf15f55f25b8943865e6a06c0937367f571ba\
             05417ece55075496ad4dd3d6736f695ac8bcd48644044b7987f731a7459760f5\
             d46831bdbfbb9d8f693d48a6314be0e5c009215a25671a907b101aadaebeb138",
        );
        assert!(verify_rsa_pss_sha256(&n, OPENSSL_RSA2048_E, msg, &pss256));
        assert!(!verify_rsa_pss_sha256(
            &n,
            OPENSSL_RSA2048_E,
            b"other",
            &pss256
        ));
        assert!(!verify_rsa_pss_sha384(&n, OPENSSL_RSA2048_E, msg, &pss256));

        let pss384 = from_hex(
            "412eb47d2d898344c369863a8c8c0960ee6937ef0de8d08e5162b0feb516e9f6\
             c7d7e6b6fb0e3785e8b4c0f92d50caa963a53279145e64baa7b283f6266e7fb9\
             97018df4ac75dbabc0929206dfd447f9ff4f0c81f510b7d34b37d26a1b926701\
             9c16f8ef64cdb413ff3713fd553ab7ea322c8035cd73894948de2f648a6d09d0\
             feb89921126c6d99de8981a9d29f08557ef68e3c512ced65ef47585a3bf031e3\
             0f2be91a929878172dac9c9b8dc3dd3dbece5bccefa3223ed827dd68a4e15546\
             de816f061e76daa4c6494bbaf7bc6f6c3b221aa39a34e9f6921fc8221bc3f105\
             5a866e3db66ad420fd060c40c2f038062e9897b4a73a75d2ea27a543778cbf41",
        );
        assert!(verify_rsa_pss_sha384(&n, OPENSSL_RSA2048_E, msg, &pss384));
        assert!(!verify_rsa_pss_sha384(
            &n,
            OPENSSL_RSA2048_E,
            b"other",
            &pss384
        ));
        assert!(!verify_rsa_pss_sha256(&n, OPENSSL_RSA2048_E, msg, &pss384));
    }
}
