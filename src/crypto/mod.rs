//! Hypercore cryptographic primitives.

mod default_encryption;
mod hash;
mod key_pair;
mod manifest;
mod multisig;
mod verifier;

pub(crate) use default_encryption::DefaultEncryption;
pub use default_encryption::{DEFAULT_ENCRYPTION_NAMESPACE, block_encryption_key};
pub(crate) use hash::{signable_tree, signable_tree_compat};
pub use hash::{discovery_key, replicate_capability, REPLICATE_INITIATOR_NAMESPACE, REPLICATE_RESPONDER_NAMESPACE};
pub use key_pair::{PartialKeypair, generate as generate_signing_key, sign, verify};
pub use multisig::{
    MultiSignature, MultiSignatureProof, MultiSignatureV0, MultiSignatureV0Patch,
    MultiSignatureV0Proof, PartialSignature, assemble_multisig, assemble_multisig_v0,
    signable_length,
};
pub use manifest::{
    DEFAULT_NAMESPACE, MANIFEST_NAMESPACE, Manifest, ManifestPrologue, ManifestSigner,
    default_signer_manifest, manifest_hash,
};
pub(crate) use verifier::Verifier;
