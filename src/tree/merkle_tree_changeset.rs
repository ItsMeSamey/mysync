use ed25519_dalek::SigningKey;

use crate::{HypercoreError, crypto::Verifier};
use hypercore_schema::{Hash, Node};

use super::merkle_tree::MAX_TREE_INDEX;

/// Incremental Merkle-tree mutation batch (Hypercore JS `MerkleTreeBatch`).
#[derive(Debug, Clone)]
pub(crate) struct MerkleTreeChangeset {
    pub(crate) length: u64,
    pub(crate) ancestors: u64,
    pub(crate) byte_length: u64,
    pub(crate) batch_length: u64,
    pub(crate) fork: u64,
    pub(crate) roots: Vec<Node>,
    pub(crate) nodes: Vec<Node>,
    pub(crate) hash: Option<Box<[u8]>>,
    pub(crate) signature: Option<Box<[u8]>>,
    pub(crate) upgraded: bool,
    pub(crate) original_tree_length: u64,
    pub(crate) original_tree_fork: u64,
}

impl MerkleTreeChangeset {
    pub(crate) fn new(length: u64, byte_length: u64, fork: u64, roots: Vec<Node>) -> Self {
        Self {
            length,
            ancestors: length,
            byte_length,
            batch_length: 0,
            fork,
            roots,
            nodes: vec![],
            hash: None,
            signature: None,
            upgraded: false,
            original_tree_length: length,
            original_tree_fork: fork,
        }
    }

    pub(crate) fn append(&mut self, data: &[u8]) -> Result<usize, HypercoreError> {
        let len = data.len();
        let batch_length =
            self.batch_length
                .checked_add(1)
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Merkle batch length overflow".into(),
                })?;
        let head = self
            .length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Merkle tree length overflow".into(),
            })?;
        if head > MAX_TREE_INDEX {
            return Err(HypercoreError::InvalidOperation {
                context: "Merkle tree exceeds storage address space".into(),
            });
        }
        let mut iter = flat_tree::Iterator::new(head);
        let node = Node::new(head, Hash::data(data).as_bytes().to_vec(), len as u64);
        self.append_root(node, &mut iter)?;
        self.batch_length = batch_length;
        Ok(len)
    }

    pub(crate) fn append_root(
        &mut self,
        node: Node,
        iter: &mut flat_tree::Iterator,
    ) -> Result<(), HypercoreError> {
        if node.index > MAX_TREE_INDEX || node.index > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::InvalidOperation {
                context: "Merkle node index exceeds JavaScript's safe integer range".into(),
            });
        }
        let length = self.length.checked_add(iter.factor() / 2).ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: "Merkle tree length overflow".into(),
            }
        })?;
        let head = length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Merkle tree length overflow".into(),
            })?;
        if head > MAX_TREE_INDEX {
            return Err(HypercoreError::InvalidOperation {
                context: "Merkle tree exceeds storage address space".into(),
            });
        }
        let byte_length = self.byte_length.checked_add(node.length).ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: "Merkle tree byte length overflow".into(),
            }
        })?;
        if byte_length > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::InvalidOperation {
                context: "Merkle tree byte length exceeds JavaScript's maximum safe integer".into(),
            });
        }

        // Stage the merge chain before mutating the batch. A malformed remote
        // proof can overflow while hashing a parent; do not leave a half-mutated
        // batch in that case. Only the O(log n) new parent chain is cloned, not
        // the existing root set on every append.
        let mut nodes = vec![node.clone()];
        let mut root = node;
        let mut merged_roots = 0usize;

        while merged_roots < self.roots.len() {
            let b = &self.roots[self.roots.len() - 1 - merged_roots];
            if iter.sibling() != b.index {
                iter.sibling();
                break;
            }

            let parent_length = root.length.checked_add(b.length).ok_or_else(|| {
                HypercoreError::InvalidOperation {
                    context: "Merkle parent byte length overflow".into(),
                }
            })?;
            if parent_length > crate::encoding::JS_MAX_SAFE_UINT {
                return Err(HypercoreError::InvalidOperation {
                    context: "Merkle parent byte length exceeds JavaScript's maximum safe integer"
                        .into(),
                });
            }
            let node = Node::new(
                iter.parent(),
                Hash::parent(&root, b).as_bytes().into(),
                parent_length,
            );
            if node.index > MAX_TREE_INDEX || node.index > crate::encoding::JS_MAX_SAFE_UINT {
                return Err(HypercoreError::InvalidOperation {
                    context: "Merkle parent index exceeds JavaScript's safe integer range".into(),
                });
            }
            nodes.push(node.clone());
            root = node;
            merged_roots += 1;
        }

        self.upgraded = true;
        self.length = length;
        self.byte_length = byte_length;
        self.roots.truncate(self.roots.len() - merged_roots);
        self.roots.push(root);
        self.nodes.extend(nodes);
        Ok(())
    }

    /// Hash and sign using the core's manifest verifier.
    pub(crate) fn hash_and_sign(
        &mut self,
        verifier: &Verifier,
        signing_key: &SigningKey,
    ) -> Result<(), HypercoreError> {
        let hash = self.hash();
        let signature = verifier.sign(self, signing_key)?.into_boxed_slice();
        self.hash = Some(hash);
        self.signature = Some(signature);
        Ok(())
    }

    /// Verify and attach an encoded Hypercore signature/multisignature.
    pub(crate) fn verify_and_set_signature(
        &mut self,
        signature: &[u8],
        verifier: &Verifier,
    ) -> Result<(), HypercoreError> {
        verifier.verify(self, signature)?;
        self.hash = Some(self.hash());
        self.signature = Some(signature.to_vec().into_boxed_slice());
        Ok(())
    }

    /// Calculate the tree hash for this batch.
    pub(crate) fn hash(&self) -> Box<[u8]> {
        Hash::tree(&self.roots).as_bytes().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merkle_sizes_reject_values_javascript_uint64_cannot_hash() {
        let mut changeset =
            MerkleTreeChangeset::new(0, crate::encoding::JS_MAX_SAFE_UINT, 0, vec![]);
        let mut iter = flat_tree::Iterator::new(0);
        let node = Node::new(0, vec![1; 32], 1);
        assert!(changeset.append_root(node, &mut iter).is_err());

        let root = Node::new(0, vec![2; 32], crate::encoding::JS_MAX_SAFE_UINT);
        let mut changeset = MerkleTreeChangeset::new(1, 0, 0, vec![root]);
        let mut iter = flat_tree::Iterator::new(2);
        let node = Node::new(2, vec![3; 32], 1);
        assert!(changeset.append_root(node, &mut iter).is_err());

        let mut changeset = MerkleTreeChangeset::new(0, 0, 0, vec![]);
        let mut iter = flat_tree::Iterator::new(crate::encoding::JS_MAX_SAFE_UINT + 1);
        let node = Node::new(crate::encoding::JS_MAX_SAFE_UINT + 1, vec![4; 32], 0);
        assert!(changeset.append_root(node, &mut iter).is_err());
    }
}
