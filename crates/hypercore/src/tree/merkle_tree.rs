use compact_encoding::{
    EncodingError, FixedWidthEncoding, FixedWidthU64, as_array, map_decode, to_encoded_bytes,
};
use futures::future::Either;
type IntMap<V> = intmap::IntMap<u64, V>;
#[cfg(feature = "cache")]
use moka::sync::Cache;

use crate::Store;
#[cfg(feature = "cache")]
use crate::common::cache::CacheOptions;
use crate::common::{HypercoreError, NodeByteRange, ValuelessProof};
use crate::common::{StoreInfo, StoreInfoInstruction};
use crate::messages::{
    DataBlock, DataHash, DataSeek, DataUpgrade, Proof, RequestBlock, RequestSeek, RequestUpgrade,
};
use crate::oplog::HeaderTree;
use hypercore_schema::{Hash, Node};

use super::MerkleTreeChangeset;
#[cfg(feature = "replication")]
use super::{ReorgBatch, ReorgWant};

/// Merkle tree.
/// See https://github.com/hypercore-protocol/hypercore/blob/master/lib/merkle-tree.js
#[derive(Debug, Clone)]
pub(crate) struct MerkleTree {
    pub(crate) roots: Vec<Node>,
    pub(crate) length: u64,
    pub(crate) byte_length: u64,
    pub(crate) fork: u64,
    pub(crate) signature: Option<Box<[u8]>>,
    unflushed: IntMap<Node>,
    truncated: bool,
    truncate_to: u64,
    #[cfg(feature = "cache")]
    node_cache: Option<Cache<u64, Node>>,
}

pub(super) const NODE_SIZE: u64 = 40;
// Bound each storage write while amortizing the disk backend's durable sync.
const MAX_FLUSH_NODES: usize = (64 * 1024) / NODE_SIZE as usize;
// Every persisted Merkle node is addressed as `index * NODE_SIZE`. Reject
// larger flat-tree indices before arithmetic can wrap the storage offset.
pub(crate) const MAX_TREE_INDEX: u64 = u64::MAX / NODE_SIZE;

#[derive(Debug)]
pub(crate) struct MerkleTreeFlushCheckpoint {
    unflushed: IntMap<Node>,
    truncated: bool,
    truncate_to: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogicalSeekResult {
    Found(u64, u64),
    Pending { start: u64, end: u64 },
}

impl MerkleTree {
    /// Opens MerkleTree, based on read infos.
    pub(crate) fn open(
        header_tree: &HeaderTree,
        infos: Option<&[StoreInfo]>,
        #[cfg(feature = "cache")] node_cache_options: &Option<CacheOptions>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, Self>, HypercoreError> {
        let head =
            header_tree
                .length
                .checked_mul(2)
                .ok_or_else(|| HypercoreError::CorruptStorage {
                    store: Store::Tree,
                    context: Some("Stored tree length overflows flat-tree indexing".into()),
                })?;
        if head > MAX_TREE_INDEX {
            return Err(HypercoreError::CorruptStorage {
                store: Store::Tree,
                context: Some("Stored tree is too large for Merkle storage offsets".into()),
            });
        }
        let root_indices = get_root_indices(&header_tree.length);
        if root_indices
            .iter()
            .any(|&index| index > crate::encoding::JS_MAX_SAFE_UINT)
        {
            return Err(HypercoreError::CorruptStorage {
                store: Store::Tree,
                context: Some(
                    "Stored Merkle root index exceeds JavaScript's safe integer range".into(),
                ),
            });
        }

        match infos {
            None => Ok(Either::Left(
                root_indices
                    .iter()
                    .map(|&index| {
                        StoreInfoInstruction::new_content_allow_miss(
                            Store::Tree,
                            NODE_SIZE * index,
                            NODE_SIZE,
                        )
                    })
                    .collect::<Vec<StoreInfoInstruction>>()
                    .into_boxed_slice(),
            )),
            Some(infos) => {
                let mut roots: Vec<Node> = Vec::with_capacity(infos.len());
                let mut byte_length: u64 = 0;
                let mut length: u64 = 0;
                let missing_root = infos.iter().any(|info| info.miss || info.data.is_none());

                if !missing_root {
                    if infos.len() != root_indices.len() {
                        return Err(HypercoreError::CorruptStorage {
                            store: Store::Tree,
                            context: Some("Incorrect number of stored Merkle roots".into()),
                        });
                    }
                    for i in 0..root_indices.len() {
                        let index = root_indices[i];
                        if index != index_from_info(&infos[i]) {
                            return Err(HypercoreError::CorruptStorage {
                                store: Store::Tree,
                                context: Some(
                                    "Given slices vector not in the correct order".to_string(),
                                ),
                            });
                        }
                        let data = infos[i].data.as_ref().ok_or_else(|| {
                            HypercoreError::CorruptStorage {
                                store: Store::Tree,
                                context: Some(format!(
                                    "stored Merkle root {index} unexpectedly has no data"
                                )),
                            }
                        })?;
                        let node = node_from_bytes(&index, data)?;
                        byte_length = byte_length.checked_add(node.length).ok_or_else(|| {
                            HypercoreError::CorruptStorage {
                                store: Store::Tree,
                                context: Some("Stored Merkle byte length overflow".into()),
                            }
                        })?;
                        // This is totalSpan in Javascript. Root indices are ordered,
                        // but keep the subtraction checked so corrupt storage cannot panic.
                        let span = node
                            .index
                            .checked_sub(length)
                            .and_then(|span| span.checked_add(1))
                            .and_then(|span| span.checked_mul(2))
                            .ok_or_else(|| HypercoreError::CorruptStorage {
                                store: Store::Tree,
                                context: Some("Stored Merkle root span overflow".into()),
                            })?;
                        length = length.checked_add(span).ok_or_else(|| {
                            HypercoreError::CorruptStorage {
                                store: Store::Tree,
                                context: Some("Stored Merkle tree length overflow".into()),
                            }
                        })?;

                        roots.push(node);
                    }
                    if length > 0 {
                        length /= 2;
                    }
                } else {
                    // Hypercore JS opens a non-empty core with missing root nodes in repair mode.
                    // Preserve the authenticated head length/fork while leaving roots empty; the
                    // core layer will prohibit normal mutations and only accept repair proofs.
                    length = header_tree.length;
                }
                let signature = if header_tree.signature.is_empty() {
                    None
                } else {
                    Some(header_tree.signature.clone())
                };

                Ok(Either::Right(Self {
                    #[cfg(feature = "cache")]
                    node_cache: node_cache_options
                        .as_ref()
                        .map(|opts| opts.to_node_cache(roots.clone())),
                    roots,
                    length,
                    byte_length,
                    fork: header_tree.fork,
                    unflushed: IntMap::new(),
                    truncated: false,
                    truncate_to: 0,
                    signature,
                }))
            }
        }
    }

    /// Initialize a changeset for this tree.
    /// This is called batch() in Javascript, see:
    /// https://github.com/hypercore-protocol/hypercore/blob/master/lib/merkle-tree.js
    pub(crate) fn changeset(&self) -> MerkleTreeChangeset {
        MerkleTreeChangeset::new(self.length, self.byte_length, self.fork, self.roots.clone())
    }

    /// Commit a created changeset to the tree.
    pub(crate) fn commit(&mut self, changeset: MerkleTreeChangeset) -> Result<(), HypercoreError> {
        if !self.commitable(&changeset) {
            return Err(HypercoreError::InvalidOperation {
                context: "Tree was modified during changeset, refusing to commit".to_string(),
            });
        }

        if changeset.upgraded {
            self.commit_truncation(&changeset);

            self.roots = changeset.roots;
            self.length = changeset.length;
            self.byte_length = changeset.byte_length;
            self.fork = changeset.fork;
            self.signature = changeset.signature;
        }

        for node in changeset.nodes {
            self.unflushed.insert(node.index, node);
        }

        Ok(())
    }

    /// Move the pending persistence state out of the tree without cloning it.
    /// The checkpoint can be restored after a failed storage write.
    pub(crate) fn take_flush_checkpoint(&mut self) -> MerkleTreeFlushCheckpoint {
        MerkleTreeFlushCheckpoint {
            unflushed: std::mem::take(&mut self.unflushed),
            truncated: std::mem::replace(&mut self.truncated, false),
            truncate_to: std::mem::take(&mut self.truncate_to),
        }
    }

    /// Encode a moved flush checkpoint while retaining the nodes for rollback.
    pub(crate) fn encode_flush_checkpoint(
        checkpoint: &MerkleTreeFlushCheckpoint,
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let mut infos_to_flush = Vec::new();
        if checkpoint.truncated {
            let offset = if checkpoint.truncate_to == 0 {
                0
            } else {
                (checkpoint.truncate_to - 1) * 80 + 40
            };
            infos_to_flush.push(StoreInfo::new_truncate(Store::Tree, offset));
        }
        // Disk writes sync individually. Group only adjacent dirty nodes: filling
        // gaps would overwrite persisted nodes that are absent from this checkpoint.
        // Borrow the checkpoint so an encoding or storage failure remains retryable.
        let mut nodes: Vec<_> = checkpoint.unflushed.iter().map(|(_, node)| node).collect();
        nodes.sort_unstable_by_key(|node| node.index);
        let mut start = 0;
        while start < nodes.len() {
            let mut end = start + 1;
            while end < nodes.len()
                && end - start < MAX_FLUSH_NODES
                && nodes[end - 1].index.checked_add(1) == Some(nodes[end].index)
            {
                end += 1;
            }
            let mut buffer = Vec::with_capacity((end - start) * NODE_SIZE as usize);
            for node in &nodes[start..end] {
                let encoded = (|| {
                    let hash = as_array::<32>(&node.hash)?;
                    Ok::<Box<[u8]>, EncodingError>(to_encoded_bytes!(
                        node.length.as_fixed_width(),
                        hash
                    ))
                })()?;
                buffer.extend_from_slice(&encoded);
            }
            let offset = nodes[start].index.checked_mul(NODE_SIZE).ok_or_else(|| {
                HypercoreError::BadArgument {
                    context: "Merkle tree flush offset overflow".into(),
                }
            })?;
            // Check the final node too; a contiguous run must not hide an invalid
            // address that the original per-node encoder would have rejected.
            nodes[end - 1].index.checked_mul(NODE_SIZE).ok_or_else(|| {
                HypercoreError::BadArgument {
                    context: "Merkle tree flush offset overflow".into(),
                }
            })?;
            infos_to_flush.push(StoreInfo::new_content_owned(
                Store::Tree,
                offset,
                buffer.into_boxed_slice(),
            ));
            start = end;
        }
        Ok(infos_to_flush.into_boxed_slice())
    }

