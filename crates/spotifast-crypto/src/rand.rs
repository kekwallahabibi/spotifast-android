use std::fs::File;
use std::io::Read;

use crate::CryptoError;

/// Fills `buf` with cryptographically secure random bytes read from `/dev/urandom`.
pub fn fill_random(buf: &mut [u8]) -> Result<(), CryptoError> {
    if buf.is_empty() {
        return Ok(());
    }
    let mut file = File::open("/dev/urandom").map_err(|e| CryptoError::RngError(e.to_string()))?;
    file.read_exact(buf)
        .map_err(|e| CryptoError::RngError(e.to_string()))
}

/// Returns `N` cryptographically secure random bytes read from `/dev/urandom`.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut buf = [0u8; N];
    fill_random(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_random_bytes() {
        let a = random_bytes::<32>().unwrap();
        let b = random_bytes::<32>().unwrap();
        assert_ne!(a, [0u8; 32]);
        assert_ne!(b, [0u8; 32]);
        assert_ne!(a, b);
    }

    #[test]
    fn test_fill_random_empty() {
        let mut empty = [];
        fill_random(&mut empty).unwrap();
    }
}
