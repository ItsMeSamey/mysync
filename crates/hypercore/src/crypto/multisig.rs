use compact_encoding::{CompactEncoding, EncodingError, take_array, write_slice};
use hypercore_schema::Node;

use crate::{HypercoreError, tree::MAX_TREE_INDEX};

//// One signer proof in Hypercore's version 1+ multisignature encoding.
const MAX_COMPACT_ARRAY_LEN: usize = 0x100000;

/// One signer proof in Hypercore's version 1+ multisignature encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiSignatureProof {
    /// Index of the signer in the manifest.
    pub signer: u64,
    /// Raw Ed25519 signature.
    pub signature: [u8; 64],
    /// Number of blocks this proof patches beyond the common signed length.
    pub patch: u64,
}

/// Decoded Hypercore version 1+ multisignature.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiSignature {
    /// Signer proofs. Only the first manifest quorum proofs participate in verification.
    pub proofs: Vec<MultiSignatureProof>,
    /// Deduplicated Merkle nodes used by patched signer proofs.
    pub patch: Vec<Node>,
}

/// One signer proof in Hypercore's legacy manifest-v0 multisignature encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiSignatureV0Proof {
    /// Index of the signer in the manifest.
    pub signer: u64,
    /// Raw Ed25519 signature.
    pub signature: [u8; 64],
    /// Optional compressed patch descriptor.
    pub patch: Option<MultiSignatureV0Patch>,
}

/// Legacy manifest-v0 patch descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiSignatureV0Patch {
    /// First block covered by the patch.
    pub start: u64,
    /// Number of patched blocks.
    pub length: u64,
    /// Indices into the multisignature's shared patch-node array.
    pub nodes: Vec<u64>,
}

/// Decoded Hypercore manifest-v0 multisignature.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiSignatureV0 {
    /// Signer proofs.
    pub proofs: Vec<MultiSignatureV0Proof>,
    /// Shared Merkle patch nodes.
    pub patch: Vec<Node>,
}

/// Partial signature input accepted by [`assemble_multisig`].
///
/// This mirrors `lib/multisig.js#partialSignature`: `patch` is the number of
/// blocks between the common signed length and the tree length authenticated by
/// `signature`, while `nodes` contains the Merkle upgrade nodes needed to reach it.
#[derive(Debug, Clone, PartialEq)]
pub struct PartialSignature {
    /// Index of the signer in the manifest.
    pub signer: u64,
    /// Raw Ed25519 signature.
    pub signature: [u8; 64],
    /// Number of blocks patched beyond the common signed length.
    pub patch: u64,
    /// Merkle nodes needed by the patch.
    pub nodes: Vec<Node>,
}

/// Return the longest length that at least `quorum` writers can authenticate.
///
/// Equivalent to Hypercore JS `multisig.signableLength`. A zero quorum is
/// treated as one, and zero is returned when there are fewer writers than the
/// requested quorum.
pub fn signable_length(lengths: &[u64], quorum: usize) -> u64 {
    let quorum = quorum.max(1);
    if quorum > lengths.len() {
        return 0;
    }
    let mut sorted = lengths.to_vec();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    sorted[quorum - 1]
}

/// Assemble Hypercore's current multisignature encoding from partial signatures.
///
/// Patch nodes are deduplicated by flat-tree index exactly as in Hypercore JS.
pub fn assemble_multisig(inputs: &[PartialSignature]) -> Result<Vec<u8>, HypercoreError> {
    use std::collections::HashSet;

    let mut proofs = Vec::with_capacity(inputs.len());
    let mut patch = Vec::new();
    let mut seen = HashSet::new();

    for input in inputs {
        for node in &input.nodes {
            if seen.insert(node.index) {
                patch.push(node.clone());
            }
        }
        proofs.push(MultiSignatureProof {
            signer: input.signer,
            signature: input.signature,
            patch: input.patch,
        });
    }

    MultiSignature { proofs, patch }.encode_vec()
}