    /// Restore a moved flush checkpoint after persistence failed.
    pub(crate) fn restore_flush_checkpoint(&mut self, checkpoint: MerkleTreeFlushCheckpoint) {
        // There cannot normally be new pending writes while an exclusive `&mut self`
        // flush is awaiting storage. Merge defensively so a future caller cannot lose them.
        let MerkleTreeFlushCheckpoint {
            mut unflushed,
            truncated,
            truncate_to,
        } = checkpoint;
        for (index, node) in unflushed.drain() {
            if self.unflushed.get(index).is_none() {
                self.unflushed.insert(index, node);
            }
        }
        if truncated {
            self.truncate_to = if self.truncated {
                self.truncate_to.min(truncate_to)
            } else {
                truncate_to
            };
            self.truncated = true;
        }
    }

    /// Flush committed made changes to the tree
    pub(crate) fn flush(&mut self) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let mut infos_to_flush: Vec<StoreInfo> = Vec::new();
        if self.truncated {
            infos_to_flush.extend(self.flush_truncation());
        }
        infos_to_flush.extend(self.flush_nodes()?);
        Ok(infos_to_flush.into_boxed_slice())
    }

    /// Resolve a logical byte seek using only Merkle nodes that are logically present.
    ///
    /// This is a direct translation of Hypercore JS `ByteSeeker._seek`: zero-hash
    /// packed-storage metadata is deliberately invisible here, because a missing
    /// child means the seek is unresolved until replication supplies that tree node.
    pub(crate) fn logical_seek(
        &self,
        bytes: u64,
        padding: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, LogicalSeekResult>, HypercoreError> {
        if bytes == 0 {
            return Ok(Either::Right(LogicalSeekResult::Found(0, 0)));
        }

        let nodes = self.infos_to_nodes(infos)?;
        let mut remaining = bytes;
        for root in &self.roots {
            let size = unpadded_node_length(root, padding)?;
            if remaining == size {
                let next = flat_tree::right_span(root.index)
                    .checked_add(2)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Seek index overflow".into(),
                    })?
                    / 2;
                return Ok(Either::Right(LogicalSeekResult::Found(next, 0)));
            }
            if remaining > size {
                remaining -= size;
                continue;
            }

            let mut iter = flat_tree::Iterator::new(root.index);
            while iter.index() & 1 != 0 {
                let left = iter.left_child();
                match self.optional_node(left, &nodes)? {
                    Either::Left(instruction) => {
                        return Ok(Either::Left(vec![instruction].into_boxed_slice()));
                    }
                    Either::Right(Some(node)) => {
                        let size =
                            unpadded_node_length_with_leaves(&node, padding, iter.factor() / 2)?;
                        if size == remaining {
                            let next = iter.right_span().checked_add(2).ok_or_else(|| {
                                HypercoreError::InvalidOperation {
                                    context: "Seek index overflow".into(),
                                }
                            })? / 2;
                            return Ok(Either::Right(LogicalSeekResult::Found(next, 0)));
                        }
                        if size > remaining {
                            continue;
                        }
                        remaining -= size;
                        iter.sibling();
                    }
                    Either::Right(None) => {
                        iter.parent();
                        let start = flat_tree::left_span(iter.index()) / 2;
                        let end = flat_tree::right_span(iter.index()) / 2 + 1;
                        return Ok(Either::Right(LogicalSeekResult::Pending { start, end }));
                    }
                }
            }
            return Ok(Either::Right(LogicalSeekResult::Found(
                iter.index() / 2,
                remaining,
            )));
        }

