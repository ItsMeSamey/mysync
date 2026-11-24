#![forbid(
    unsafe_code,
    future_incompatible,
    rust_2018_idioms,
    rust_2018_compatibility,
    missing_debug_implementations,
    missing_docs
)]
#![doc(test(attr(deny(warnings))))]
#![warn(
    unreachable_pub,
    redundant_lifetimes,
    non_local_definitions,
    clippy::needless_pass_by_value,
    clippy::needless_pass_by_ref_mut,
    clippy::enum_glob_use
)]

//! ## Introduction
//!
//! Hypercore is a secure, distributed append-only log. Built for sharing
//! large datasets and streams of real time data as part of the [Dat] project.
//! This is a rust port of [the original Javascript version][holepunch-hypercore]
//! aiming for interoperability with current Hypercore 11. The primary way to use this
//! crate is through the [Hypercore] struct, which can be created using the
//! [HypercoreBuilder].
//!
//! This crate supports WASM with `cargo build --target=wasm32-unknown-unknown`.
//!
//! ## Features
//!
//! ### `sparse` (default)
//!
//! When using disk storage, clearing values may create sparse files. On by default.
//!
//! ### `tokio` (default)
//!
//! Use the Tokio runtime, on by default. Either this or `async-std` is mandatory.
//!
//! ### `async-std`
//!
//! Use the async-std runtime. Either this or `tokio` is mandatory.
//!
//! ### `cache`
//!
//! Use a moka cache for merkle tree nodes to speed-up reading.
//!
//! ### `corestore`
//!
//! Enable the native HypercoreStorage/Corestore RocksDB backend on non-WASM
//! targets. This feature is opt-in because RocksDB is a native dependency.
//!
//! ## Example
//! ```rust
//! # #[cfg(feature = "tokio")]
//! # tokio_test::block_on(async {
//! # example().await;
//! # });
//! # #[cfg(feature = "async-std")]
//! # async_std::task::block_on(async {
//! # example().await;
//! # });
//! # async fn example() {
//! use hypercore::{HypercoreBuilder, Storage};
//!
//! // Create an in-memory hypercore using a builder
//! let mut hypercore = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
//!     .build()
//!     .await
//!     .unwrap();
//!
//! // Append entries to the log
//! hypercore.append(b"Hello, ").await.unwrap();
//! hypercore.append(b"world!").await.unwrap();
//!
//! // Read entries from the log
//! assert_eq!(hypercore.get(0).await.unwrap().unwrap(), b"Hello, ");
//! assert_eq!(hypercore.get(1).await.unwrap().unwrap(), b"world!");
//! # }
//! ```
//!
//! Find more examples in the [examples] folder.
//!
//! [Dat]: https://github.com/datrs
//! [holepunch-hypercore]: https://github.com/holepunchto/hypercore
//! [Hypercore]: crate::core::Hypercore
//! [HypercoreBuilder]: crate::builder::HypercoreBuilder
//! [examples]: https://github.com/datrs/hypercore/tree/master/examples

pub mod encoding;
pub mod messages;
pub mod prelude;
#[cfg(feature = "replication")]
pub mod replication;

mod bitfield;
mod builder;
mod common;
mod core;
#[cfg(all(
    feature = "corestore",
    feature = "shared-core",
    not(target_arch = "wasm32")
))]
mod corestore_api;
mod crypto;
mod data;
mod id;
mod oplog;
mod storage;
mod tree;

#[cfg(feature = "cache")]
pub use crate::builder::CacheOptionsBuilder;
pub use crate::builder::HypercoreBuilder;
pub use crate::common::{HypercoreError, Store};
pub use crate::core::{
    AppendOptions, AppendOutcome, ClearOutcome, CompatibilityProfile, GlobalCache, Hypercore, Info,
    MAX_SUGGESTED_BLOCK_SIZE, StorageUsage, TruncateOptions, VerifiedTree,
};
#[cfg(all(
    feature = "corestore",
    feature = "shared-core",
    not(target_arch = "wasm32")
))]
pub use crate::corestore_api::{
    Corestore, CorestoreAuditEntry, CorestoreAuditOptions, CorestoreAuditStats,
    CorestoreFindingPeers, CorestoreGetOptions, CorestoreGroupActive, CorestoreGroupActiveReceiver,
    CorestoreGroupNotifyHandle, CorestoreGroupUpdate, CorestoreGroupUpdatesOptions,
    CorestoreOptions, CorestoreProtocolMux, CorestoreReplicationEvent, CorestoreSessionOptions,
    CorestoreTreeCacheOptions, CorestoreWatchHandle, CorestoreWatchHook,
};
pub use crate::crypto::{
    DefaultEncryption, DefaultEncryptionKeys, DefaultEncryptionOptions, Manifest, ManifestPrologue,
    ManifestSigner, MultiSignature, MultiSignatureProof, MultiSignatureV0, MultiSignatureV0Patch,
    MultiSignatureV0Proof, PartialKeypair, PartialSignature, assemble_multisig,
    assemble_multisig_v0, block_encryption_key, default_signer_manifest, discovery_key,
    generate_signing_key, manifest_hash, replicate_capability, sign, signable_length, verify,
};
pub use crate::id::{decode_id, encode_id, is_valid_id, normalize_id};
pub use crate::messages::{Proof, RequestBlock, RequestSeek, RequestUpgrade};
#[cfg(feature = "replication")]
pub use crate::replication::wants::{SMALL_WANTS, enable};
#[cfg(feature = "shared-core")]
pub use crate::replication::{clear_recovery_peers, set_recovery_peers, tree_hash_from_storage};
#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub use crate::storage::{
    CorestoreAuth, CorestoreConfig, CorestoreHandle, CorestoreHead, CorestoreHints, CorestoreInfo,
    derive_corestore_namespace,
};
pub use crate::storage::{Storage, StorageTraits};
pub use ed25519_dalek::{
    KEYPAIR_LENGTH, PUBLIC_KEY_LENGTH, SECRET_KEY_LENGTH, SecretKey, Signature, SigningKey,
    VerifyingKey,
};
pub use hypercore_schema::Node;