/// Assemble the legacy manifest-v0 multisignature encoding.
///
/// Version 0 stores a compact per-proof patch descriptor whose `nodes` entries
/// index a shared node array. Nodes are deduplicated by their complete
/// `(index, length, hash)` identity, matching Hypercore JS `assemblev0`.
pub fn assemble_multisig_v0(inputs: &[PartialSignature]) -> Result<Vec<u8>, HypercoreError> {
    let mut proofs = Vec::with_capacity(inputs.len());
    let mut patch = Vec::<Node>::new();

    for input in inputs {
        let compressed = if input.patch == 0 {
            None
        } else {
            let last = input
                .nodes
                .last()
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "A patched v0 multisignature proof requires Merkle nodes".into(),
                })?;
            if input.nodes.iter().any(|node| node.index > MAX_TREE_INDEX) {
                return Err(HypercoreError::BadArgument {
                    context: "V0 multisignature patch node exceeds Merkle storage address space"
                        .into(),
                });
            }
            let right_span = flat_tree::right_span(last.index);
            if right_span > MAX_TREE_INDEX {
                return Err(HypercoreError::BadArgument {
                    context: "V0 multisignature patch span exceeds Merkle storage address space"
                        .into(),
                });
            }
            let start =
                (right_span / 2)
                    .checked_add(1)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "V0 multisignature patch start overflow".into(),
                    })?;
            let mut nodes = Vec::with_capacity(input.nodes.len());

            for node in &input.nodes {
                let index = patch.iter().position(|existing| {
                    existing.index == node.index
                        && existing.length == node.length
                        && existing.hash == node.hash
                });
                nodes.push(match index {
                    Some(index) => index as u64,
                    None => {
                        patch.push(node.clone());
                        (patch.len() - 1) as u64
                    }
                });
            }

            Some(MultiSignatureV0Patch {
                start,
                length: input.patch,
                nodes,
            })
        };

        proofs.push(MultiSignatureV0Proof {
            signer: input.signer,
            signature: input.signature,
            patch: compressed,
        });
    }

    MultiSignatureV0 { proofs, patch }.encode_vec()
}

fn node_size(node: &Node) -> Result<usize, EncodingError> {
    if node.index > MAX_TREE_INDEX {
        return Err(EncodingError::invalid_data(
            "node index exceeds Merkle storage address space",
        ));
    }
    if node.hash.len() != 32 {
        return Err(EncodingError::invalid_data("node hash must be 32 bytes"));
    }
    Ok(crate::encoding::uint_encoded_size(node.index)?
        + crate::encoding::uint_encoded_size(node.length)?
        + 32)
}

fn encode_node<'a>(node: &Node, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    if node.index > MAX_TREE_INDEX {
        return Err(EncodingError::invalid_data(
            "node index exceeds Merkle storage address space",
        ));
    }
    if node.hash.len() != 32 {
        return Err(EncodingError::invalid_data("node hash must be 32 bytes"));
    }
    let rest = crate::encoding::encode_uint(node.index, buffer)?;
    let rest = crate::encoding::encode_uint(node.length, rest)?;
    write_slice(&node.hash, rest)
}

fn decode_node(buffer: &[u8]) -> Result<(Node, &[u8]), EncodingError> {
    let (index, rest) = crate::encoding::decode_uint(buffer)?;
    if index > MAX_TREE_INDEX {
        return Err(EncodingError::invalid_data(
            "node index exceeds Merkle storage address space",
        ));
    }
    let (length, rest) = crate::encoding::decode_uint(rest)?;
    let (hash, rest) = take_array::<32>(rest)?;
    Ok((Node::new(index, hash.to_vec(), length), rest))
}

fn node_array_size(nodes: &[Node]) -> Result<usize, EncodingError> {
    let mut size = crate::encoding::uint_encoded_size(nodes.len() as u64)?;
    for n in nodes {
        size += node_size(n)?;
    }
    Ok(size)
}