        Ok(Either::Right(LogicalSeekResult::Pending {
            start: self.length,
            end: 0,
        }))
    }

    /// Get storage byte range of given hypercore index
    pub(crate) fn byte_range(
        &self,
        hypercore_index: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, NodeByteRange>, HypercoreError> {
        let index = self.validate_hypercore_index(hypercore_index)?;
        // Get nodes out of incoming infos
        let nodes: IntMap<Option<Node>> = self.infos_to_nodes(infos)?;

        // Start with getting the requested node, which will get the length
        // of the byte range
        let length_result = self.required_storage_node(index, &nodes)?;

        // As for the offset, that might require fetching a lot more nodes whose
        // lengths to sum
        let offset_result = self.byte_offset_from_nodes(index, &nodes)?;

        // Construct response of either instructions (Left) or the result (Right)
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut byte_range = NodeByteRange {
            index: 0,
            length: 0,
        };
        match length_result {
            Either::Left(instruction) => {
                instructions.push(instruction);
            }
            Either::Right(node) => {
                byte_range.length = node.length;
            }
        }
        match offset_result {
            Either::Left(offset_instructions) => {
                instructions.extend(offset_instructions);
            }
            Either::Right(offset) => {
                byte_range.index = offset;
            }
        }

        if instructions.is_empty() {
            Ok(Either::Right(byte_range))
        } else {
            Ok(Either::Left(instructions.into_boxed_slice()))
        }
    }

    /// Get the byte offset given hypercore index
    pub(crate) fn byte_offset(
        &self,
        hypercore_index: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, u64>, HypercoreError> {
        let index = self.validate_hypercore_index(hypercore_index)?;
        self.byte_offset_from_index(index, infos)
    }

    /// Get the byte offset of hypercore index in a changeset
    pub(crate) fn byte_offset_in_changeset(
        &self,
        hypercore_index: u64,
        changeset: &MerkleTreeChangeset,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, u64>, HypercoreError> {
        if self.length == hypercore_index {
            return Ok(Either::Right(self.byte_length));
        }
        let index = hypercore_index_into_merkle_tree_index(hypercore_index)?;
        // A sparse block can itself be a newly authenticated changeset root.
        // No proof-path node then equals the target leaf, so the ancestry walk
        // below has no `parent`. Its byte offset is nevertheless known exactly:
        // it is the sum of all preceding changeset roots. This occurs on live
        // reorgs when a peer combines a suffix upgrade with the last requested
        // block value.
        if let Some(position) = changeset.roots.iter().position(|root| root.index == index) {
            let mut offset = 0u64;
            for root in changeset.roots.iter().take(position) {
                offset = offset.checked_add(root.length).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Merkle byte offset overflow".into(),
                    }
                })?;
            }
            return Ok(Either::Right(offset));
        }
        let mut iter = flat_tree::Iterator::new(index);
        let mut tree_offset: u64 = 0;
        let mut is_right = false;
        let mut parent: Option<Node> = None;
        for node in &changeset.nodes {
            if node.index == iter.index() {
                if is_right && let Some(parent) = parent {
                    let delta = node.length.checked_sub(parent.length).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Invalid Merkle byte offset ancestry".into(),
                        }
                    })?;
                    tree_offset = tree_offset.checked_add(delta).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Merkle byte offset overflow".into(),
                        }
                    })?;
                }
                parent = Some(node.clone());
                is_right = iter.is_right();
                iter.parent();
            }
        }

        let search_index = if let Some(parent) = parent {
            let r = changeset
                .roots
                .iter()
                .position(|root| root.index == parent.index);
            if let Some(r) = r {
                if r > self.roots.len() {
                    return Err(HypercoreError::InvalidOperation {
                        context: "Merkle changeset root is outside local root prefix".into(),
                    });
                }
                for root in self.roots.iter().take(r) {
                    tree_offset = tree_offset.checked_add(root.length).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Merkle byte offset overflow".into(),
                        }
                    })?;
                }
                return Ok(Either::Right(tree_offset));
            }
            parent.index
        } else {
            index
        };

        match self.byte_offset_from_index(search_index, infos)? {
            Either::Left(instructions) => Ok(Either::Left(instructions)),
            Either::Right(offset) => offset
                .checked_add(tree_offset)
                .map(Either::Right)
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Merkle byte offset overflow".into(),
                }),
        }
    }

    pub(crate) fn add_node(&mut self, node: Node) {
        self.unflushed.insert(node.index, node);
    }

    /// Reconcile tree state after an out-of-band destructive storage audit.
    ///
    /// Authenticated roots remain unchanged, but cached and deferred persistence
    /// entries for physically removed ranges must be forgotten. Otherwise a later
    /// close/flush can resurrect nodes that the audit deliberately pruned.
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn reconcile_storage_node_ranges(&mut self, ranges: &[(u64, u64)]) {
        if ranges.is_empty() {
            return;
        }
        self.unflushed.retain(|index, _| {
            !ranges
                .iter()
                .any(|(start, end)| *start <= index && index < *end)
        });
        #[cfg(feature = "cache")]
        if let Some(cache) = &self.node_cache {
            cache.invalidate_all();
        }
    }

    /// Temporarily overlay authenticated remote roots while validating a repair.
    #[cfg(feature = "replication")]
    pub(crate) fn stage_repair_nodes(&mut self, nodes: &[Node]) {
        for node in nodes {
            #[cfg(feature = "cache")]
            if let Some(cache) = &self.node_cache {
                // The staged value must win over a cached storage node. On
                // rollback a cache miss is sufficient; storage remains intact.
                cache.invalidate(&node.index);
            }
            self.unflushed.insert(node.index, node.clone());
        }
    }

    /// Encode exactly the authenticated remote roots that JS stages in its repair atom.
    /// Ordinary pending Merkle nodes must not be swept into the repair transaction.
    pub(crate) fn repair_node_infos(nodes: &[Node]) -> Result<Vec<StoreInfo>, HypercoreError> {
        let mut infos = Vec::with_capacity(nodes.len());
        for node in nodes {
            let buffer = (|| {
                let hash = as_array::<32>(&node.hash)?;
                Ok::<Box<[u8]>, EncodingError>(to_encoded_bytes!(
                    node.length.as_fixed_width(),
                    hash
                ))
            })()?;
            let offset =
                node.index
                    .checked_mul(NODE_SIZE)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Merkle tree repair offset overflow".into(),
                    })?;
            infos.push(StoreInfo::new_content_owned(Store::Tree, offset, buffer));
        }
        Ok(infos)
    }

    /// Forget a sparse Merkle node logically while retaining its byte length for the
    /// Rust packed block store.
    ///
    /// Hypercore JS can delete the tree record outright because CoreStorage addresses
    /// blocks by index. This implementation stores blocks in one packed byte file, so
    /// later surviving blocks still need the cleared subtree's authenticated byte
    /// length to calculate their offsets. A zero-hash node is therefore persisted as
    /// address metadata; all logical Merkle lookups continue to treat it as missing.
    pub(crate) fn clear_node(
        &mut self,
        index: u64,
        node: Option<&Node>,
    ) -> Result<StoreInfo, HypercoreError> {
        self.unflushed.remove(index);
        #[cfg(feature = "cache")]
        if let Some(cache) = &self.node_cache {
            cache.invalidate(&index);
        }

        let Some(node) = node else {
            let offset =
                index
                    .checked_mul(NODE_SIZE)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Merkle tree clear offset overflow".into(),
                    })?;
            return Ok(StoreInfo::new_delete(Store::Tree, offset, NODE_SIZE));
        };
        let blank = Node::new(index, vec![0; 32], node.length);
        let buffer = (|| {
            let hash = as_array::<32>(&blank.hash)?;
            Ok::<Box<[u8]>, EncodingError>(to_encoded_bytes!(blank.length.as_fixed_width(), hash))
        })()?;
        let offset = index
            .checked_mul(NODE_SIZE)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Merkle tree clear offset overflow".into(),
            })?;
        Ok(StoreInfo::new_content_owned(Store::Tree, offset, buffer))
    }

    /// Load a raw tree node for packed-storage address calculations. Unlike normal
    /// Merkle lookups, zero-hash metadata nodes are returned instead of hidden.
    pub(crate) fn storage_node(
        &self,
        index: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<StoreInfoInstruction, Option<Node>>, HypercoreError> {
        let nodes = self.infos_to_nodes(infos)?;
        self.raw_node(index, &nodes, true)
    }

    pub(crate) fn truncate(
        &self,
        length: u64,
        fork: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, MerkleTreeChangeset>, HypercoreError> {
        let head = length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Tree length overflows flat-tree indexing".into(),
            })?;
        if head > MAX_TREE_INDEX {
            return Err(HypercoreError::BadArgument {
                context: "Tree length exceeds Merkle storage address space".into(),
            });
        }
        let mut full_roots = vec![];
        flat_tree::full_roots(head, &mut full_roots);
        let nodes: IntMap<Option<Node>> = self.infos_to_nodes(infos)?;
        let mut changeset = self.changeset();

        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        for (i, root) in full_roots.iter().enumerate() {
            if i < changeset.roots.len() && changeset.roots[i].index == *root {
                continue;
            }
            while changeset.roots.len() > i {
                changeset.roots.pop();
            }

            let node_or_instruction = self.required_node(*root, &nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                }
                Either::Right(node) => {
                    changeset.roots.push(node);
                }
            }
        }

        if instructions.is_empty() {
            while changeset.roots.len() > full_roots.len() {
                changeset.roots.pop();
            }
            changeset.fork = fork;
            changeset.length = length;
            changeset.ancestors = length;
            changeset.byte_length = changeset.roots.iter().try_fold(0u64, |acc, node| {
                acc.checked_add(node.length)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Truncated Merkle byte length overflow".into(),
                    })
            })?;
            changeset.upgraded = true;
            Ok(Either::Right(changeset))
        } else {
            Ok(Either::Left(instructions.into_boxed_slice()))
        }
    }

    /// Creates a valueless proof from requests using Hypercore 11's proof-node ordering.
    /// The ordering is wire-visible and intentionally follows the JavaScript implementation.
    pub(crate) fn create_valueless_proof(
        &self,
        block: Option<&RequestBlock>,
        hash: Option<&RequestBlock>,
        seek: Option<&RequestSeek>,
        upgrade: Option<&RequestUpgrade>,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, ValuelessProof>, HypercoreError> {
        let nodes: IntMap<Option<Node>> = self.infos_to_nodes(infos)?;
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let fork = self.fork;
        let signature = self.signature.clone();
        let head = self
            .length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Tree length overflows flat-tree indexing".into(),
            })?;
        let (from, to) =
            if let Some(upgrade) = upgrade.as_ref() {
                let from = upgrade.start.checked_mul(2).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Upgrade start overflows flat-tree indexing".into(),
                    }
                })?;
                let span = upgrade.length.checked_mul(2).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Upgrade length overflows flat-tree indexing".into(),
                    }
                })?;
                let to =
                    from.checked_add(span)
                        .ok_or_else(|| HypercoreError::InvalidOperation {
                            context: "Upgrade range overflows flat-tree indexing".into(),
                        })?;
                (from, to)
            } else {
                (0, head)
            };

        // Hypercore JS returns an empty proof immediately for an empty tree. In
        // particular it does this before validating block/hash/seek/upgrade shape,
        // so requests against a newly-created core still receive Data rather than
        // INVALID_REQUEST.
        if head == 0 {
            return Ok(Either::Right(ValuelessProof {
                fork,
                block: None,
                hash: None,
                seek: None,
                upgrade: None,
            }));
        }

        if block.is_some_and(|block| {
            block.index > crate::encoding::JS_MAX_SAFE_UINT || block.index > MAX_TREE_INDEX / 2
        }) || hash.is_some_and(|hash| {
            hash.index > crate::encoding::JS_MAX_SAFE_UINT || hash.index > MAX_TREE_INDEX
        }) {
            return Err(HypercoreError::InvalidOperation {
                context: "Proof request index exceeds Hypercore's supported integer range".into(),
            });
        }
        let indexed = normalize_indexed(block, hash);

        if from >= to || to > head {
            return Err(HypercoreError::InvalidOperation {
                context: "Invalid upgrade".to_string(),
            });
        }

        let mut sub_tree = head;
        let mut p = LocalProof {
            seek: None,
            nodes: None,
            upgrade: None,
            additional_upgrade: None,
        };
        let mut untrusted_sub_tree = false;
        if let Some(indexed) = indexed.as_ref() {
            if seek.is_some() && upgrade.is_some() && indexed.index >= from {
                return Err(HypercoreError::InvalidOperation {
                    context: "Cannot both do a seek and block/hash request when upgrading"
                        .to_string(),
                });
            }

            if let Some(upgrade) = upgrade.as_ref() {
                untrusted_sub_tree = indexed.last_index < upgrade.start;
            } else {
                untrusted_sub_tree = true;
            }

            if untrusted_sub_tree {
                sub_tree = nodes_to_root(indexed.index, indexed.nodes, to)?;
                let seek_root = if let Some(seek) = seek.as_ref() {
                    let index_or_instructions =
                        self.seek_untrusted_tree(sub_tree, seek.bytes, seek.padding, &nodes)?;
                    match index_or_instructions {
                        Either::Left(new_instructions) => {
                            instructions.extend(new_instructions);
                            return Ok(Either::Left(instructions.into_boxed_slice()));
                        }
                        Either::Right(index) => index,
                    }
                } else {
                    head
                };
                if let Either::Left(new_instructions) = self.block_and_seek_proof(
                    Some(indexed),
                    seek.is_some(),
                    seek_root,
                    sub_tree,
                    &mut p,
                    &nodes,
                )? {
                    instructions.extend(new_instructions);
                }
            } else if upgrade.is_some() {
                sub_tree = indexed.index;
            }
        }
        if !untrusted_sub_tree
            && upgrade.is_some()
            && let Some(seek) = seek.as_ref()
        {
            let index_or_instructions =
                self.seek_from_head(to, seek.bytes, seek.padding, &nodes)?;
            sub_tree = match index_or_instructions {
                Either::Left(new_instructions) => {
                    instructions.extend(new_instructions);
                    return Ok(Either::Left(instructions.into_boxed_slice()));
                }
                Either::Right(index) => index,
            };
        }

        if upgrade.is_some() {
            if let Either::Left(new_instructions) = self.upgrade_proof(
                indexed.as_ref(),
                seek.is_some(),
                from,
                to,
                sub_tree,
                &mut p,
                &nodes,
            )? {
                instructions.extend(new_instructions);
            }

            if head > to
                && let Either::Left(new_instructions) =
                    self.additional_upgrade_proof(to, head, &mut p, &nodes)?
            {
                instructions.extend(new_instructions);
            }
        }

        if instructions.is_empty() {
            let (data_block, data_hash): (Option<DataHash>, Option<DataHash>) =
                if let Some(block) = block.as_ref() {
                    (
                        Some(DataHash {
                            index: block.index,
                            nodes: p.nodes.ok_or_else(|| HypercoreError::InvalidOperation {
                                context: "block proof completed without Merkle nodes".into(),
                            })?,
                        }),
                        None,
                    )
                } else if let Some(hash) = hash.as_ref() {
                    (
                        None,
                        Some(DataHash {
                            index: hash.index,
                            nodes: p.nodes.ok_or_else(|| HypercoreError::InvalidOperation {
                                context: "hash proof completed without Merkle nodes".into(),
                            })?,
                        }),
                    )
                } else {
                    (None, None)
                };

            let data_seek: Option<DataSeek> = if let Some(seek) = seek.as_ref() {
                p.seek.map(|p_seek| DataSeek {
                    bytes: seek.bytes,
                    nodes: p_seek,
                })
            } else {
                None
            };

            let data_upgrade: Option<DataUpgrade> = if let Some(upgrade) = upgrade.as_ref() {
                Some(DataUpgrade {
                    start: upgrade.start,
                    length: upgrade.length,
                    nodes: p.upgrade.ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "upgrade proof completed without Merkle nodes".into(),
                    })?,
                    additional_nodes: p.additional_upgrade.unwrap_or_default(),
                    signature: signature.map(|signature| signature.to_vec()),
                })
            } else {
                None
            };

            Ok(Either::Right(ValuelessProof {
                fork,
                block: data_block,
                hash: data_hash,
                seek: data_seek,
                upgrade: data_upgrade,
            }))
        } else {
            Ok(Either::Left(instructions.into_boxed_slice()))
        }
    }

    /// Verify a proof without trusting any local tree nodes.
    ///
    /// This mirrors Hypercore JS `MerkleTree.verifyFullyRemote`: the batch starts
    /// from an empty tree, while retaining the current tree length/fork only as
    /// commit ancestry metadata. A signed upgrade must authenticate the resulting
    /// roots before the returned changeset is trusted.
    pub(crate) fn verify_fully_remote(
        &self,
        proof: &Proof,
    ) -> Result<MerkleTreeChangeset, HypercoreError> {
        let mut changeset = self.changeset();
        changeset.fork = proof.fork;
        changeset.roots.clear();
        changeset.length = 0;
        changeset.ancestors = 0;
        changeset.byte_length = 0;
        changeset.signature = None;

        let mut unverified = verify_tree(
            proof.block.as_ref(),
            proof.hash.as_ref(),
            proof.seek.as_ref(),
            &mut changeset,
        )?;

        if let Some(upgrade) = proof.upgrade.as_ref()
            && verify_upgrade(proof.fork, upgrade, unverified.as_ref(), &mut changeset)?
        {
            unverified = None;
        }

        // As in Hypercore JS, fully-remote tree verification only reconstructs
        // the batch. Authentication belongs to Core, which verifies the resulting
        // head against the manifest (or prologue).
        let _ = unverified;
        Ok(changeset)
    }

    /// Verifies a proof received from a peer.
    pub(crate) fn verify_proof(
        &self,
        proof: &Proof,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, MerkleTreeChangeset>, HypercoreError> {
        let nodes: IntMap<Option<Node>> = self.infos_to_nodes(infos)?;
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut changeset = self.changeset();

        let mut unverified_block_root_node = verify_tree(
            proof.block.as_ref(),
            proof.hash.as_ref(),
            proof.seek.as_ref(),
            &mut changeset,
        )?;
        if let Some(upgrade) = proof.upgrade.as_ref()
            && verify_upgrade(
                proof.fork,
                upgrade,
                unverified_block_root_node.as_ref(),
                &mut changeset,
            )?
        {
            unverified_block_root_node = None;
        }

        if let Some(unverified_block_root_node) = unverified_block_root_node {
            let node_or_instruction =
                self.required_node(unverified_block_root_node.index, &nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                }
                Either::Right(verified_block_root_node) => {
                    if verified_block_root_node.hash != unverified_block_root_node.hash {
                        return Err(HypercoreError::InvalidChecksum {
                            context: format!(
                                "Invalid checksum at node {}, store {}",
                                unverified_block_root_node.index,
                                Store::Tree
                            ),
                        });
                    }
                }
            }
        }

        if instructions.is_empty() {
            Ok(Either::Right(changeset))
        } else {
            Ok(Either::Left(instructions.into_boxed_slice()))
        }
    }

    /// Verify the signed head of a newer fork and initialize common-ancestor discovery.
    #[cfg(feature = "replication")]
    pub(crate) fn verify_reorg(
        &self,
        proof: &Proof,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, ReorgBatch>, HypercoreError> {
        let upgrade = proof
            .upgrade
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Reorg proof requires a tree upgrade".into(),
            })?;

        let mut changeset = self.changeset();
        changeset.fork = proof.fork;
        changeset.roots.clear();
        changeset.length = 0;
        changeset.ancestors = 0;
        changeset.byte_length = 0;
        changeset.signature = None;
        changeset.upgraded = true;

        let unverified = verify_tree(
            proof.block.as_ref(),
            proof.hash.as_ref(),
            proof.seek.as_ref(),
            &mut changeset,
        )?;
        if !verify_upgrade(proof.fork, upgrade, unverified.as_ref(), &mut changeset)? {
            return Err(HypercoreError::InvalidOperation {
                context: "Fork proof is not verifiable".into(),
            });
        }

        let nodes = self.infos_to_nodes(infos)?;
        let mut instructions = Vec::new();
        let mut diff = None;

        for root in &changeset.roots {
            match self.optional_node(root.index, &nodes)? {
                Either::Left(instruction) => instructions.push(instruction),
                Either::Right(Some(existing)) if existing.hash == root.hash => continue,
                Either::Right(_) => {
                    diff = Some(root.clone());
                    break;
                }
            }
        }

        if !instructions.is_empty() {
            return Ok(Either::Left(instructions.into_boxed_slice()));
        }

        let mut batch = ReorgBatch {
            changeset,
            diff: None,
            want: Some(ReorgWant {
                nodes: 0,
                start: 0,
                end: 0,
            }),
        };
        if let Some(diff) = diff {
            batch.update_diff_root(diff);
            if !batch.finished() {
                // Hypercore JS immediately reuses the nodes already carried by
                // the signed fork proof to descend the differing root before it
                // asks the peer for another hash proof. This is both wire-visible
                // (the next want range can be narrower) and important for large
                // out-of-band fork gossip.
                let proof_nodes = batch.changeset.nodes.clone();
                match self.refine_reorg_from_nodes(&mut batch, &proof_nodes, &nodes)? {
                    Either::Left(instructions) => return Ok(Either::Left(instructions)),
                    Either::Right(_) => {}
                }
            }
        } else {
            batch.want = None;
            batch.changeset.ancestors = batch.changeset.length;
        }
        Ok(Either::Right(batch))
    }

    /// Refine a reorg batch with a hash proof requested from its current diff range.
    #[cfg(feature = "replication")]
    pub(crate) fn update_reorg(
        &self,
        batch: &mut ReorgBatch,
        proof: &Proof,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, bool>, HypercoreError> {
        let Some(current_diff) = batch.diff.clone() else {
            return Ok(Either::Right(batch.finished()));
        };
        if batch.finished() {
            return Ok(Either::Right(true));
        }

        let mut probe = batch.changeset.clone();
        let old_nodes = probe.nodes.len();
        let Some(root) = verify_tree(
            proof.block.as_ref(),
            proof.hash.as_ref(),
            proof.seek.as_ref(),
            &mut probe,
        )?
        else {
            return Ok(Either::Right(false));
        };
        if root.hash != current_diff.hash {
            return Ok(Either::Right(false));
        }

        let new_nodes = probe.nodes[old_nodes..].to_vec();
        let stored = self.infos_to_nodes(infos)?;
        let refined = self.refine_reorg_from_nodes(batch, &new_nodes, &stored)?;
        if matches!(&refined, Either::Right(_)) {
            // JS retains every authenticated hash-proof node even when that
            // particular proof cannot narrow the divergence any further.
            batch.changeset.nodes.extend(new_nodes);
        }
        Ok(refined)
    }

    #[cfg(feature = "replication")]
    fn refine_reorg_from_nodes(
        &self,
        batch: &mut ReorgBatch,
        proof_nodes: &[Node],
        stored: &IntMap<Option<Node>>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, bool>, HypercoreError> {
        let Some(current_diff) = batch.diff.clone() else {
            return Ok(Either::Right(batch.finished()));
        };
        if batch.finished() || current_diff.index & 1 == 0 {
            return Ok(Either::Right(true));
        }

        let by_index = proof_nodes
            .iter()
            .map(|node| (node.index, node))
            .collect::<std::collections::HashMap<_, _>>();
        let mut instructions = Vec::new();
        let mut diff = None;
        let mut iter = flat_tree::Iterator::new(current_diff.index);

        while iter.index() & 1 != 0 {
            let left_index = iter.left_child();
            let Some(left) = by_index.get(&left_index).copied() else {
                break;
            };

            match self.optional_node(left.index, stored)? {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                    break;
                }
                Either::Right(Some(existing)) if existing.hash == left.hash => {
                    diff = by_index.get(&iter.sibling()).copied().cloned();
                }
                Either::Right(_) => diff = Some(left.clone()),
            }
        }

        if !instructions.is_empty() {
            return Ok(Either::Left(instructions.into_boxed_slice()));
        }
        let Some(diff) = diff else {
            return Ok(Either::Right(false));
        };
        if batch
            .diff
            .as_ref()
            .is_none_or(|node| node.index != current_diff.index || node.hash != current_diff.hash)
        {
            return Ok(Either::Right(false));
        }

        batch.update_diff_root(diff);
        Ok(Either::Right(true))
    }

    /// Attempts to get missing nodes from given index. NB: must be called in a loop.
    pub(crate) fn missing_nodes(
        &self,
        index: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, u64>, HypercoreError> {
        let head = self
            .length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Tree length overflows flat-tree indexing".into(),
            })?;
        // Hypercore JS returns zero for an index outside the current tree before
        // asking flat-tree or storage to interpret that index.
        if index >= head {
            return Ok(Either::Right(0));
        }
        if index > MAX_TREE_INDEX {
            return Err(HypercoreError::BadArgument {
                context: "Merkle index exceeds storage address space".into(),
            });
        }
        let mut iter = flat_tree::Iterator::new(index);
        let iter_right_span = iter
            .index()
            .checked_add(iter.factor() / 2)
            .and_then(|span| span.checked_sub(1))
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Merkle index span overflow".into(),
            })?;

        // If the index is not in the current tree, we do not know how many missing nodes there are...
        if iter_right_span >= head {
            return Ok(Either::Right(0));
        }

        let nodes: IntMap<Option<Node>> = self.infos_to_nodes(infos)?;
        let mut count: u64 = 0;
        while !iter.contains(head) {
            match self.optional_node(iter.index(), &nodes)? {
                Either::Left(instruction) => {
                    return Ok(Either::Left(vec![instruction].into_boxed_slice()));
                }
                Either::Right(value) => {
                    if value.is_none() {
                        count += 1;
                        iter.parent();
                    } else {
                        break;
                    }
                }
            }
        }
        Ok(Either::Right(count))
    }

    /// Downgrade an already-known upgrade to a shared proof. Hypercore JS does
    /// this when the proof head is not ahead of the local tree: every proof root
    /// must already exist locally with the same hash before `upgraded` is cleared.
    pub(crate) fn downgrade(
        &self,
        changeset: &mut MerkleTreeChangeset,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, bool>, HypercoreError> {
        if !changeset.upgraded {
            return Ok(Either::Right(true));
        }

        let nodes = self.infos_to_nodes(infos)?;
        let mut instructions = Vec::new();

        for root in &changeset.roots {
            match self.optional_node(root.index, &nodes)? {
                Either::Left(instruction) => instructions.push(instruction),
                Either::Right(Some(node)) => {
                    if node.hash != root.hash {
                        return Ok(Either::Right(false));
                    }
                }
                Either::Right(None) => return Ok(Either::Right(false)),
            }
        }

        if !instructions.is_empty() {
            return Ok(Either::Left(instructions.into_boxed_slice()));
        }

        changeset.upgraded = false;
        Ok(Either::Right(true))
    }

    /// Is the changeset commitable to given tree
    pub(crate) fn commitable(&self, changeset: &MerkleTreeChangeset) -> bool {
        let correct_length: bool = if changeset.upgraded {
            changeset.original_tree_length == self.length
        } else {
            changeset.original_tree_length <= self.length
        };
        changeset.original_tree_fork == self.fork && correct_length
    }

    fn commit_truncation(&mut self, changeset: &MerkleTreeChangeset) {
        if changeset.ancestors < changeset.original_tree_length {
            if changeset.ancestors > 0 {
                let head = 2 * changeset.ancestors;
                let mut iter = flat_tree::Iterator::new(head - 2);
                loop {
                    let index = iter.index();
                    if iter.contains(head) && index < head {
                        self.unflushed
                            .insert(index, Node::new(index, vec![0; 32], 0));
                    }

                    if iter.offset() == 0 {
                        break;
                    }
                    iter.parent();
                }
            }

            self.truncate_to = if self.truncated {
                std::cmp::min(self.truncate_to, changeset.ancestors)
            } else {
                changeset.ancestors
            };

            self.truncated = true;
            let mut unflushed_indices_to_delete: Vec<u64> = Vec::new();
            for node in self.unflushed.iter() {
                if node.0 >= 2 * changeset.ancestors {
                    unflushed_indices_to_delete.push(node.0);
                }
            }
            for index_to_delete in unflushed_indices_to_delete {
                self.unflushed.remove(index_to_delete);
            }
        }
    }

    pub(crate) fn flush_truncation(&mut self) -> Vec<StoreInfo> {
        let offset = if self.truncate_to == 0 {
            0
        } else {
            (self.truncate_to - 1) * 80 + 40
        };
        self.truncate_to = 0;
        self.truncated = false;
        vec![StoreInfo::new_truncate(Store::Tree, offset)]
    }

    pub(crate) fn flush_nodes(&mut self) -> Result<Vec<StoreInfo>, HypercoreError> {
        let mut infos_to_flush: Vec<StoreInfo> = Vec::with_capacity(self.unflushed.len());
        for (_, node) in self.unflushed.drain() {
            let buffer = (|| {
                let hash = as_array::<32>(&node.hash)?;
                Ok::<Box<[u8]>, EncodingError>(to_encoded_bytes!(
                    node.length.as_fixed_width(),
                    hash
                ))
            })()?;
            let offset =
                node.index
                    .checked_mul(NODE_SIZE)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Merkle tree flush offset overflow".into(),
                    })?;
            infos_to_flush.push(StoreInfo::new_content_owned(Store::Tree, offset, buffer));
        }
        Ok(infos_to_flush)
    }

    /// Validates given hypercore index and returns tree index
    fn validate_hypercore_index(&self, hypercore_index: u64) -> Result<u64, HypercoreError> {
        // Converts a hypercore index into a merkle tree index.
        let index = hypercore_index_into_merkle_tree_index(hypercore_index)?;
        if index > MAX_TREE_INDEX {
            return Err(HypercoreError::BadArgument {
                context: format!("Hypercore index {hypercore_index} exceeds storage address space"),
            });
        }

        // Check bounds.
        let head = self
            .length
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Tree length overflows flat-tree indexing".into(),
            })?;
        let compare_index = if index & 1 == 0 {
            index
        } else {
            flat_tree::right_span(index)
        };
        if compare_index >= head {
            return Err(HypercoreError::BadArgument {
                context: format!("Hypercore index {hypercore_index} is out of bounds"),
            });
        }
        Ok(index)
    }

    fn byte_offset_from_index(
        &self,
        index: u64,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, u64>, HypercoreError> {
        // Get nodes out of incoming infos
        let nodes: IntMap<Option<Node>> = self.infos_to_nodes(infos)?;
        // Get offset
        let offset_result = self.byte_offset_from_nodes(index, &nodes)?;
        // Get offset
        match offset_result {
            Either::Left(offset_instructions) => {
                Ok(Either::Left(offset_instructions.into_boxed_slice()))
            }
            Either::Right(offset) => Ok(Either::Right(offset)),
        }
    }

    fn byte_offset_from_nodes(
        &self,
        index: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, u64>, HypercoreError> {
        let index = if (index & 1) == 1 {
            flat_tree::left_span(index)
        } else {
            index
        };
        let mut head: u64 = 0;
        let mut offset: u64 = 0;

        for root_node in &self.roots {
            let span = root_node
                .index
                .checked_sub(head)
                .and_then(|span| span.checked_add(1))
                .and_then(|span| span.checked_mul(2))
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Invalid Merkle root span".into(),
                })?;
            head = head
                .checked_add(span)
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Merkle root span overflow".into(),
                })?;

            if index >= head {
                offset = offset.checked_add(root_node.length).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Merkle byte offset overflow".into(),
                    }
                })?;
                continue;
            }
            let mut iter = flat_tree::Iterator::new(root_node.index);

            let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
            while iter.index() != index {
                if index < iter.index() {
                    iter.left_child();
                } else {
                    let left_child = iter.left_child();
                    let node_or_instruction = self.required_storage_node(left_child, nodes)?;
                    match node_or_instruction {
                        Either::Left(instruction) => {
                            instructions.push(instruction);
                        }
                        Either::Right(node) => {
                            offset = offset.checked_add(node.length).ok_or_else(|| {
                                HypercoreError::InvalidOperation {
                                    context: "Merkle byte offset overflow".into(),
                                }
                            })?;
                        }
                    }
                    iter.sibling();
                }
            }
            return if instructions.is_empty() {
                Ok(Either::Right(offset))
            } else {
                Ok(Either::Left(instructions))
            };
        }

        Err(HypercoreError::BadArgument {
            context: format!("Could not calculate byte offset for index {index}"),
        })
    }

    fn required_node(
        &self,
        index: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<StoreInfoInstruction, Node>, HypercoreError> {
        match self.node(index, nodes, false)? {
            Either::Left(value) => Ok(Either::Left(value)),
            Either::Right(node) => {
                if let Some(node) = node {
                    Ok(Either::Right(node))
                } else {
                    Err(HypercoreError::InvalidOperation {
                        context: format!("Node at {} is required, store {}", index, Store::Tree),
                    })
                }
            }
        }
    }

    fn required_storage_node(
        &self,
        index: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<StoreInfoInstruction, Node>, HypercoreError> {
        match self.raw_node(index, nodes, true)? {
            Either::Left(value) => Ok(Either::Left(value)),
            Either::Right(Some(node)) => Ok(Either::Right(node)),
            Either::Right(None) => Err(HypercoreError::InvalidOperation {
                context: format!("Packed-storage node at {} is unavailable", index),
            }),
        }
    }

    fn optional_node(
        &self,
        index: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<StoreInfoInstruction, Option<Node>>, HypercoreError> {
        self.node(index, nodes, true)
    }

    fn node(
        &self,
        index: u64,
        nodes: &IntMap<Option<Node>>,
        allow_miss: bool,
    ) -> Result<Either<StoreInfoInstruction, Option<Node>>, HypercoreError> {
        match self.raw_node(index, nodes, allow_miss)? {
            Either::Left(info) => Ok(Either::Left(info)),
            Either::Right(Some(node))
                if node.blank || (self.truncated && node.index >= 2 * self.truncate_to) =>
            {
                if allow_miss {
                    Ok(Either::Right(None))
                } else {
                    Err(HypercoreError::InvalidOperation {
                        context: format!(
                            "Could not load logical node: {}, store {}",
                            index,
                            Store::Tree
                        ),
                    })
                }
            }
            Either::Right(value) => Ok(Either::Right(value)),
        }
    }

    fn raw_node(
        &self,
        index: u64,
        nodes: &IntMap<Option<Node>>,
        allow_miss: bool,
    ) -> Result<Either<StoreInfoInstruction, Option<Node>>, HypercoreError> {
        if index > MAX_TREE_INDEX {
            return Err(HypercoreError::InvalidOperation {
                context: "Merkle node index exceeds storage address space".into(),
            });
        }

        // The in-memory overlay is authoritative over both the cache and persisted
        // input. This is important for staged clears/truncations.
        if let Some(node) = self.unflushed.get(index) {
            return Ok(Either::Right(Some(node.clone())));
        }

        // Explicitly supplied storage data is newer than any cached node.
        if let Some(node_maybe) = nodes.get(index) {
            if let Some(node) = node_maybe {
                return Ok(Either::Right(Some(node.clone())));
            }
            return if allow_miss {
                Ok(Either::Right(None))
            } else {
                Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Could not load node: {}, store {}, empty",
                        index,
                        Store::Tree
                    ),
                })
            };
        }

        #[cfg(feature = "cache")]
        if let Some(node_cache) = &self.node_cache
            && let Some(node) = node_cache.get(&index)
        {
            return Ok(Either::Right(Some(node)));
        }

        let offset = NODE_SIZE * index;
        let info = if allow_miss {
            StoreInfoInstruction::new_content_allow_miss(Store::Tree, offset, NODE_SIZE)
        } else {
            StoreInfoInstruction::new_content(Store::Tree, offset, NODE_SIZE)
        };
        Ok(Either::Left(info))
    }

    fn seek_from_head(
        &self,
        head: u64,
        bytes: u64,
        padding: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, u64>, HypercoreError> {
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut roots = vec![];
        flat_tree::full_roots(head, &mut roots);
        let mut bytes = bytes;

        for root in roots {
            let node_or_instruction = self.required_node(root, nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                }
                Either::Right(node) => {
                    let size = unpadded_node_length(&node, padding)?;
                    if bytes == size {
                        return Ok(Either::Right(root));
                    }
                    if bytes > size {
                        bytes -= size;
                        continue;
                    }
                    let instructions_or_result =
                        self.seek_trusted_tree(root, bytes, padding, nodes)?;
                    return match instructions_or_result {
                        Either::Left(new_instructions) => {
                            instructions.extend(new_instructions);
                            Ok(Either::Left(instructions))
                        }
                        Either::Right(index) => Ok(Either::Right(index)),
                    };
                }
            }
        }

        if instructions.is_empty() {
            Ok(Either::Right(head))
        } else {
            Ok(Either::Left(instructions))
        }
    }

    /// Trust that bytes are within the root tree and find the block at bytes.
    fn seek_trusted_tree(
        &self,
        root: u64,
        bytes: u64,
        padding: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, u64>, HypercoreError> {
        if bytes == 0 {
            return Ok(Either::Right(root));
        }
        let mut iter = flat_tree::Iterator::new(root);
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut bytes = bytes;
        while iter.index() & 1 != 0 {
            let node_or_instruction = self.optional_node(iter.left_child(), nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                    // Need to break immediately because it is unknown
                    // if this node is the one that will match. This means
                    // this function needs to be called in a loop where incoming
                    // nodes increase with each call.
                    break;
                }
                Either::Right(node) => {
                    if let Some(node) = node {
                        let size =
                            unpadded_node_length_with_leaves(&node, padding, iter.factor() / 2)?;
                        if size == bytes {
                            return Ok(Either::Right(iter.index()));
                        }
                        if size > bytes {
                            continue;
                        }
                        bytes -= size;
                        iter.sibling();
                    } else {
                        iter.parent();
                        return Ok(Either::Right(iter.index()));
                    }
                }
            }
        }
        if instructions.is_empty() {
            Ok(Either::Right(iter.index()))
        } else {
            Ok(Either::Left(instructions))
        }
    }

    /// Try to find the block at bytes without trusting that it *is* within the root passed.
    fn seek_untrusted_tree(
        &self,
        root: u64,
        bytes: u64,
        padding: u64,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, u64>, HypercoreError> {
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let offset_or_instructions = self.byte_offset_from_nodes(root, nodes)?;
        let mut bytes = bytes;
        match offset_or_instructions {
            Either::Left(new_instructions) => {
                instructions.extend(new_instructions);
            }
            Either::Right(offset) => {
                let block_offset = flat_tree::left_span(root) / 2;
                let padding_offset = padding.checked_mul(block_offset).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Seek padding offset overflow".into(),
                    }
                })?;
                let offset = offset.checked_sub(padding_offset).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Seek padding exceeds authenticated byte offset".into(),
                    }
                })?;
                if offset > bytes {
                    return Err(HypercoreError::InvalidOperation {
                        context: "Invalid seek, wrong offset".to_string(),
                    });
                }
                if offset == bytes {
                    return Ok(Either::Right(root));
                }
                bytes -= offset;
                let node_or_instruction = self.required_node(root, nodes)?;
                match node_or_instruction {
                    Either::Left(instruction) => {
                        instructions.push(instruction);
                    }
                    Either::Right(node) => {
                        if unpadded_node_length(&node, padding)? <= bytes {
                            return Err(HypercoreError::InvalidOperation {
                                context: "Invalid seek, wrong length".to_string(),
                            });
                        }
                    }
                }
            }
        }
        let instructions_or_result = self.seek_trusted_tree(root, bytes, padding, nodes)?;
        match instructions_or_result {
            Either::Left(new_instructions) => {
                instructions.extend(new_instructions);
                Ok(Either::Left(instructions))
            }
            Either::Right(index) => Ok(Either::Right(index)),
        }
    }

    fn block_and_seek_proof(
        &self,
        indexed: Option<&NormalizedIndexed>,
        is_seek: bool,
        seek_root: u64,
        root: u64,
        p: &mut LocalProof,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, ()>, HypercoreError> {
        if let Some(indexed) = indexed {
            let mut iter = flat_tree::Iterator::new(indexed.index);
            let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
            let mut p_nodes: Vec<Node> = Vec::new();

            if !indexed.value {
                let node_or_instruction = self.required_node(iter.index(), nodes)?;
                match node_or_instruction {
                    Either::Left(instruction) => {
                        instructions.push(instruction);
                    }
                    Either::Right(node) => {
                        p_nodes.push(node);
                    }
                }
            }
            while iter.index() != root {
                iter.sibling();
                if is_seek && iter.contains(seek_root) && iter.index() != seek_root {
                    let success_or_instruction =
                        self.seek_proof(seek_root, iter.index(), p, nodes)?;
                    if let Either::Left(new_instructions) = success_or_instruction {
                        instructions.extend(new_instructions);
                    }
                } else {
                    let node_or_instruction = self.required_node(iter.index(), nodes)?;
                    match node_or_instruction {
                        Either::Left(instruction) => {
                            instructions.push(instruction);
                        }
                        Either::Right(node) => {
                            p_nodes.push(node);
                        }
                    }
                }

                iter.parent();
            }
            p.nodes = Some(p_nodes);
            if instructions.is_empty() {
                Ok(Either::Right(()))
            } else {
                Ok(Either::Left(instructions))
            }
        } else {
            self.seek_proof(seek_root, root, p, nodes)
        }
    }

    fn seek_proof(
        &self,
        seek_root: u64,
        root: u64,
        p: &mut LocalProof,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, ()>, HypercoreError> {
        let mut iter = flat_tree::Iterator::new(seek_root);
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut seek_nodes: Vec<Node> = Vec::new();
        let node_or_instruction = self.required_node(iter.index(), nodes)?;
        match node_or_instruction {
            Either::Left(instruction) => {
                instructions.push(instruction);
            }
            Either::Right(node) => {
                seek_nodes.push(node);
            }
        }

        while iter.index() != root {
            iter.sibling();
            let node_or_instruction = self.required_node(iter.index(), nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                }
                Either::Right(node) => {
                    seek_nodes.push(node);
                }
            }
            iter.parent();
        }
        p.seek = Some(seek_nodes);
        if instructions.is_empty() {
            Ok(Either::Right(()))
        } else {
            Ok(Either::Left(instructions))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upgrade_proof(
        &self,
        indexed: Option<&NormalizedIndexed>,
        is_seek: bool,
        from: u64,
        to: u64,
        sub_tree: u64,
        p: &mut LocalProof,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, ()>, HypercoreError> {
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut upgrade: Vec<Node> = Vec::new();
        let mut has_upgrade = false;

        if from == 0 {
            has_upgrade = true;
        }

        let mut iter = flat_tree::Iterator::new(0);
        let mut has_full_root = iter.full_root(to);
        while has_full_root {
            // check if they already have the node
            if iter.index() + iter.factor() / 2 < from {
                iter.next_tree();
                has_full_root = iter.full_root(to);
                continue;
            }

            // connect existing tree
            if !has_upgrade && iter.contains(from - 2) {
                has_upgrade = true;
                let root = iter.index();
                let target = from - 2;

                iter.seek(target);

                while iter.index() != root {
                    iter.sibling();
                    if iter.index() > target {
                        if p.nodes.is_none() && p.seek.is_none() && iter.contains(sub_tree) {
                            let success_or_instructions = self.block_and_seek_proof(
                                indexed,
                                is_seek,
                                sub_tree,
                                iter.index(),
                                p,
                                nodes,
                            )?;
                            if let Either::Left(new_instructions) = success_or_instructions {
                                instructions.extend(new_instructions);
                            }
                        } else {
                            let node_or_instruction = self.required_node(iter.index(), nodes)?;
                            match node_or_instruction {
                                Either::Left(instruction) => {
                                    instructions.push(instruction);
                                }
                                Either::Right(node) => upgrade.push(node),
                            }
                        }
                    }
                    iter.parent();
                }

                iter.next_tree();
                has_full_root = iter.full_root(to);
                continue;
            }

            if !has_upgrade {
                has_upgrade = true;
            }

            // if the subtree included is a child of this tree, include that one
            // instead of a dup node
            if p.nodes.is_none() && p.seek.is_none() && iter.contains(sub_tree) {
                let success_or_instructions =
                    self.block_and_seek_proof(indexed, is_seek, sub_tree, iter.index(), p, nodes)?;
                if let Either::Left(new_instructions) = success_or_instructions {
                    instructions.extend(new_instructions);
                }
                iter.next_tree();
                has_full_root = iter.full_root(to);
                continue;
            }

            // add root (can be optimised since the root might be in tree.roots)
            let node_or_instruction = self.required_node(iter.index(), nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                }
                Either::Right(node) => upgrade.push(node),
            }

            iter.next_tree();
            has_full_root = iter.full_root(to);
        }

        if has_upgrade {
            p.upgrade = Some(upgrade);
        }

        if instructions.is_empty() {
            Ok(Either::Right(()))
        } else {
            Ok(Either::Left(instructions))
        }
    }

    fn additional_upgrade_proof(
        &self,
        from: u64,
        to: u64,
        p: &mut LocalProof,
        nodes: &IntMap<Option<Node>>,
    ) -> Result<Either<Vec<StoreInfoInstruction>, ()>, HypercoreError> {
        let mut instructions: Vec<StoreInfoInstruction> = Vec::new();
        let mut additional_upgrade: Vec<Node> = Vec::new();
        let mut has_additional_upgrade = false;

        if from == 0 {
            has_additional_upgrade = true;
        }

        let mut iter = flat_tree::Iterator::new(0);
        let mut has_full_root = iter.full_root(to);
        while has_full_root {
            // check if they already have the node
            if iter.index() + iter.factor() / 2 < from {
                iter.next_tree();
                has_full_root = iter.full_root(to);
                continue;
            }

            // connect existing tree
            if !has_additional_upgrade && iter.contains(from - 2) {
                has_additional_upgrade = true;
                let root = iter.index();
                let target = from - 2;

                iter.seek(target);

                while iter.index() != root {
                    iter.sibling();
                    if iter.index() > target {
                        let node_or_instruction = self.required_node(iter.index(), nodes)?;
                        match node_or_instruction {
                            Either::Left(instruction) => {
                                instructions.push(instruction);
                            }
                            Either::Right(node) => additional_upgrade.push(node),
                        }
                    }
                    iter.parent();
                }

                iter.next_tree();
                has_full_root = iter.full_root(to);
                continue;
            }

            if !has_additional_upgrade {
                has_additional_upgrade = true;
            }

            // add root (can be optimised since the root is in tree.roots)
            let node_or_instruction = self.required_node(iter.index(), nodes)?;
            match node_or_instruction {
                Either::Left(instruction) => {
                    instructions.push(instruction);
                }
                Either::Right(node) => additional_upgrade.push(node),
            }

            iter.next_tree();
            has_full_root = iter.full_root(to);
        }

        if has_additional_upgrade {
            p.additional_upgrade = Some(additional_upgrade);
        }

        if instructions.is_empty() {
            Ok(Either::Right(()))
        } else {
            Ok(Either::Left(instructions))
        }
    }

    fn infos_to_nodes(
        &self,
        infos: Option<&[StoreInfo]>,
    ) -> Result<IntMap<Option<Node>>, HypercoreError> {
        match infos {
            Some(infos) => {
                let mut nodes: IntMap<Option<Node>> = IntMap::with_capacity(infos.len());
                for info in infos {
                    let index = index_from_info(info);
                    if !info.miss {
                        let data =
                            info.data
                                .as_ref()
                                .ok_or_else(|| HypercoreError::CorruptStorage {
                                    store: Store::Tree,
                                    context: Some(format!(
                                        "tree node {index} read returned no data"
                                    )),
                                })?;
                        let node = node_from_bytes(&index, data)?;
                        #[cfg(feature = "cache")]
                        if !node.blank
                            && let Some(node_cache) = &self.node_cache
                        {
                            node_cache.insert(node.index, node.clone())
                        }
                        nodes.insert(index, Some(node));
                    } else {
                        nodes.insert(index, None);
                    }
                }
                Ok(nodes)
            }
            None => Ok(IntMap::new()),
        }
    }
}

/// Converts a hypercore index into a merkle tree index. In the flat tree
/// representation, the leaves are in the even numbers, and the parents
/// odd. That's why we need to double the hypercore index value to get
/// the right merkle tree index.
fn hypercore_index_into_merkle_tree_index(hypercore_index: u64) -> Result<u64, HypercoreError> {
    hypercore_index
        .checked_mul(2)
        .ok_or_else(|| HypercoreError::BadArgument {
            context: format!("Hypercore index {hypercore_index} overflows flat-tree indexing"),
        })
}

fn verify_tree(
    block: Option<&DataBlock>,
    hash: Option<&DataHash>,
    seek: Option<&DataSeek>,
    changeset: &mut MerkleTreeChangeset,
) -> Result<Option<Node>, HypercoreError> {
    if block.is_some_and(|block| {
        block.index > crate::encoding::JS_MAX_SAFE_UINT || block.index > MAX_TREE_INDEX / 2
    }) || hash.is_some_and(|hash| {
        hash.index > crate::encoding::JS_MAX_SAFE_UINT || hash.index > MAX_TREE_INDEX
    }) || seek.is_some_and(|seek| {
        seek.nodes.iter().any(|node| {
            node.index > crate::encoding::JS_MAX_SAFE_UINT || node.index > MAX_TREE_INDEX
        })
    }) || block.is_some_and(|block| block.nodes.iter().any(|node| node.index > MAX_TREE_INDEX))
        || hash.is_some_and(|hash| hash.nodes.iter().any(|node| node.index > MAX_TREE_INDEX))
    {
        return Err(HypercoreError::InvalidOperation {
            context: "Proof node index exceeds Merkle storage address space".into(),
        });
    }
    let untrusted_node: Option<NormalizedData> = normalize_data(block, hash);

    if untrusted_node.is_none() {
        let no_seek = if let Some(seek) = seek.as_ref() {
            seek.nodes.is_empty()
        } else {
            true
        };
        if no_seek {
            return Ok(None);
        }
    }

    let mut root: Option<Node> = None;

    if let Some(seek) = seek
        && !seek.nodes.is_empty()
    {
        let mut iter = flat_tree::Iterator::new(seek.nodes[0].index);
        let mut q = NodeQueue::new(seek.nodes.clone(), None);
        let node = q.shift(iter.index())?;
        let mut current_root: Node = node.clone();
        changeset.nodes.push(node);
        while q.length > 0 {
            let node = q.shift(iter.sibling())?;
            if current_root
                .length
                .checked_add(node.length)
                .is_none_or(|length| length > crate::encoding::JS_MAX_SAFE_UINT)
            {
                return Err(HypercoreError::InvalidOperation {
                    context: "Merkle parent byte length exceeds JavaScript's safe integer range"
                        .into(),
                });
            }
            let parent_node = parent_node(iter.parent(), &current_root, &node);
            current_root = parent_node.clone();
            changeset.nodes.push(node);
            changeset.nodes.push(parent_node);
        }
        root = Some(current_root);
    }

    if let Some(untrusted_node) = untrusted_node {
        let mut iter = flat_tree::Iterator::new(untrusted_node.index);

        let mut q = NodeQueue::new(untrusted_node.nodes, root);
        let node: Node = if let Some(value) = untrusted_node.value {
            block_node(iter.index(), &value)
        } else {
            q.shift(iter.index())?
        };
        let mut current_root = node.clone();
        changeset.nodes.push(node);
        while q.length > 0 {
            let node = q.shift(iter.sibling())?;
            if current_root
                .length
                .checked_add(node.length)
                .is_none_or(|length| length > crate::encoding::JS_MAX_SAFE_UINT)
            {
                return Err(HypercoreError::InvalidOperation {
                    context: "Merkle parent byte length exceeds JavaScript's safe integer range"
                        .into(),
                });
            }
            let parent_node = parent_node(iter.parent(), &current_root, &node);
            current_root = parent_node.clone();
            changeset.nodes.push(node);
            changeset.nodes.push(parent_node);
        }
        root = Some(current_root);
    }
    Ok(root)
}

pub(crate) fn apply_upgrade_to_changeset(
    upgrade: &DataUpgrade,
    block_root: Option<&Node>,
    changeset: &mut MerkleTreeChangeset,
) -> Result<bool, HypercoreError> {
    let mut q = if let Some(block_root) = block_root {
        NodeQueue::new(upgrade.nodes.clone(), Some(block_root.clone()))
    } else {
        NodeQueue::new(upgrade.nodes.clone(), None)
    };
    let mut grow = !changeset.roots.is_empty();
    let mut i = 0usize;
    let end = upgrade.start.checked_add(upgrade.length).ok_or_else(|| {
        HypercoreError::InvalidOperation {
            context: "Upgrade range overflow".into(),
        }
    })?;
    let to = end
        .checked_mul(2)
        .ok_or_else(|| HypercoreError::InvalidOperation {
            context: "Upgrade range overflows flat-tree indexing".into(),
        })?;
    if to > MAX_TREE_INDEX
        || upgrade.nodes.iter().any(|node| node.index > MAX_TREE_INDEX)
        || upgrade
            .additional_nodes
            .iter()
            .any(|node| node.index > MAX_TREE_INDEX)
    {
        return Err(HypercoreError::InvalidOperation {
            context: "Upgrade proof exceeds Merkle storage address space".into(),
        });
    }
    let mut iter = flat_tree::Iterator::new(0);

    while iter.full_root(to) {
        if i < changeset.roots.len() && changeset.roots[i].index == iter.index() {
            i += 1;
            iter.next_tree();
            continue;
        }
        if grow {
            grow = false;
            let root_index = iter.index();
            if i < changeset.roots.len() {
                iter.seek(changeset.roots[changeset.roots.len() - 1].index);
                while iter.index() != root_index {
                    changeset.append_root(q.shift(iter.sibling())?, &mut iter)?;
                }
                iter.next_tree();
                continue;
            }
        }
        changeset.append_root(q.shift(iter.index())?, &mut iter)?;
        iter.next_tree();
    }

    let extra = &upgrade.additional_nodes;
    let last_root = changeset
        .roots
        .last()
        .ok_or_else(|| HypercoreError::InvalidOperation {
            context: "Upgrade produced no Merkle roots".into(),
        })?;
    iter.seek(last_root.index);
    i = 0;

    while i < extra.len() && extra[i].index == iter.sibling() {
        changeset.append_root(extra[i].clone(), &mut iter)?;
        i += 1;
    }
    while i < extra.len() {
        let node = extra[i].clone();
        i += 1;
        while node.index != iter.index() {
            if iter.factor() == 2 {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Unexpected node: {}, store: {}", node.index, Store::Tree),
                });
            }
            iter.left_child();
        }
        changeset.append_root(node, &mut iter)?;
        iter.sibling();
    }

    Ok(q.extra.is_none())
}