/// Compute the public Hypercore key for a manifest.
///
/// `compat = true` returns the sole legacy signer key; otherwise the key is the
/// BLAKE2b hash of the canonical Hypercore 11 manifest encoding.
pub fn hypercore_key(manifest: &Manifest, compat: bool) -> Result<[u8; 32], HypercoreError> {
    manifest.key(compat)
}

/// Encode a manifest using Hypercore 11's canonical compact encoding.
pub fn encode_manifest(manifest: &Manifest) -> Result<Vec<u8>, HypercoreError> {
    use compact_encoding::CompactEncoding;
    let manifest = manifest.normalized_structured();
    manifest.validate()?;
    let mut out = vec![0u8; manifest.encoded_size()?];
    let rest = manifest.encode(&mut out)?;
    debug_assert!(rest.is_empty());
    Ok(out)
}

/// Decode a Hypercore manifest.
///
/// If `expected_key` is present, the decoded manifest must hash to it. This is
/// the non-compat key check performed by Hypercore JS `parseManifest`.
/// Hypercore JS ignores trailing bytes after the decoded manifest and its raw
/// decoder preserves otherwise non-canonical field combinations.
pub fn parse_manifest(
    encoded: &[u8],
    expected_key: Option<&[u8; 32]>,
) -> Result<Manifest, HypercoreError> {
    use compact_encoding::CompactEncoding;
    let (manifest, _) = Manifest::decode(encoded)?;
    if manifest.quorum > manifest.signers.len() as u64 {
        return Err(HypercoreError::BadArgument {
            context: "Quorum should not be higher than the number of signers".into(),
        });
    }
    if let Some(key) = expected_key
        && manifest_hash(&manifest)? != *key
    {
        return Err(HypercoreError::InvalidChecksum {
            context: "Manifest does not hash to provided key".into(),
        });
    }
    Ok(manifest)
}

/// Options for [`hypercore_key_from_encoded_with_options`].
///
/// `version` and `namespace` only affect the 32-byte signer-key shorthand,
/// matching Hypercore JS `Hypercore.key(key, { version, namespace })`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HypercoreKeyOptions {
    /// Return the first signer public key instead of the manifest hash.
    pub compat: bool,
    /// Manifest version used by the 32-byte signer-key shorthand. Defaults to 1.
    pub version: Option<u64>,
    /// Signer namespace used by the 32-byte shorthand. Defaults to Hypercore's namespace.
    pub namespace: Option<[u8; 32]>,
}

/// Compute a Hypercore key from an encoded manifest or 32-byte signer key.
///
/// This is the Rust equivalent of `Hypercore.key(input, options)`. Raw encoded
/// manifests are decoded first; `version` and `namespace` are only used when
/// `input` is exactly 32 bytes.
pub fn hypercore_key_from_encoded_with_options(
    encoded: &[u8],
    options: HypercoreKeyOptions,
) -> Result<[u8; 32], HypercoreError> {
    if encoded.len() == 32 {
        let mut public_key = [0u8; 32];
        public_key.copy_from_slice(encoded);
        if options.compat {
            return Ok(public_key);
        }
        let mut manifest = default_signer_manifest(public_key);
        if let Some(version) = options.version {
            manifest.version = version;
        }
        if let Some(namespace) = options.namespace {
            manifest.signers[0].namespace = namespace;
        }
        return manifest.key(false);
    }
    let manifest = parse_manifest(encoded, None)?;
    manifest.key(options.compat)
}