fn encode_nodes<'a>(nodes: &[Node], buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let mut rest = crate::encoding::encode_uint(nodes.len() as u64, buffer)?;
    for n in nodes {
        rest = encode_node(n, rest)?;
    }
    Ok(rest)
}

fn decode_nodes(buffer: &[u8]) -> Result<(Vec<Node>, &[u8]), EncodingError> {
    let (len, mut rest) = crate::encoding::decode_uint(buffer)?;
    let len =
        usize::try_from(len).map_err(|_| EncodingError::invalid_data("node array too large"))?;
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data("node array is too large"));
    }
    // A node is two non-empty compact uints plus a fixed 32-byte hash.
    if len > rest.len() / 34 {
        return Err(EncodingError::invalid_data(
            "node array exceeds multisignature length",
        ));
    }
    let mut nodes = Vec::with_capacity(len);
    for _ in 0..len {
        let (n, next) = decode_node(rest)?;
        nodes.push(n);
        rest = next;
    }
    Ok((nodes, rest))
}

impl MultiSignature {
    /// Construct a single-signer multisignature.
    pub fn single(signature: [u8; 64]) -> Self {
        Self {
            proofs: vec![MultiSignatureProof {
                signer: 0,
                signature,
                patch: 0,
            }],
            patch: vec![],
        }
    }