fn verify_upgrade(
    fork: u64,
    upgrade: &DataUpgrade,
    block_root: Option<&Node>,
    changeset: &mut MerkleTreeChangeset,
) -> Result<bool, HypercoreError> {
    let valid = apply_upgrade_to_changeset(upgrade, block_root, changeset)?;
    changeset.fork = fork;
    changeset.signature = upgrade.signature.clone().map(Vec::into_boxed_slice);
    Ok(valid)
}

fn get_root_indices(header_tree_length: &u64) -> Vec<u64> {
    let mut roots = vec![];
    flat_tree::full_roots(header_tree_length * 2, &mut roots);
    roots
}

fn index_from_info(info: &StoreInfo) -> u64 {
    info.index / NODE_SIZE
}

fn node_from_bytes(index: &u64, data: &[u8]) -> Result<Node, HypercoreError> {
    if data.len() != NODE_SIZE as usize {
        return Err(HypercoreError::CorruptStorage {
            store: Store::Tree,
            context: Some(format!("Invalid stored Merkle node length: {}", data.len())),
        });
    }
    let len_buf = &data[..8];
    let hash = &data[8..];
    let len = map_decode!(len_buf, [FixedWidthU64<'_>]).0.0;
    if len > crate::encoding::JS_MAX_SAFE_UINT {
        return Err(HypercoreError::CorruptStorage {
            store: Store::Tree,
            context: Some(
                "Stored Merkle node byte length exceeds JavaScript's maximum safe integer".into(),
            ),
        });
    }
    Ok(Node::new(*index, hash.to_vec(), len))
}

#[derive(Debug, Copy, Clone)]
struct NormalizedIndexed {
    value: bool,
    index: u64,
    nodes: u64,
    last_index: u64,
}

fn unpadded_node_length(node: &Node, padding: u64) -> Result<u64, HypercoreError> {
    let leaves = flat_tree::Iterator::new(node.index).factor() / 2;
    unpadded_node_length_with_leaves(node, padding, leaves)
}

fn unpadded_node_length_with_leaves(
    node: &Node,
    padding: u64,
    leaves: u64,
) -> Result<u64, HypercoreError> {
    if padding == 0 {
        return Ok(node.length);
    }
    let padded = padding
        .checked_mul(leaves)
        .ok_or_else(|| HypercoreError::InvalidOperation {
            context: "Seek padding size overflow".into(),
        })?;
    node.length
        .checked_sub(padded)
        .ok_or_else(|| HypercoreError::InvalidOperation {
            context: "Seek padding exceeds authenticated node length".into(),
        })
}

fn normalize_indexed(
    block: Option<&RequestBlock>,
    hash: Option<&RequestBlock>,
) -> Option<NormalizedIndexed> {
    if let Some(block) = block {
        Some(NormalizedIndexed {
            value: true,
            index: block.index * 2,
            nodes: block.nodes,
            last_index: block.index,
        })
    } else {
        hash.map(|hash| NormalizedIndexed {
            value: false,
            index: hash.index,
            nodes: hash.nodes,
            last_index: flat_tree::right_span(hash.index) / 2,
        })
    }
}

#[derive(Debug, Clone)]
struct NormalizedData {
    value: Option<Vec<u8>>,
    index: u64,
    nodes: Vec<Node>,
}

fn normalize_data(block: Option<&DataBlock>, hash: Option<&DataHash>) -> Option<NormalizedData> {
    if let Some(block) = block {
        Some(NormalizedData {
            value: block.value.clone(),
            index: block.index * 2,
            nodes: block.nodes.clone(),
        })
    } else {
        hash.map(|hash| NormalizedData {
            value: None,
            index: hash.index,
            nodes: hash.nodes.clone(),
        })
    }
}

/// Struct to use for local building of proof
#[derive(Debug, Clone)]
struct LocalProof {
    seek: Option<Vec<Node>>,
    nodes: Option<Vec<Node>>,
    upgrade: Option<Vec<Node>>,
    additional_upgrade: Option<Vec<Node>>,
}

fn nodes_to_root(index: u64, nodes: u64, head: u64) -> Result<u64, HypercoreError> {
    let mut iter = flat_tree::Iterator::new(index);
    for _ in 0..nodes {
        iter.parent();
        if iter.contains(head) {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Nodes is out of bounds, index: {index}, nodes: {nodes}, head {head}"
                ),
            });
        }
    }
    Ok(iter.index())
}