/// Compute a non-compat Hypercore key directly from a canonical encoded manifest.
///
/// This is the Rust equivalent of `Hypercore.key(rawManifest)` with default options.
pub fn hypercore_key_from_encoded(encoded: &[u8]) -> Result<[u8; 32], HypercoreError> {
    hypercore_key_from_encoded_with_options(encoded, HypercoreKeyOptions::default())
}

#[cfg(test)]
mod manifest_api_tests {
    use super::*;
    use compact_encoding::CompactEncoding;

    #[test]
    fn parse_manifest_ignores_trailing_bytes_like_js() {
        let manifest = default_signer_manifest([1; 32]);
        let mut encoded = encode_manifest(&manifest).unwrap();
        encoded.extend_from_slice(&[0xff, 1, 2, 3]);
        assert_eq!(parse_manifest(&encoded, None).unwrap(), manifest);
        assert_eq!(
            hypercore_key_from_encoded(&encoded).unwrap(),
            manifest_hash(&manifest).unwrap()
        );
    }

    #[test]
    fn parse_manifest_preserves_decoded_v1_extension_fields_like_js() {
        let manifest = Manifest {
            version: 1,
            allow_patch: false,
            quorum: 0,
            signers: vec![],
            prologue: None,
            linked: Some(vec![[3; 32]]),
            user_data: Some(vec![4, 5]),
        };
        let mut encoded = vec![0; manifest.encoded_size().unwrap()];
        assert!(manifest.encode(&mut encoded).unwrap().is_empty());
        assert_eq!(parse_manifest(&encoded, None).unwrap(), manifest);
        assert!(hypercore_key_from_encoded(&encoded).is_err());
    }

    #[test]
    fn key_from_32_byte_buffer_uses_default_signer_manifest_like_js() {
        let public_key = [7; 32];
        assert_eq!(
            hypercore_key_from_encoded(&public_key).unwrap(),
            default_signer_manifest(public_key).key(false).unwrap()
        );
    }

    #[test]
    fn compat_key_uses_first_signer_without_structured_manifest_validation() {
        let public_key = [9; 32];
        let mut manifest = default_signer_manifest(public_key);
        manifest.version = 99;
        manifest.quorum = 99;
        manifest.user_data = Some(vec![1]);

        assert_eq!(hypercore_key(&manifest, true).unwrap(), public_key);
        assert!(hypercore_key(&manifest, false).is_err());
    }

    #[test]
    fn structured_manifest_accepts_future_versions_like_js() {
        let mut manifest = default_signer_manifest([8; 32]);
        manifest.version = 99;
        assert!(manifest.validate().is_ok());
        assert_eq!(
            hypercore_key(&manifest, false).unwrap(),
            manifest_hash(&manifest).unwrap()
        );
    }

    #[test]
    fn raw_manifest_decoder_rejects_future_versions_like_js() {
        let mut manifest = default_signer_manifest([8; 32]);
        manifest.version = 99;
        let encoded = encode_manifest(&manifest).unwrap();
        assert!(parse_manifest(&encoded, None).is_err());
    }

    #[test]
    fn structured_empty_linked_list_is_canonicalized_like_js() {
        let mut manifest = default_signer_manifest([9; 32]);
        manifest.linked = Some(Vec::new());
        let canonical = default_signer_manifest([9; 32]);
        assert!(manifest.validate().is_ok());
        assert_eq!(
            encode_manifest(&manifest).unwrap(),
            encode_manifest(&canonical).unwrap()
        );
        assert_eq!(
            hypercore_key(&manifest, false).unwrap(),
            hypercore_key(&canonical, false).unwrap()
        );
    }

    #[test]
    fn key_from_public_key_honors_js_version_namespace_and_compat_options() {
        let public_key = [7; 32];
        let namespace = [3; 32];
        let options = HypercoreKeyOptions {
            compat: false,
            version: Some(0),
            namespace: Some(namespace),
        };
        let mut manifest = default_signer_manifest(public_key);
        manifest.version = 0;
        manifest.signers[0].namespace = namespace;

        assert_eq!(
            hypercore_key_from_encoded_with_options(&public_key, options).unwrap(),
            manifest.key(false).unwrap()
        );
        assert_eq!(
            hypercore_key_from_encoded_with_options(
                &public_key,
                HypercoreKeyOptions {
                    compat: true,
                    ..options
                }
            )
            .unwrap(),
            public_key
        );
    }

    #[test]
    fn key_from_encoded_manifest_honors_compat_without_reinterpreting_options() {
        let manifest = default_signer_manifest([5; 32]);
        let encoded = encode_manifest(&manifest).unwrap();
        assert_eq!(
            hypercore_key_from_encoded_with_options(
                &encoded,
                HypercoreKeyOptions {
                    compat: true,
                    version: Some(99),
                    namespace: Some([4; 32]),
                },
            )
            .unwrap(),
            [5; 32]
        );
    }
}
