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
pub use crate::core::{AppendOptions, AppendOutcome, ClearOutcome, Hypercore, Info, StorageUsage, TruncateOptions, VerifiedTree, MAX_SUGGESTED_BLOCK_SIZE};
pub use crate::crypto::{
    Manifest, ManifestPrologue, ManifestSigner, MultiSignature, MultiSignatureProof,
    MultiSignatureV0, MultiSignatureV0Patch, MultiSignatureV0Proof, PartialKeypair,
    PartialSignature, assemble_multisig, assemble_multisig_v0, block_encryption_key, default_signer_manifest,
    discovery_key, generate_signing_key, manifest_hash, replicate_capability, sign,
    signable_length, verify,
};
pub use crate::messages::{Proof, RequestBlock, RequestSeek, RequestUpgrade};
pub use crate::storage::{Storage, StorageTraits};
pub use crate::id::{decode_id, encode_id, is_valid_id, normalize_id};
pub use hypercore_schema::Node;
pub use ed25519_dalek::{
    KEYPAIR_LENGTH, PUBLIC_KEY_LENGTH, SECRET_KEY_LENGTH, SecretKey, Signature, SigningKey,
    VerifyingKey,
};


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
    manifest.validate()?;
    let mut out = vec![0u8; manifest.encoded_size()?];
    let rest = manifest.encode(&mut out)?;
    debug_assert!(rest.is_empty());
    Ok(out)
}

/// Decode and validate a canonical Hypercore manifest.
///
/// If `expected_key` is present, the decoded manifest must hash to it. This is
/// the strict non-compat check performed by Hypercore JS `parseManifest`.
pub fn parse_manifest(
    encoded: &[u8],
    expected_key: Option<&[u8; 32]>,
) -> Result<Manifest, HypercoreError> {
    use compact_encoding::CompactEncoding;
    let (manifest, rest) = Manifest::decode(encoded)?;
    if !rest.is_empty() {
        return Err(HypercoreError::BadArgument {
            context: "Trailing bytes after Hypercore manifest".into(),
        });
    }
    manifest.validate()?;
    if let Some(key) = expected_key
        && manifest_hash(&manifest)? != *key
    {
        return Err(HypercoreError::InvalidChecksum {
            context: "Manifest does not hash to provided key".into(),
        });
    }
    Ok(manifest)
}

/// Compute a non-compat Hypercore key directly from a canonical encoded manifest.
///
/// This is the Rust equivalent of `Hypercore.key(rawManifest)`.
pub fn hypercore_key_from_encoded(encoded: &[u8]) -> Result<[u8; 32], HypercoreError> {
    let manifest = parse_manifest(encoded, None)?;
    Ok(manifest_hash(&manifest)?)
}
