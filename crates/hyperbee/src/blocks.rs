use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Debug,
    sync::Arc,
};

use derive_builder::Builder;
use hypercore::{replication::{ReadOptions, SharedCore}, AppendOutcome};
use prost::{bytes::Buf, Message};
use tokio::sync::RwLock;
use tracing::trace;

use crate::{
    changes::Changes,
    messages::{Node as NodeSchema, YoloIndex},
    wchildren, Child, HyperbeeError, KeyValue, Node, Shared, SharedNode,
};

const MAX_BLOCK_CACHE_ENTRIES: usize = 256;
const MAX_BLOCK_CACHE_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
struct CachedBlock {
    block: Shared<BlockEntry>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct BlockCache {
    entries: BTreeMap<u64, CachedBlock>,
    insertion_order: VecDeque<u64>,
    bytes: usize,
}

impl BlockCache {
    fn get(&self, seq: &u64) -> Option<Shared<BlockEntry>> {
        self.entries.get(seq).map(|cached| cached.block.clone())
    }

    fn insert(&mut self, seq: u64, block: Shared<BlockEntry>, bytes: usize) -> Shared<BlockEntry> {
        if let Some(cached) = self.entries.get(&seq) {
            return cached.block.clone();
        }
        // Very large decoded mutation blocks are useful once, but retaining even
        // one would defeat the aggregate cache bound. Encoded bytes are a stable
        // proxy for decoded allocation size and avoid walking the tree to weigh it.
        if bytes > MAX_BLOCK_CACHE_BYTES {
            return block;
        }
        while self.entries.len() >= MAX_BLOCK_CACHE_ENTRIES
            || self.bytes.saturating_add(bytes) > MAX_BLOCK_CACHE_BYTES
        {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(evicted.bytes);
            }
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.insertion_order.push_back(seq);
        self.entries.insert(
            seq,
            CachedBlock {
                block: block.clone(),
                bytes,
            },
        );
        block
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.insertion_order.clear();
        self.bytes = 0;
    }
}

#[derive(Builder, Debug)]
#[builder(derive(Debug))]
/// Interface to the underlying Hypercore
pub struct Blocks {
    #[builder(default)]
    cache: Shared<BlockCache>,
    #[builder(setter(custom))]
    pub(crate) core: SharedCore,
    #[builder(default)]
    read_options: ReadOptions,
}

impl BlocksBuilder {
    pub fn core<T: Into<SharedCore>>(mut self, core: T) -> Self {
        self.core = Some(core.into());
        self
    }
}

impl Blocks {
    pub(crate) fn core(&self) -> SharedCore {
        self.core.clone()
    }

    pub(crate) fn with_read_options(&self, read_options: ReadOptions) -> Self {
        Self {
            // Decoded nodes carry a weak reference back to the Blocks view that
            // supplies their read policy. Sharing those nodes across views can
            // leave them pointing at a dropped view, or apply stale read options.
            // Keep the authenticated Hypercore shared, but make decoded caches
            // view-local.
            cache: Arc::new(RwLock::new(BlockCache::default())),
            core: self.core.clone(),
            read_options,
        }
    }

    /// Get a BlockEntry for the given `seq`
    /// # Errors
    /// when the provided `seq` is not in the Hypercore
    /// when the data in the Hypercore block cannot be decoded
    #[tracing::instrument(skip(self, blocks))]
    pub async fn get(
        &self,
        seq: &u64,
        blocks: Shared<Self>,
    ) -> Result<Shared<BlockEntry>, HyperbeeError> {
        if let Some(block) = self.cache.read().await.get(seq) {
            return Ok(block);
        }
        trace!("from Hypercore");
        let (entry, bytes) = self
            .get_from_core(seq, blocks)
            .await?
            .ok_or(HyperbeeError::NoBlockAtSeqError(*seq))?;
        let block_entry = Arc::new(RwLock::new(entry));
        Ok(self.cache.write().await.insert(*seq, block_entry, bytes))
    }

    pub async fn clear_cache(&self) {
        self.cache.write().await.clear();
    }

    async fn get_from_core(
        &self,
        seq: &u64,
        blocks: Shared<Self>,
    ) -> Result<Option<(BlockEntry, usize)>, HyperbeeError> {
        match self
            .core
            .get_with_options(*seq, self.read_options.clone())
            .await?
        {
            Some(core_block) => {
                let bytes = core_block.len();
                let node = NodeSchema::decode(&core_block[..])?;
                Ok(Some((BlockEntry::new(node, blocks)?, bytes)))
            }
            None => Ok(None),
        }
    }

