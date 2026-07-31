use blake2::Blake2bMac;
use blake2::digest::{KeyInit, Mac, consts::U32};

type Blake2bMac256 = Blake2bMac<U32>;

/// Hypercore discovery-key derivation used by JavaScript `hypercore-crypto`.
pub fn discovery_key(public_key: &[u8; 32]) -> [u8; 32] {
    let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(public_key)
        .expect("32-byte Hypercore keys are valid BLAKE2b keys");
    mac.update(b"hypercore");
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_libsodium_generichash_vector() {
        let key: [u8; 32] = std::array::from_fn(|index| index as u8);
        assert_eq!(
            hex::encode(discovery_key(&key)),
            "b74b6d642892501cca569ff03d3bd21d9db9768a3c12a5516a4a80a7bebad901"
        );
    }
}
