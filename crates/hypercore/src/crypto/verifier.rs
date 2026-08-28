use std::collections::HashMap;

use crate::messages::DataUpgrade;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use hypercore_schema::Node;

use crate::tree::{MAX_TREE_INDEX, MerkleTreeChangeset, apply_upgrade_to_changeset};
use crate::{HypercoreError, sign};

use super::multisig::{MultiSignature, MultiSignatureProof, MultiSignatureV0};
use super::{Manifest, signable_tree, signable_tree_compat};

/// Hypercore 11 manifest verifier and signer.
#[derive(Debug, Clone)]
pub(crate) struct Verifier {
    key: [u8; 32],
    signing_context: [u8; 32],
    manifest: Manifest,
    compat: bool,
    legacy: bool,
}

impl Verifier {
    pub(crate) fn new(
        manifest: Manifest,
        key: [u8; 32],
        compat: bool,
        legacy: bool,
    ) -> Result<Self, HypercoreError> {
        manifest.validate()?;
        Ok(Self {
            key,
            signing_context: key,
            manifest,
            compat,
            legacy,
        })
    }

    pub(crate) fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn signer_key(&self, index: usize) -> Result<VerifyingKey, HypercoreError> {
        let bytes = self
            .manifest
            .signers
            .get(index)
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: format!("Signer index {index} is outside the manifest"),
            })?
            .public_key;
        VerifyingKey::from_bytes(&bytes).map_err(|_| HypercoreError::InvalidSignature {
            context: format!("Invalid Ed25519 public key for signer {index}"),
        })
    }

    fn verify_raw(
        &self,
        batch: &MerkleTreeChangeset,
        signer: usize,
        raw: &[u8; 64],
    ) -> Result<(), HypercoreError> {
        let key = self.signer_key(signer)?;
        let sig = Signature::from_bytes(raw);
        let hash = batch.hash();
        let msg = if self.compat {
            signable_tree_compat(&hash, batch.length, batch.fork, self.legacy)?
        } else if self.manifest.version == 0 {
            signable_tree(
                &self.manifest.signers[signer].namespace,
                &hash,
                batch.length,
                batch.fork,
            )?
        } else {
            signable_tree(&self.signing_context, &hash, batch.length, batch.fork)?
        };
        crate::verify(&key, &msg, Some(&sig))
    }

    fn patched_batch(
        &self,
        batch: &MerkleTreeChangeset,
        patch_nodes: &[Node],
        length: u64,
    ) -> Result<MerkleTreeChangeset, HypercoreError> {
        if length == 0 {
            return Ok(batch.clone());
        }

        let patch: HashMap<u64, &Node> =
            patch_nodes.iter().map(|node| (node.index, node)).collect();
        let from = batch
            .length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Patch start overflow".into(),
            })?;
        let end =
            batch
                .length
                .checked_add(length)
                .ok_or_else(|| HypercoreError::InvalidSignature {
                    context: "Patch length overflow".into(),
                })?;
        let to = end
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Patch end overflow".into(),
            })?;
        if to > MAX_TREE_INDEX {
            return Err(HypercoreError::InvalidSignature {
                context: "Multisig patch exceeds Merkle storage bounds".into(),
            });
        }
        let mut nodes = Vec::new();
        let mut started = false;
        let mut iter = flat_tree::Iterator::new(0);

        while iter.full_root(to) {
            if iter.index() + iter.factor() / 2 < from {
                iter.next_tree();
                continue;
            }

            if !started && from >= 2 && iter.contains(from - 2) {
                started = true;
                let root = iter.index();
                let target = from - 2;
                iter.seek(target);
                while iter.index() != root {
                    let sibling = iter.sibling();
                    if sibling > target {
                        nodes.push(patch.get(&sibling).copied().cloned().ok_or_else(|| {
                            HypercoreError::InvalidSignature {
                                context: format!("Missing multisig patch node {sibling}"),
                            }
                        })?);
                    }
                    iter.parent();
                }
                iter.next_tree();
                continue;
            }

            started = true;
            let index = iter.index();
            nodes.push(patch.get(&index).copied().cloned().ok_or_else(|| {
                HypercoreError::InvalidSignature {
                    context: format!("Missing multisig patch root {index}"),
                }
            })?);
            iter.next_tree();
        }

        let upgrade = DataUpgrade {
            start: batch.length,
            length,
            nodes,
            additional_nodes: vec![],
            signature: None,
        };
        let mut patched = batch.clone();
        let fully_consumed =
            apply_upgrade_to_changeset(&upgrade, None, &mut patched).map_err(|err| {
                HypercoreError::InvalidSignature {
                    context: format!("Invalid multisig patch: {err}"),
                }
            })?;
        if !fully_consumed {
            return Err(HypercoreError::InvalidSignature {
                context: "Multisig patch contains unused nodes".into(),
            });
        }
        patched.fork = batch.fork;
        Ok(patched)
    }

    /// Authenticate the deliberately narrow fully-remote recovery proof format.
    ///
    /// `lib/fully-remote-proof.js` does not run the normal quorum verifier here: it
    /// authenticates signer 0 directly from the persisted auth record. For v1+ it
    /// also requires the compact multisignature to begin with `[proof_count=1,
    /// signer=0]` and verifies the following raw Ed25519 signature against the core
    /// key context. Keep this path separate from normal proof verification.
    pub(crate) fn verify_fully_remote_recovery(
        &self,
        batch: &MerkleTreeChangeset,
        signature: &[u8],
    ) -> Result<(), HypercoreError> {
        let signer =
            self.manifest
                .signers
                .first()
                .ok_or_else(|| HypercoreError::InvalidSignature {
                    context: "Fully-remote recovery requires signer 0".into(),
                })?;
        let key = VerifyingKey::from_bytes(&signer.public_key).map_err(|_| {
            HypercoreError::InvalidSignature {
                context: "Invalid Ed25519 public key for recovery signer 0".into(),
            }
        })?;
        let hash = batch.hash();

        let (msg, raw): (Box<[u8]>, [u8; 64]) = if self.manifest.version == 0 {
            let raw = signature
                .try_into()
                .map_err(|_| HypercoreError::InvalidSignature {
                    context: "Version-0 recovery signature must be 64 bytes".into(),
                })?;
            (
                signable_tree(&signer.namespace, &hash, batch.length, batch.fork)?,
                raw,
            )
        } else {
            if signature.len() < 66 || signature[0] != 1 || signature[1] != 0 {
                return Err(HypercoreError::InvalidSignature {
                    context: "Invalid fully-remote recovery multisignature prefix".into(),
                });
            }
            let mut raw = [0u8; 64];
            raw.copy_from_slice(&signature[2..66]);
            (
                signable_tree(&self.key, &hash, batch.length, batch.fork)?,
                raw,
            )
        };

        crate::verify(&key, &msg, Some(&Signature::from_bytes(&raw)))
    }

    pub(crate) fn sign(
        &self,
        batch: &MerkleTreeChangeset,
        key: &SigningKey,
    ) -> Result<Vec<u8>, HypercoreError> {
        let public = key.verifying_key().to_bytes();
        let signer = self
            .manifest
            .signers
            .iter()
            .position(|s| s.public_key == public)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Public key is not a declared signer".into(),
            })?;
        let hash = batch.hash();
        let msg = if self.compat {
            signable_tree_compat(&hash, batch.length, batch.fork, self.legacy)?
        } else if self.manifest.version == 0 {
            signable_tree(
                &self.manifest.signers[signer].namespace,
                &hash,
                batch.length,
                batch.fork,
            )?
        } else {
            signable_tree(&self.signing_context, &hash, batch.length, batch.fork)?
        };
        let raw = sign(key, &msg).to_bytes();

        // JS returns the raw partial signature for compat/v0 and for multi-signer
        // manifests. Only a one-signer v1+ manifest is self-assembled here.
        if self.compat || self.manifest.version == 0 || self.manifest.signers.len() != 1 {
            return Ok(raw.to_vec());
        }

        MultiSignature {
            proofs: vec![MultiSignatureProof {
                signer: signer as u64,
                signature: raw,
                patch: 0,
            }],
            patch: vec![],
        }
        .encode_vec()
    }

    pub(crate) fn verify(
        &self,
        batch: &MerkleTreeChangeset,
        signature: &[u8],
    ) -> Result<(), HypercoreError> {
        if self.manifest.version != 0
            && let Some(p) = &self.manifest.prologue
        {
            if batch.length <= p.length {
                if batch.length == p.length && batch.hash().as_ref() == p.hash {
                    return Ok(());
                }
                return Err(HypercoreError::InvalidSignature {
                    context: "Tree does not match manifest prologue".into(),
                });
            }
        }

        if self.compat
            || (self.manifest.version == 0
                && !self.manifest.allow_patch
                && self.manifest.signers.len() == 1)
        {
            let raw: [u8; 64] =
                signature
                    .try_into()
                    .map_err(|_| HypercoreError::InvalidSignature {
                        context: "Compat/single-signer v0 signature must be 64 bytes".into(),
                    })?;
            return self.verify_raw(batch, 0, &raw);
        }

        if self.manifest.quorum == 0 {
            return Err(HypercoreError::InvalidSignature {
                context: "Manifest has zero quorum and no matching prologue".into(),
            });
        }

        if self.manifest.version == 0 {
            let multi = MultiSignatureV0::decode(signature).map_err(|err| {
                HypercoreError::InvalidSignature {
                    context: format!("Invalid version-0 multisignature: {err}"),
                }
            })?;
            if (multi.proofs.len() as u64) < self.manifest.quorum {
                return Err(HypercoreError::InvalidSignature {
                    context: "Not enough multisig proofs".into(),
                });
            }
            let quorum = usize::try_from(self.manifest.quorum).map_err(|_| {
                HypercoreError::InvalidSignature {
                    context: "Manifest quorum does not fit this target's address space".into(),
                }
            })?;
            let mut seen = vec![false; self.manifest.signers.len()];
            for proof in multi.proofs.iter().take(quorum) {
                let signer = usize::try_from(proof.signer).map_err(|_| {
                    HypercoreError::InvalidSignature {
                        context: "Signer index overflow".into(),
                    }
                })?;
                if signer >= seen.len() || seen[signer] {
                    return Err(HypercoreError::InvalidSignature {
                        context: "Invalid or duplicate signer in multisig".into(),
                    });
                }
                seen[signer] = true;
                let tree = match &proof.patch {
                    Some(patch) if self.manifest.allow_patch => {
                        self.patched_batch(batch, &multi.patch, patch.length)?
                    }
                    _ => batch.clone(),
                };
                self.verify_raw(&tree, signer, &proof.signature)?;
            }
            return Ok(());
        }

        let multi =
            MultiSignature::decode(signature).map_err(|err| HypercoreError::InvalidSignature {
                context: format!("Invalid multisignature: {err}"),
            })?;
        if (multi.proofs.len() as u64) < self.manifest.quorum {
            return Err(HypercoreError::InvalidSignature {
                context: "Not enough multisig proofs".into(),
            });
        }
        let quorum = usize::try_from(self.manifest.quorum).map_err(|_| {
            HypercoreError::InvalidSignature {
                context: "Manifest quorum does not fit this target's address space".into(),
            }
        })?;
        let mut seen = vec![false; self.manifest.signers.len()];
        for proof in multi.proofs.iter().take(quorum) {
            let signer =
                usize::try_from(proof.signer).map_err(|_| HypercoreError::InvalidSignature {
                    context: "Signer index overflow".into(),
                })?;
            if signer >= seen.len() || seen[signer] {
                return Err(HypercoreError::InvalidSignature {
                    context: "Invalid or duplicate signer in multisig".into(),
                });
            }
            seen[signer] = true;
            let tree = if proof.patch != 0 && self.manifest.allow_patch {
                self.patched_batch(batch, &multi.patch, proof.patch)?
            } else {
                batch.clone()
            };
            self.verify_raw(&tree, signer, &proof.signature)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::manifest_hash;
    use crate::crypto::{ManifestSigner, default_signer_manifest};

    #[test]
    fn fully_remote_recovery_authenticates_signer_zero_not_full_quorum() {
        let first = SigningKey::from_bytes(&[7; 32]);
        let second = SigningKey::from_bytes(&[9; 32]);
        let mut manifest = default_signer_manifest(first.verifying_key().to_bytes());
        manifest
            .signers
            .push(ManifestSigner::new(second.verifying_key().to_bytes()));
        manifest.quorum = 2;
        let key = manifest_hash(&manifest).unwrap();
        let verifier = Verifier::new(manifest, key, false, false).unwrap();
        let batch = MerkleTreeChangeset::new(0, 0, 0, vec![]);
        let msg = signable_tree(&key, &batch.hash(), 0, 0).unwrap();
        let raw = sign(&first, &msg).to_bytes();
        let encoded = MultiSignature::single(raw).encode_vec().unwrap();

        verifier
            .verify_fully_remote_recovery(&batch, &encoded)
            .unwrap();
        assert!(verifier.verify(&batch, &encoded).is_err());
    }
}