    pub async fn info(&self) -> Result<hypercore::Info, HyperbeeError> {
        Ok(self.core.info().await?)
    }

    pub async fn append(&self, value: &[u8]) -> Result<AppendOutcome, HyperbeeError> {
        Ok(self.core.append(value).await?)
    }

    #[tracing::instrument(skip(self, changes))]
    /// Commit [`Changes`](crate::changes::Changes) to the Hypercore
    pub async fn add_changes(&self, changes: Changes) -> Result<AppendOutcome, HyperbeeError> {
        let Changes {
            key,
            value,
            nodes,
            seq,
            ..
        } = changes;
        trace!("Adding changes with # nodes [{}]", nodes.len());
        let reordered_nodes = reorder_nodes(seq, &nodes).await?;

        let mut levels = vec![];
        for node in reordered_nodes {
            levels.push(node.read().await.to_level().await)
        }

        let index = YoloIndex { levels };

        let mut index_buf = Vec::with_capacity(index.encoded_len());
        YoloIndex::encode(&index, &mut index_buf).map_err(HyperbeeError::YoloIndexEncodingError)?;

        let node_schema = NodeSchema {
            key,
            value,
            index: index_buf,
        };

        let mut node_schema_buf = Vec::with_capacity(node_schema.encoded_len());
        NodeSchema::encode(&node_schema, &mut node_schema_buf)
            .map_err(HyperbeeError::NodeEncodingError)?;
        let outcome = self.append(&node_schema_buf).await;
        self.clear_cache().await;
        outcome
    }
}

/// Gets the references to the children for the provided `seq` from the given `node`.
/// NB: we `.rev()` this because we're inserting these into a stack, and want children poped from
/// the stack to be in order.
async fn push_children_with_seq(
    node: &SharedNode,
    seq: u64,
    stack: &mut Vec<(SharedNode, usize)>,
) {
    let node_guard = node.read().await;
    let children = node_guard.children.children.read().await;
    for (index, child) in children.iter().enumerate().rev() {
        if child.seq == seq {
            stack.push((node.clone(), index));
        }
    }
}

/// To get the same on-disk binary data as JavaScript Hyperbee, we reorder the nodes.
/// via a depth-first search.
/// https://github.com/holepunchto/hyperbee/blob/e1b398f5afef707b73e62f575f2b166bcef1fa34/index.js#L237-L249
async fn reorder_nodes(
    seq: u64,
    nodes: &[SharedNode],
) -> Result<Vec<SharedNode>, HyperbeeError> {
    let root = nodes.last().ok_or_else(|| {
        HyperbeeError::CorruptTree("cannot serialize an empty node change set".into())
    })?;
    let mut child_stack = vec![];
    let mut out = vec![root.clone()];

    push_children_with_seq(root, seq, &mut child_stack).await;

    while let Some((node, child_index)) = child_stack.pop() {
        // Get the next child, update it's offset

        // The get the childs old offset, so we can get the node it points to
        let old_offset = {
            let node_guard = node.read().await;
            let children = node_guard.children.children.read().await;
            children
                .get(child_index)
                .ok_or_else(|| HyperbeeError::CorruptTree("staged child index disappeared".into()))?
                .offset
        };
        // The child's node is pushed into `out` so its offset will be `out.len()`.
        let mut children = wchildren!(node);
        let child = children
            .get_mut(child_index)
            .ok_or_else(|| HyperbeeError::CorruptTree("staged child index disappeared".into()))?;
        child.offset = u64::try_from(out.len()).map_err(|_| {
            HyperbeeError::CorruptTree("too many staged nodes to encode".into())
        })?;
        drop(children);

        let old_offset = usize::try_from(old_offset)
            .map_err(|e| HyperbeeError::U64ToUsizeConversionError(old_offset, e))?;
        let childs_node = nodes.get(old_offset).ok_or_else(|| {
            HyperbeeError::CorruptTree(format!(
                "staged child offset {old_offset} is outside {} nodes",
                nodes.len()
            ))
        })?.clone();
        // Stage the child's children before moving the node into the output.
        // This avoids a temporary Vec per visited node and one redundant Arc
        // clone for every child node in the reordered mutation.
        push_children_with_seq(&childs_node, seq, &mut child_stack).await;
        out.push(childs_node);
    }
    Ok(out)
}

/// Deserialize bytes from a Hypercore block into [`Node`]s.
fn make_node_vec<B: Buf>(buf: B, blocks: Shared<Blocks>) -> Result<Vec<SharedNode>, HyperbeeError> {
    let index = YoloIndex::decode(buf)?;
    // Canonical Hyperbee batches can compact every tree level out of an
    // intermediate mutation block while retaining its key/value payload. Such
    // a block remains a valid value target even though it cannot serve as a
    // tree root; get_tree_node() performs the structural bounds check when a
    // caller actually asks for a node.
    let mut nodes = Vec::with_capacity(index.levels.len());
    for level in &index.levels {
        if level.children.len() % 2 != 0 {
            return Err(HyperbeeError::CorruptTree(
                "tree level contains an incomplete child reference".into(),
            ));
        }
        let keys = level.keys.iter().map(|k| KeyValue::new(*k)).collect();
        let children = level
            .children
            .chunks_exact(2)
            .map(|child| Child::new(child[0], child[1]))
            .collect();
        nodes.push(Arc::new(RwLock::new(Node::new(
            keys,
            children,
            blocks.clone(),
        ))));
    }
    Ok(nodes)
}

/// A "block" from a [`Hypercore`](hypercore::Hypercore) deserialized into the form used in
/// Hyperbee
pub(crate) struct BlockEntry {
    /// Pointers::new(NodeSchema::new(hypercore.get(seq)).index))
    nodes: Vec<SharedNode>,
    /// NodeSchema::new(hypercore.get(seq)).key
    pub key: Vec<u8>,
    /// NodeSchema::new(hypercore.get(seq)).value
    pub value: Option<Vec<u8>>,
}

impl BlockEntry {
    pub(crate) fn new(entry: NodeSchema, blocks: Shared<Blocks>) -> Result<Self, HyperbeeError> {
        Ok(BlockEntry {
            nodes: make_node_vec(&entry.index[..], blocks)?,
            key: entry.key,
            value: entry.value,
        })
    }