fn parent_node(index: u64, left: &Node, right: &Node) -> Node {
    Node::new(
        index,
        Hash::parent(left, right).as_bytes().to_vec(),
        left.length + right.length,
    )
}

fn block_node(index: u64, value: &[u8]) -> Node {
    Node::new(
        index,
        Hash::data(value).as_bytes().to_vec(),
        value.len() as u64,
    )
}

/// Node queue
struct NodeQueue {
    i: usize,
    nodes: Vec<Node>,
    extra: Option<Node>,
    length: usize,
}
impl NodeQueue {
    fn new(nodes: Vec<Node>, extra: Option<Node>) -> Self {
        let length = nodes.len() + if extra.is_some() { 1 } else { 0 };
        Self {
            i: 0,
            nodes,
            extra,
            length,
        }
    }
    fn shift(&mut self, index: u64) -> Result<Node, HypercoreError> {
        if let Some(extra) = self.extra.take() {
            if extra.index == index {
                self.length -= 1;
                return Ok(extra);
            } else {
                self.extra = Some(extra);
            }
        }
        if self.i >= self.nodes.len() {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Expected node {index}, got (nil)"),
            });
        }
        let node = self.nodes[self.i].clone();
        self.i += 1;
        if node.index != index {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Expected node {index}, got node {}", node.index),
            });
        }
        self.length -= 1;
        Ok(node)
    }
}

