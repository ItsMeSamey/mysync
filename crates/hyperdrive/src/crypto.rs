use blake2::Blake2bMac;
use blake2::digest::{KeyInit, Mac, consts::U32};
use blake2::{Blake2b, Digest};
use hypercore::{Manifest, ManifestSigner};

type Blake2bMac256 = Blake2bMac<U32>;

/// Hypercore discovery-key derivation used by JavaScript `hypercore-crypto`.
pub fn discovery_key(public_key: &[u8; 32]) -> [u8; 32] {
    let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(public_key)
        .expect("32-byte Hypercore key is a valid Blake2b MAC key");
    mac.update(b"hypercore");
    mac.finalize().into_bytes().into()
}

/// Derive the blobs manifest used by Hyperdrive 13 for a non-compat metadata core.
pub fn content_manifest(metadata: &Manifest, metadata_key: &[u8; 32]) -> Option<Manifest> {
    if metadata.version < 1 {
        return None;
    }

    // `crypto.namespace('hyperdrive', 1)` returns a one-element range whose
    // sole id is zero (the second argument is a count, not an id).
    let blobs = namespace("hyperdrive", 0);
    let signers = metadata
        .signers
        .iter()
        .map(|signer| ManifestSigner {
            namespace: hash_parts(&[&blobs, metadata_key, &signer.namespace]),
            public_key: signer.public_key,
        })
        .collect();
    Some(Manifest {
        version: metadata.version,
        allow_patch: metadata.allow_patch,
        quorum: metadata.quorum,
        signers,
        prologue: None,
        linked: None,
        user_data: None,
    })
}

fn namespace(name: &str, id: u8) -> [u8; 32] {
    let name_hash = hash_parts(&[name.as_bytes()]);
    hash_parts(&[&name_hash, &[id]])
}

pub(crate) fn hash_parts(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Blake2b::<U32>::new();
    for part in parts {
        Digest::update(&mut hash, part);
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypercore::{Manifest, ManifestSigner, hypercore_key};

    #[test]
    fn matches_libsodium_generichash_vector() {
        let key: [u8; 32] = std::array::from_fn(|index| index as u8);
        assert_eq!(
            hex::encode(discovery_key(&key)),
            "b74b6d642892501cca569ff03d3bd21d9db9768a3c12a5516a4a80a7bebad901"
        );
    }

    #[test]
    fn content_manifest_matches_hyperdrive_13_3_3() {
        let manifest = Manifest {
            version: 1,
            allow_patch: false,
            quorum: 1,
            signers: vec![ManifestSigner {
                namespace: std::array::from_fn(|index| index as u8),
                public_key: std::array::from_fn(|index| index as u8 + 32),
            }],
            prologue: None,
            linked: None,
            user_data: None,
        };
        let metadata_key = hypercore_key(&manifest, false).unwrap();
        assert_eq!(
            hex::encode(metadata_key),
            "09ba7bffcc9dc2a54bc127ec61474aeea43b6a1cdff80c7b8d8625b5a9c01fb9"
        );
        let content = content_manifest(&manifest, &metadata_key).unwrap();
        assert_eq!(
            hex::encode(content.signers[0].namespace),
            "5935477502aff17e0523da63092c99b8564b79f8b0cceb6220ae4b8aac63475f"
        );
        assert_eq!(
            hex::encode(hypercore_key(&content, false).unwrap()),
            "a82742657bb19d07679d035f8cd274b86faeed2d3a8fa9560ebaa7ad32c0fdbb"
        );
    }
}