    /// Get a [`Node`] from this [`BlockEntry`] at the provided `offset`.
    /// offset is the offset of the node within the hypercore block
    pub fn get_tree_node(&self, offset: u64) -> Result<SharedNode, HyperbeeError> {
        let index = usize::try_from(offset)
            .map_err(|e| HyperbeeError::U64ToUsizeConversionError(offset, e))?;
        self.nodes.get(index).cloned().ok_or_else(|| {
            HyperbeeError::CorruptTree(format!(
                "node offset {offset} is outside block with {} nodes",
                self.nodes.len()
            ))
        })
    }

    pub async fn is_deletion(&self, seq: u64) -> bool {
        if self.value.is_some() {
            return false;
        }
        for node in &self.nodes {
            if node.read().await.keys.iter().any(|key| key.seq == seq) {
                return false;
            }
        }
        true
    }
}

impl Debug for BlockEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BlockEntry {{ ")?;
        let mut nodes = vec![];
        for node in self.nodes.iter() {
            if let Ok(node) = node.try_read() {
                nodes.push(node);
            }
        }
        f.debug_list().entries(nodes).finish()?;
        write!(f, "}}")
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn empty_block() -> Shared<BlockEntry> {
        Arc::new(RwLock::new(BlockEntry {
            nodes: Vec::new(),
            key: Vec::new(),
            value: None,
        }))
    }

    #[test]
    fn block_cache_is_bounded_by_entry_count_and_bytes() {
        let mut cache = BlockCache::default();
        for seq in 0..400 {
            cache.insert(seq, empty_block(), 8 * 1024);
        }
        assert!(cache.entries.len() <= MAX_BLOCK_CACHE_ENTRIES);
        assert!(cache.bytes <= MAX_BLOCK_CACHE_BYTES);
        assert!(!cache.entries.contains_key(&0));
        assert!(cache.entries.contains_key(&399));
    }

    #[test]
    fn oversized_block_is_not_cached() {
        let mut cache = BlockCache::default();
        let block = empty_block();
        let returned = cache.insert(7, block.clone(), MAX_BLOCK_CACHE_BYTES + 1);
        assert!(Arc::ptr_eq(&returned, &block));
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
    }
}