#[cfg(test)]
mod storage_codec_tests {
    use super::*;

    #[test]
    fn checkpoint_batches_preserve_sparse_bytes_truncation_and_write_bound() {
        let mut checkpoint = MerkleTreeFlushCheckpoint {
            unflushed: IntMap::new(),
            truncated: true,
            truncate_to: 1_000,
        };
        // A reversed insertion order, a run larger than one 64 KiB write, and
        // one isolated node exercise ordering, the write bound, and a real gap.
        for index in (10u64..1_650).rev().chain(std::iter::once(1_652)) {
            checkpoint
                .unflushed
                .insert(index, block_node(index, &index.to_le_bytes()));
        }
        let infos = MerkleTree::encode_flush_checkpoint(&checkpoint).unwrap();
        assert_eq!(infos.len(), 4, "one truncation and three bounded writes");
        assert_eq!(infos[0].info_type, crate::common::StoreInfoType::Size);
        assert!(infos[0].miss);
        assert_eq!(infos[0].index, 1_999 * NODE_SIZE);

        let mut expected = vec![0xA5; 2_004 * NODE_SIZE as usize];
        expected.truncate(1_999 * NODE_SIZE as usize);
        for (_, node) in checkpoint.unflushed.iter() {
            let offset = node.index as usize * NODE_SIZE as usize;
            expected[offset..offset + 8].copy_from_slice(&node.length.to_le_bytes());
            expected[offset + 8..offset + NODE_SIZE as usize].copy_from_slice(&node.hash);
        }

        let mut actual = vec![0xA5; 2_004 * NODE_SIZE as usize];
        actual.truncate(infos[0].index as usize);
        for info in &infos[1..] {
            assert_eq!(info.store, Store::Tree);
            assert_eq!(info.info_type, crate::common::StoreInfoType::Content);
            assert!(!info.miss);
            let bytes = info.data.as_ref().unwrap();
            assert!(!bytes.is_empty() && bytes.len() <= 64 * 1024);
            assert_eq!(bytes.len() % NODE_SIZE as usize, 0);
            assert_eq!(info.length, Some(bytes.len() as u64));
            let offset = info.index as usize;
            actual[offset..offset + bytes.len()].copy_from_slice(bytes);
            for (i, encoded) in bytes
                .as_chunks::<{ NODE_SIZE as usize }>()
                .0
                .iter()
                .enumerate()
            {
                let index = info.index / NODE_SIZE + i as u64;
                let decoded = node_from_bytes(&index, encoded).unwrap();
                let original = checkpoint.unflushed.get(index).unwrap();
                assert_eq!(decoded.length, original.length);
                assert_eq!(decoded.hash, original.hash);
            }
        }
        assert_eq!(
            actual, expected,
            "untouched tree gaps must retain their bytes"
        );
        assert_eq!(checkpoint.unflushed.len(), 1_641);
        assert!(checkpoint.truncated);
    }

