use compact_encoding::{EncodingError, FixedWidthEncoding, as_array, to_encoded_bytes};

use crate::HypercoreError;

/// Hypercore tree-signature domain separator (`crypto.namespace('hypercore', 6)[0]`).
const TREE_NAMESPACE: [u8; 32] = [
    0x9F, 0xAC, 0x70, 0xB5, 0x0C, 0xA1, 0x4E, 0xFC, 0x4E, 0x91, 0xC8, 0x33, 0xB2, 0x04, 0xE7, 0x5B,
    0x8B, 0x5A, 0xAD, 0x8B, 0x58, 0x81, 0xBF, 0xC0, 0xAD, 0xB5, 0xEF, 0x38, 0xA3, 0x27, 0x5B, 0x9C,
];

/// Hypercore 11 signable tree buffer.
///
/// Layout: TREE(32) || manifest_hash(32) || tree_hash(32) || length(u64-le) || fork(u64-le).
pub(crate) fn signable_tree(
    manifest_hash: &[u8; 32],
    tree_hash: &[u8],
    length: u64,
    fork: u64,
) -> Result<Box<[u8]>, HypercoreError> {
    if length > crate::encoding::JS_MAX_SAFE_UINT || fork > crate::encoding::JS_MAX_SAFE_UINT {
        return Err(HypercoreError::InvalidOperation {
            context: "Tree length and fork must fit JavaScript uint64".into(),
        });
    }
    (|| {
        Ok::<_, EncodingError>(to_encoded_bytes!(
            &TREE_NAMESPACE,
            manifest_hash,
            as_array::<32>(tree_hash)?,
            length.as_fixed_width(),
            fork.as_fixed_width()
        ))
    })()
    .map_err(|error| HypercoreError::InvalidOperation {
        context: format!("Could not encode signable tree: {error}"),
    })
}

/// Hypercore compat/v10 signable tree buffer.
pub(crate) fn signable_tree_compat(
    tree_hash: &[u8],
    length: u64,
    fork: u64,
    legacy_no_header: bool,
) -> Result<Box<[u8]>, HypercoreError> {
    if length > crate::encoding::JS_MAX_SAFE_UINT || fork > crate::encoding::JS_MAX_SAFE_UINT {
        return Err(HypercoreError::InvalidOperation {
            context: "Tree length and fork must fit JavaScript uint64".into(),
        });
    }
    let encoded = if legacy_no_header {
        (|| {
            Ok::<_, EncodingError>(to_encoded_bytes!(
                as_array::<32>(tree_hash)?,
                length.as_fixed_width(),
                fork.as_fixed_width()
            ))
        })()
    } else {
        (|| {
            Ok::<_, EncodingError>(to_encoded_bytes!(
                &TREE_NAMESPACE,
                as_array::<32>(tree_hash)?,
                length.as_fixed_width(),
                fork.as_fixed_width()
            ))
        })()
    };
    encoded.map_err(|error| HypercoreError::InvalidOperation {
        context: format!("Could not encode compat signable tree: {error}"),
    })
}

/// `crypto.namespace('hypercore', 6)[1]`.
const REPLICATE_INITIATOR_NAMESPACE: [u8; 32] = [
    0x51, 0x81, 0x2a, 0x2a, 0x35, 0x9b, 0x50, 0x36, 0x95, 0x36, 0x77, 0x5d, 0xf8, 0x9e, 0x18, 0xe4,
    0x77, 0x40, 0xf3, 0xdb, 0x72, 0xac, 0x0a, 0xe7, 0x0b, 0x29, 0x59, 0x4c, 0x19, 0x4d, 0xc3, 0x16,
];

/// `crypto.namespace('hypercore', 6)[2]`.
const REPLICATE_RESPONDER_NAMESPACE: [u8; 32] = [
    0x04, 0x38, 0x49, 0x2d, 0x02, 0x97, 0x0c, 0xc1, 0x35, 0x28, 0xac, 0x02, 0x62, 0xbc, 0xa0, 0x07,
    0x4e, 0x09, 0x26, 0x26, 0x02, 0x56, 0x86, 0x5a, 0xcc, 0xc0, 0xbf, 0x15, 0xbd, 0x79, 0x12, 0x7d,
];

/// Compute Hypercore's per-channel capability from the Noise handshake hash.
///
/// # Panics
///
/// Panics if `handshake_hash` exceeds BLAKE2b's 64-byte key limit. Hypercore
/// Noise handshake hashes are exactly 64 bytes; the slice parameter is retained
/// for source compatibility with existing callers.
#[allow(clippy::expect_used)]
pub fn replicate_capability(is_initiator: bool, key: &[u8; 32], handshake_hash: &[u8]) -> [u8; 32] {
    use blake2::{
        Blake2bMac,
        digest::{KeyInit, Mac, consts::U32},
    };
    type Blake2bMac256 = Blake2bMac<U32>;
    let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(handshake_hash)
        .expect("Noise handshake hashes fit BLAKE2b's key limit");
    let namespace = if is_initiator {
        &REPLICATE_INITIATOR_NAMESPACE
    } else {
        &REPLICATE_RESPONDER_NAMESPACE
    };
    Mac::update(&mut mac, namespace);
    Mac::update(&mut mac, key);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

#[allow(clippy::expect_used)]
pub(crate) fn keyed_hash_32(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    use blake2::{
        Blake2bMac,
        digest::{KeyInit, Mac, consts::U32},
    };

    type Blake2bMac256 = Blake2bMac<U32>;
    // Blake2bMac accepts every key up to 64 bytes. The fixed-size type makes
    // this constructor failure unreachable without relying on caller input.
    let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(key)
        .expect("32-byte BLAKE2 key is always valid");
    Mac::update(&mut mac, data);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

/// Derive the public discovery key used by Hypercore peers.
///
/// This is libsodium's keyed BLAKE2b-256 with the Hypercore key as the BLAKE2 key and the
/// ASCII string `hypercore` as the message.
pub fn discovery_key(key: &[u8; 32]) -> [u8; 32] {
    keyed_hash_32(key, b"hypercore")
}
