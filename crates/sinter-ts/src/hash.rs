//! SHA-256 hashing for cache keys.
//!
//! Length-prefixing each part keeps the digest unambiguous when parts are
//! concatenated (`("ab", "c")` vs `("a", "bc")`).

use sha2::{Digest, Sha256};

/// Hex-encoded SHA-256 over `parts`, each length-prefixed.
pub(crate) fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0F) as usize] as char);
    }
    hex
}

const HEX: &[u8; 16] = b"0123456789abcdef";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_sha256_value() {
        // sha256 of the length-prefixed "abc": 8-byte big-endian length 3
        // followed by the bytes (verified with hashlib).
        assert_eq!(
            sha256_hex(&[b"abc"]),
            "c3494ca1a2cf8eeb8a11ded316fb55b83c3bbbedb6313cd50415251e5d09e12f"
        );
    }

    #[test]
    fn parts_are_length_prefixed() {
        // ("ab", "c") must differ from ("a", "bc").
        assert_ne!(sha256_hex(&[b"ab", b"c"]), sha256_hex(&[b"a", b"bc"]));
    }
}