    #[test]
    fn flush_checkpoint_restores_pending_nodes_without_cloning_tree_state() {
        let mut tree = MerkleTree {
            roots: Vec::new(),
            length: 0,
            byte_length: 0,
            fork: 0,
            signature: None,
            unflushed: IntMap::new(),
            truncated: false,
            truncate_to: 0,
            #[cfg(feature = "cache")]
            node_cache: None,
        };
        tree.add_node(block_node(0, b"pending"));
        tree.truncated = true;
        tree.truncate_to = 3;

        let checkpoint = tree.take_flush_checkpoint();
        assert!(tree.unflushed.is_empty());
        assert!(!tree.truncated);
        assert_eq!(tree.truncate_to, 0);
        let infos = MerkleTree::encode_flush_checkpoint(&checkpoint).unwrap();
        assert_eq!(infos.len(), 2);

        tree.restore_flush_checkpoint(checkpoint);
        assert!(tree.unflushed.get(0).is_some());
        assert!(tree.truncated);
        assert_eq!(tree.truncate_to, 3);
    }

    #[test]
    fn stored_tree_node_rejects_unsafe_javascript_uint64_length() {
        let mut data = [0u8; NODE_SIZE as usize];
        data[..8].copy_from_slice(&(crate::encoding::JS_MAX_SAFE_UINT + 1).to_le_bytes());
        assert!(node_from_bytes(&0, &data).is_err());

        data[..8].copy_from_slice(&crate::encoding::JS_MAX_SAFE_UINT.to_le_bytes());
        assert_eq!(
            node_from_bytes(&0, &data).unwrap().length,
            crate::encoding::JS_MAX_SAFE_UINT
        );
    }
}