    /// Encode this multisignature using Hypercore compact encoding.
    pub fn encode_vec(&self) -> Result<Vec<u8>, HypercoreError> {
        let mut size = crate::encoding::uint_encoded_size(self.proofs.len() as u64)?;
        for p in &self.proofs {
            size += crate::encoding::uint_encoded_size(p.signer)?
                + 64
                + crate::encoding::uint_encoded_size(p.patch)?;
        }
        size += node_array_size(&self.patch)?;
        let mut out = vec![0u8; size];
        let mut rest = crate::encoding::encode_uint(self.proofs.len() as u64, &mut out)?;
        for p in &self.proofs {
            rest = crate::encoding::encode_uint(p.signer, rest)?;
            rest = write_slice(&p.signature, rest)?;
            rest = crate::encoding::encode_uint(p.patch, rest)?;
        }
        rest = encode_nodes(&self.patch, rest)?;
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    /// Decode a Hypercore multisignature.
    pub fn decode(data: &[u8]) -> Result<Self, HypercoreError> {
        let (len, mut rest) = crate::encoding::decode_uint(data)?;
        let len = usize::try_from(len).map_err(|_| HypercoreError::BadArgument {
            context: "multisig proof array too large".into(),
        })?;
        if len > MAX_COMPACT_ARRAY_LEN {
            return Err(HypercoreError::BadArgument {
                context: "multisig proof array is too large".into(),
            });
        }
        // signer uint + 64-byte signature + patch uint is at least 66 bytes.
        if len > rest.len() / 66 {
            return Err(HypercoreError::BadArgument {
                context: "multisig proof array exceeds signature length".into(),
            });
        }
        let mut proofs = Vec::with_capacity(len);
        for _ in 0..len {
            let (signer, next) = crate::encoding::decode_uint(rest)?;
            let (signature, next) = take_array::<64>(next)?;
            let (patch, next) = crate::encoding::decode_uint(next)?;
            proofs.push(MultiSignatureProof {
                signer,
                signature,
                patch,
            });
            rest = next;
        }
        let (patch, _) = decode_nodes(rest)?;
        Ok(Self { proofs, patch })
    }
}

impl MultiSignatureV0 {
    /// Encode this multisignature using Hypercore compact encoding.
    pub fn encode_vec(&self) -> Result<Vec<u8>, HypercoreError> {
        let mut size = crate::encoding::uint_encoded_size(self.proofs.len() as u64)?;
        for proof in &self.proofs {
            size += 0u64.encoded_size()?;
            size += crate::encoding::uint_encoded_size(proof.signer)? + 64;
            if let Some(patch) = &proof.patch {
                size += crate::encoding::uint_encoded_size(patch.start)?
                    + crate::encoding::uint_encoded_size(patch.length)?;
                size += crate::encoding::uint_encoded_size(patch.nodes.len() as u64)?;
                for index in &patch.nodes {
                    size += crate::encoding::uint_encoded_size(*index)?;
                }
            }
        }
        size += node_array_size(&self.patch)?;

        let mut out = vec![0u8; size];
        let mut rest = crate::encoding::encode_uint(self.proofs.len() as u64, &mut out)?;
        for proof in &self.proofs {
            rest = (proof.patch.is_some() as u64).encode(rest)?;
            rest = crate::encoding::encode_uint(proof.signer, rest)?;
            rest = write_slice(&proof.signature, rest)?;
            if let Some(patch) = &proof.patch {
                rest = crate::encoding::encode_uint(patch.start, rest)?;
                rest = crate::encoding::encode_uint(patch.length, rest)?;
                rest = crate::encoding::encode_uint(patch.nodes.len() as u64, rest)?;
                for index in &patch.nodes {
                    rest = crate::encoding::encode_uint(*index, rest)?;
                }
            }
        }
        rest = encode_nodes(&self.patch, rest)?;
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    /// Decode a Hypercore multisignature.
    pub fn decode(data: &[u8]) -> Result<Self, HypercoreError> {
        let (len, mut rest) = crate::encoding::decode_uint(data)?;
        let len = usize::try_from(len).map_err(|_| HypercoreError::BadArgument {
            context: "multisig proof array too large".into(),
        })?;
        if len > MAX_COMPACT_ARRAY_LEN {
            return Err(HypercoreError::BadArgument {
                context: "v0 multisig proof array is too large".into(),
            });
        }
        // flags uint + signer uint + 64-byte signature is at least 66 bytes.
        if len > rest.len() / 66 {
            return Err(HypercoreError::BadArgument {
                context: "v0 multisig proof array exceeds signature length".into(),
            });
        }
        let mut proofs = Vec::with_capacity(len);
        for _ in 0..len {
            let (flags, next) = crate::encoding::decode_uint(rest)?;
            let (signer, next) = crate::encoding::decode_uint(next)?;
            let (signature, mut next) = take_array::<64>(next)?;
            let patch = if flags & 1 != 0 {
                let (start, n) = crate::encoding::decode_uint(next)?;
                let (length, n) = crate::encoding::decode_uint(n)?;
                let (nodes_len, mut n) = crate::encoding::decode_uint(n)?;
                let nodes_len =
                    usize::try_from(nodes_len).map_err(|_| HypercoreError::BadArgument {
                        context: "patch index array too large".into(),
                    })?;
                if nodes_len > MAX_COMPACT_ARRAY_LEN {
                    return Err(HypercoreError::BadArgument {
                        context: "patch index array is too large".into(),
                    });
                }
                // Every compact uint occupies at least one byte.
                if nodes_len > n.len() {
                    return Err(HypercoreError::BadArgument {
                        context: "patch index array exceeds signature length".into(),
                    });
                }
                let mut nodes = Vec::with_capacity(nodes_len);
                for _ in 0..nodes_len {
                    let (idx, r) = crate::encoding::decode_uint(n)?;
                    nodes.push(idx);
                    n = r;
                }
                next = n;
                Some(MultiSignatureV0Patch {
                    start,
                    length,
                    nodes,
                })
            } else {
                None
            };
            proofs.push(MultiSignatureV0Proof {
                signer,
                signature,
                patch,
            });
            rest = next;
        }
        let (patch, _) = decode_nodes(rest)?;
        Ok(Self { proofs, patch })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(index: u64, byte: u8, length: u64) -> Node {
        Node::new(index, vec![byte; 32], length)
    }

    fn compact_uint(value: u64) -> Vec<u8> {
        let mut out = vec![0; value.encoded_size().unwrap()];
        value.encode(&mut out).unwrap();
        out
    }

    #[test]
    fn decode_rejects_impossible_proof_counts_before_allocation() {
        let encoded = compact_uint(u64::MAX);
        assert!(MultiSignature::decode(&encoded).is_err());
        assert!(MultiSignatureV0::decode(&encoded).is_err());
    }

    #[test]
    fn decode_rejects_unrepresentable_node_index_before_node_construction() {
        let mut encoded = compact_uint(0);
        encoded.extend(compact_uint(1));
        encoded.extend(compact_uint(u64::MAX));
        encoded.extend(compact_uint(1));
        encoded.extend([7u8; 32]);

        assert!(MultiSignature::decode(&encoded).is_err());
        assert!(MultiSignatureV0::decode(&encoded).is_err());
    }

    #[test]
    fn assemble_v0_roundtrips_shared_patch_indices() {
        let a = node(2, 1, 4);
        let b = node(5, 2, 8);
        let inputs = [
            PartialSignature {
                signer: 0,
                signature: [3; 64],
                patch: 2,
                nodes: vec![a.clone(), b.clone()],
            },
            PartialSignature {
                signer: 1,
                signature: [4; 64],
                patch: 1,
                nodes: vec![b.clone()],
            },
        ];

        let encoded = assemble_multisig_v0(&inputs).unwrap();
        let decoded = MultiSignatureV0::decode(&encoded).unwrap();
        assert_eq!(decoded.patch, vec![a, b]);
        assert_eq!(decoded.proofs.len(), 2);
        assert_eq!(decoded.proofs[0].patch.as_ref().unwrap().nodes, vec![0, 1]);
        assert_eq!(decoded.proofs[1].patch.as_ref().unwrap().nodes, vec![1]);
    }

    #[test]
    fn decoders_ignore_trailing_extension_bytes_like_compact_encoding_js() {
        let multi = MultiSignature::single([3; 64]);
        let mut encoded = multi.encode_vec().unwrap();
        encoded.extend_from_slice(&[0xff, 1, 2]);
        assert_eq!(MultiSignature::decode(&encoded).unwrap().proofs.len(), 1);

        let v0 = MultiSignatureV0 {
            proofs: vec![MultiSignatureV0Proof {
                signer: 0,
                signature: [4; 64],
                patch: None,
            }],
            patch: vec![],
        };
        let mut encoded = v0.encode_vec().unwrap();
        encoded.extend_from_slice(&[0xff, 1, 2]);
        assert_eq!(MultiSignatureV0::decode(&encoded).unwrap().proofs.len(), 1);
    }

    #[test]
    fn encoders_reject_uints_javascript_cannot_represent() {
        let unsafe_uint = crate::encoding::JS_MAX_SAFE_UINT + 1;
        let signature = [0u8; 64];
        let multi = MultiSignature {
            proofs: vec![MultiSignatureProof {
                signer: unsafe_uint,
                signature,
                patch: 0,
            }],
            patch: vec![],
        };
        assert!(multi.encode_vec().is_err());

        let multi = MultiSignature {
            proofs: vec![MultiSignatureProof {
                signer: 0,
                signature,
                patch: 0,
            }],
            patch: vec![Node::new(0, vec![1; 32], unsafe_uint)],
        };
        assert!(multi.encode_vec().is_err());
    }

    #[test]
    fn assemble_v0_rejects_unrepresentable_patch_node_index() {
        let mut invalid = Node::new_blank(u64::MAX);
        invalid.hash = vec![1; 32];
        invalid.length = 1;
        let input = PartialSignature {
            signer: 0,
            signature: [0; 64],
            patch: 1,
            nodes: vec![invalid],
        };
        assert!(matches!(
            assemble_multisig_v0(&[input]),
            Err(HypercoreError::BadArgument { .. })
        ));
    }

    #[test]
    fn arbitrary_multisignature_payloads_never_panic() {
        let mut state = 0xa076_1d64_78bd_642fu64;
        for _ in 0..10_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = (state as usize) & 0xff;
            let mut bytes = vec![0u8; len];
            for byte in &mut bytes {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *byte = state as u8;
            }
            let _ = MultiSignature::decode(&bytes);
            let _ = MultiSignatureV0::decode(&bytes);
        }
    }
}
