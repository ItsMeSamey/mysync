use blake2::{
    Blake2bVar,
    digest::{Update, VariableOutput},
};
use compact_encoding::{CompactEncoding, EncodingError};

use crate::HypercoreError;

/// Namespace used by the default Hypercore Ed25519 signer.
pub(crate) const DEFAULT_NAMESPACE: [u8; 32] = [
    0x41, 0x44, 0xEE, 0xA5, 0x31, 0xE4, 0x83, 0xD5, 0x4E, 0x0C, 0x14, 0xF4, 0xCA, 0x68, 0xE0, 0x64,
    0x4F, 0x35, 0x53, 0x43, 0xFF, 0x6F, 0xCB, 0x0F, 0x00, 0x52, 0x00, 0xE1, 0x2C, 0xD7, 0x47, 0xCB,
];

/// Domain-separation namespace prepended before an encoded manifest is hashed.
const MANIFEST_NAMESPACE: [u8; 32] = [
    0xE6, 0x4B, 0x71, 0x08, 0xEA, 0xCC, 0xE4, 0x7C, 0xFC, 0x61, 0xAC, 0x85, 0x05, 0x68, 0xF5, 0x5F,
    0x8B, 0x15, 0xB8, 0x2E, 0xC5, 0xED, 0x78, 0xC4, 0xEC, 0x59, 0x7B, 0x03, 0x6E, 0x2A, 0x14, 0x98,
];

/// A signer declared in a Hypercore manifest.
///
/// Hypercore currently supports Ed25519 only, so the signature algorithm is not
/// represented as a runtime string. Its compact-encoding identifier is always 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSigner {
    /// Signer namespace. Used as the signing context by manifest v0.
    pub namespace: [u8; 32],
    /// Ed25519 public key.
    pub public_key: [u8; 32],
}

impl ManifestSigner {
    /// Construct an Ed25519 signer using the default Hypercore namespace.
    pub fn new(public_key: [u8; 32]) -> Self {
        Self {
            namespace: DEFAULT_NAMESPACE,
            public_key,
        }
    }
}

/// Immutable prefix represented by a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestPrologue {
    /// Tree hash at the end of the prologue.
    pub hash: [u8; 32],
    /// Number of blocks in the prologue.
    pub length: u64,
}

/// Hypercore authentication manifest, binary-compatible with Hypercore JS 11.
///
/// Versions 0, 1 and 2 are understood by the wire decoder. Structured
/// manifests may carry a future positive version, matching Hypercore JS
/// `createManifest`; versions 1+ use the current manifest envelope. Version 2
/// introduced `linked` and `user_data` fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Manifest encoding version. Raw decoding currently recognizes 0, 1, and 2.
    pub version: u64,
    /// Allow multisig proofs to authenticate a patched tree.
    pub allow_patch: bool,
    /// Number of valid signer proofs required.
    pub quorum: u64,
    /// Declared Ed25519 signers.
    pub signers: Vec<ManifestSigner>,
    /// Optional immutable prologue.
    pub prologue: Option<ManifestPrologue>,
    /// Optional linked Hypercore keys (manifest v2).
    pub linked: Option<Vec<[u8; 32]>>,
    /// Optional opaque manifest user data (manifest v2).
    pub user_data: Option<Vec<u8>>,
}

impl Manifest {
    pub(crate) fn normalized_structured(&self) -> Self {
        let mut manifest = self.clone();
        if manifest.linked.as_ref().is_some_and(Vec::is_empty) {
            manifest.linked = None;
        }
        manifest
    }

    /// Canonicalize and validate a manifest before hashing or use.
    pub fn validate(&self) -> Result<(), HypercoreError> {
        // Hypercore JS only rejects unknown versions while *decoding* a raw
        // manifest. `Verifier.createManifest()` preserves an explicitly
        // supplied future version and hashes/encodes it with the v1+ envelope.
        if self.quorum > self.signers.len() as u64 {
            return Err(HypercoreError::BadArgument {
                context: "Quorum should not be higher than the number of signers".into(),
            });
        }
        if self.version < 2
            && self
                .linked
                .as_ref()
                .is_some_and(|linked| !linked.is_empty())
        {
            return Err(HypercoreError::BadArgument {
                context: "Invalid field: linked".into(),
            });
        }
        if self.version < 2 && self.user_data.is_some() {
            return Err(HypercoreError::BadArgument {
                context: "Invalid field: userData".into(),
            });
        }
        Ok(())
    }

    /// Compute the Hypercore key for this manifest.
    pub fn key(&self, compat: bool) -> Result<[u8; 32], HypercoreError> {
        if compat {
            return self.signers.first().map(|s| s.public_key).ok_or_else(|| {
                HypercoreError::BadArgument {
                    context: "Compat manifests require at least one signer".into(),
                }
            });
        }
        let manifest = self.normalized_structured();
        manifest.validate()?;
        manifest_hash(&manifest).map_err(Into::into)
    }

    /// Whether `key` is the legacy/compat identity of this manifest.
    pub fn is_compat(&self, key: &[u8; 32]) -> bool {
        self.signers.len() == 1 && self.signers[0].public_key == *key
    }
}

/// Create Hypercore 11's default one-signer manifest.
pub fn default_signer_manifest(public_key: [u8; 32]) -> Manifest {
    Manifest {
        version: 1,
        allow_patch: false,
        quorum: 1,
        signers: vec![ManifestSigner::new(public_key)],
        prologue: None,
        linked: None,
        user_data: None,
    }
}

/// Hash a canonical manifest exactly as Hypercore JS does: Blake2b-256 over
/// `MANIFEST_NAMESPACE || compact_encode(manifest)`.
pub fn manifest_hash(manifest: &Manifest) -> Result<[u8; 32], EncodingError> {
    let mut encoded = vec![0; manifest.encoded_size()?];
    let rest = manifest.encode(&mut encoded)?;
    debug_assert!(rest.is_empty());

    let mut hasher = Blake2bVar::new(32).expect("32-byte Blake2b output is valid");
    hasher.update(&MANIFEST_NAMESPACE);
    hasher.update(&encoded);
    let mut out = [0u8; 32];
    hasher
        .finalize_variable(&mut out)
        .expect("output length was fixed at construction");
    Ok(out)
}
