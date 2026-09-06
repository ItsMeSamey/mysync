#![forbid(unsafe_code)]

//! Rust version of [hyperbee](https://github.com/holepunchto/hyperbee)
//! A [B-tree](https://en.wikipedia.org/wiki/B-tree) built on top of [Hypercore](https://docs.pears.com/building-blocks/hypercore).

// TODO explain whyt Hyperebee is separate from Tree
// it is the interface for using a hb directly

#[allow(dead_code)]
mod messages {
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct YoloIndex {
        #[prost(message, repeated, tag = "1")]
        pub levels: Vec<yolo_index::Level>,
    }

    pub mod yolo_index {
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Level {
            #[prost(uint64, repeated, packed = "true", tag = "1")]
            pub keys: Vec<u64>,
            #[prost(uint64, repeated, packed = "true", tag = "2")]
            pub children: Vec<u64>,
        }
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Header {
        #[prost(string, required, tag = "1")]
        pub protocol: String,
        #[prost(message, optional, tag = "2")]
        pub metadata: Option<header::Metadata>,
    }

    pub mod header {
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Metadata {
            #[prost(bytes = "vec", optional, tag = "1")]
            pub content_feed: Option<Vec<u8>>,
            #[prost(bytes = "vec", optional, tag = "2")]
            pub user_data: Option<Vec<u8>>,
        }
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Node {
        #[prost(bytes = "vec", required, tag = "1")]
        pub index: Vec<u8>,
        #[prost(bytes = "vec", required, tag = "2")]
        pub key: Vec<u8>,
        #[prost(bytes = "vec", optional, tag = "3")]
        pub value: Option<Vec<u8>>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Extension {
        #[prost(message, optional, tag = "1")]
        pub cache: Option<extension::Cache>,
        #[prost(message, optional, tag = "2")]
        pub get: Option<extension::Get>,
        #[prost(message, optional, tag = "3")]
        pub iterator: Option<extension::Iterator>,
    }

    pub mod extension {
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Get {
            #[prost(uint64, optional, tag = "1")]
            pub version: Option<u64>,
            #[prost(bytes = "vec", optional, tag = "2")]
            pub key: Option<Vec<u8>>,
        }

        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Iterator {
            #[prost(uint64, optional, tag = "1")]
            pub version: Option<u64>,
            #[prost(bytes = "vec", optional, tag = "2")]
            pub gte: Option<Vec<u8>>,
            #[prost(bytes = "vec", optional, tag = "3")]
            pub gt: Option<Vec<u8>>,
            #[prost(bytes = "vec", optional, tag = "4")]
            pub lte: Option<Vec<u8>>,
            #[prost(bytes = "vec", optional, tag = "5")]
            pub lt: Option<Vec<u8>>,
            #[prost(uint64, optional, tag = "6")]
            pub limit: Option<u64>,
            #[prost(bool, optional, tag = "7")]
            pub reverse: Option<bool>,
            #[prost(uint64, repeated, packed = "true", tag = "8")]
            pub checkpoint: Vec<u64>,
        }

        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Cache {
            #[prost(uint64, required, tag = "1")]
            pub start: u64,
            #[prost(uint64, required, tag = "2")]
            pub end: u64,
            #[prost(uint64, repeated, packed = "true", tag = "3")]
            pub blocks: Vec<u64>,
        }
    }
}
mod api;
mod blocks;
mod changes;
mod del;
mod error;
mod extension;
mod hb;
mod keys;
pub mod prefixed;
mod put;
#[cfg(test)]
mod test;
pub mod traverse;
mod tree;

use std::{
    fmt::Debug,
    ops::{Deref, Range},
    sync::{Arc, Weak},
};

use tokio::sync::RwLock;
use tracing::trace;

use blocks::Blocks;
use messages::yolo_index;

use tree::Tree;

pub use api::{
    Batch, ChangeType, ClearOptions, DiffEntry, EntryWatcher, HistoryEntry, HistoryOptions,
    ReplicationTask, WatchEvent, WatchOptions,
};
pub use error::HyperbeeError;
pub use hb::Hyperbee;
pub use messages::{header::Metadata, Header as HyperbeeHeader};
pub use prefixed::{Prefixed, PrefixedBatch, PrefixedConfig};

type Shared<T> = Arc<RwLock<T>>;
type WeakShared<T> = Weak<RwLock<T>>;
type SharedNode = Shared<Node>;
type NodePath = Vec<(SharedNode, usize)>;

/// Same value as JS hyperbee https://github.com/holepunchto/hyperbee/blob/e1b398f5afef707b73e62f575f2b166bcef1fa34/index.js#L663
static PROTOCOL: &str = "hyperbee";
/// Same value as JS hyperbee https://github.com/holepunchto/hyperbee/blob/e1b398f5afef707b73e62f575f2b166bcef1fa34/index.js#L16-L18
static MAX_KEYS: usize = 8;

fn min_keys(max_keys: usize) -> usize {
    max_keys >> 1
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Reference used within a [`Node`] of the [Hypercore](hypercore::Hypercore) block where a
/// key-value  pair is stored.
struct KeyValue {
    /// Index of key value pair within the [`hypercore::Hypercore`].
    seq: u64,
}

impl KeyValue {
    fn new(seq: u64) -> Self {
        KeyValue { seq }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Data related to a key value pair within the [`Hyperbee`].
pub struct KeyValueData {
    /// The index of the block within the [`Hypercore`](hypercore::Hypercore) where this data is stored.
    pub seq: u64,
    /// The key. The data by which the [`Hyperbee`] is ordered.
    pub key: Vec<u8>,
    /// The value.
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
/// Pointer used within a [`Node`] to reference to it's child nodes.
struct Child {
    /// Index of the [`BlockEntry`] within the [`hypercore::Hypercore`] that contains the [`Node`]
    pub seq: u64,
    /// Index of the `Node` within the [`BlockEntry`] referenced by [`Child::seq`]
    pub offset: u64,
}

impl Child {
    fn new(seq: u64, offset: u64) -> Self {
        Child { seq, offset }
    }
}

struct Children {
    blocks: WeakShared<Blocks>,
    children: Arc<RwLock<Vec<Child>>>,
}

impl Children {
    fn new(blocks: Shared<Blocks>, children: Vec<Child>) -> Self {
        Self {
            blocks: Arc::downgrade(&blocks),
            children: Arc::new(RwLock::new(children)),
        }
    }

    fn blocks(&self) -> Result<Shared<Blocks>, HyperbeeError> {
        self.blocks.upgrade().ok_or_else(|| {
            HyperbeeError::CorruptTree(
                "block store was dropped while a node is still in use".into(),
            )
        })
    }

    #[tracing::instrument(skip(self, new_children))]
    async fn insert(&self, index: usize, new_children: Vec<Child>) -> Result<(), HyperbeeError> {
        if new_children.is_empty() {
            trace!("no children to insert, do nothing");
            return Ok(());
        }

        let mut children = self.children.write().await;
        if index >= children.len() {
            return Err(HyperbeeError::CorruptTree(format!(
                "cannot replace child {index} in node with {} children",
                children.len()
            )));
        }
        trace!(
            "replacing child @ [{}] with [{}] children.",
            index,
            new_children.len()
        );
        children.splice(index..index + 1, new_children);
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn get_child(&self, index: usize) -> Result<Shared<Node>, HyperbeeError> {
        let (seq, offset) = {
            let children = self.children.read().await;
            let child_ref = children.get(index).ok_or_else(|| {
                HyperbeeError::CorruptTree(format!(
                    "child index {index} is out of bounds for {} children",
                    children.len()
                ))
            })?;
            (child_ref.seq, child_ref.offset)
        };
        let blocks = self.blocks()?;
        let block = blocks.read().await.get(&seq, blocks.clone()).await?;
        let node = block.read().await.get_tree_node(offset)?;
        Ok(node)
    }

    async fn len(&self) -> usize {
        self.children.read().await.len()
    }
}

impl Debug for Children {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.children.try_read() {
            Ok(children) => {
                let mut dl = f.debug_list();
                for child in children.iter() {
                    dl.entry(&format_args!("({}, {})", child.seq, child.offset));
                }
                dl.finish()
            }
            Err(_) => write!(f, "<locked>"),
        }
    }
}

macro_rules! wchildren {
    ($node:expr) => {
        $node
            .read()
            .await
            .children
            .children
            .clone()
            .write_owned()
            .await
    };
}
pub(crate) use wchildren;

/// A node of the B-Tree within the [`Hyperbee`]
struct Node {
    keys: Vec<KeyValue>,
    children: Children,
}

impl Node {
    fn new(keys: Vec<KeyValue>, children: Vec<Child>, blocks: Shared<Blocks>) -> Self {
        Node {
            keys,
            children: Children::new(blocks, children),
        }
    }

    pub async fn n_children(&self) -> usize {
        self.children.len().await
    }

    async fn is_leaf(&self) -> bool {
        self.n_children().await == 0
    }

    #[cfg(feature = "debug")]
    /// The number of children between this node and a leaf + 1
    pub async fn height(&self) -> Result<usize, HyperbeeError> {
        if self.is_leaf().await {
            Ok(1)
        } else {
            let mut out = 1;
            let mut cur_child = self.get_child(0).await?;
            loop {
                out += 1;
                if cur_child.read().await.n_children().await == 0 {
                    return Ok(out);
                }
                let next_child = cur_child.read().await.get_child(0).await?;
                cur_child = next_child;
            }
        }
    }

    /// Serialize this node
    async fn to_level(&self) -> yolo_index::Level {
        let mut children = vec![];
        for c in self.children.children.read().await.iter() {
            children.push(c.seq);
            children.push(c.offset);
        }
        yolo_index::Level {
            keys: self.keys.iter().map(|k| k.seq).collect(),
            children,
        }
    }

    #[tracing::instrument(skip(self))]
    async fn get_key_value(&self, index: usize) -> Result<KeyValueData, HyperbeeError> {
        let KeyValue { seq, .. } = *self.keys.get(index).ok_or_else(|| {
            HyperbeeError::CorruptTree(format!(
                "key index {index} is out of bounds for {} keys",
                self.keys.len()
            ))
        })?;
        let blocks = self.children.blocks()?;
        let block = blocks.read().await.get(&seq, blocks.clone()).await?;
        let block = block.read().await;
        let key = block.key.clone();
        let value = block.value.clone();
        Ok(KeyValueData { seq, key, value })
    }

    /// Get the child at the provided index
    async fn get_child(&self, index: usize) -> Result<Shared<Node>, HyperbeeError> {
        self.children.get_child(index).await
    }

    /// Insert a key and it's children into [`self`].
    #[tracing::instrument(skip(self, key_ref, children, range))]
    async fn insert(
        &mut self,
        key_ref: KeyValue,
        children: Vec<Child>,
        range: Range<usize>,
    ) -> Result<(), HyperbeeError> {
        if range.start > range.end || range.end > self.keys.len() {
            return Err(HyperbeeError::CorruptTree(format!(
                "invalid key insertion range {}..{} for {} keys",
                range.start,
                range.end,
                self.keys.len()
            )));
        }
        trace!("inserting [{}] children", children.len());
        let child_index = range.start;
        self.keys.splice(range, vec![key_ref]);
        self.children.insert(child_index, children).await?;
        Ok(())
    }
}

/// custom debug because the struct is recursive
impl Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        node_debug(self, f)
    }
}

fn node_debug<T: Deref<Target = Node>>(
    node: T,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    f.debug_struct("Node")
        .field(
            "keys",
            &format_args!("{:?}", node.keys.iter().map(|k| k.seq).collect::<Vec<_>>()),
        )
        .field("children", &node.children)
        .finish()
}

#[tracing::instrument(skip(node))]
/// Find the `key` in the `node` with a binary search
///
/// # Returns (`matched`, `index`)
///
/// `matched` is Some means we found the `key`.
///
/// if `matched` is None:
///     if `node` is not a leaf:
///         index of the child within the `node` where the `key` could be
///     if `node` is a leaf:
///         the index within this `node`'s keys where the `key` wolud be inserted
/// if `matched` is Some:
///     the index within this `node`'s keys of the `key`
async fn get_index_of_key<T>(
    node: SharedNode,
    key: &T,
) -> Result<(Option<u64>, usize), HyperbeeError>
where
    T: PartialOrd<[u8]> + Debug + ?Sized,
{
    let child_index: usize = 'found: {
        // Binary search current node for matching key, or index of next child
        let n_keys = node.read().await.keys.len();
        if n_keys == 0 {
            break 'found n_keys;
        }
        let mut low = 0;
        let mut high = n_keys - 1;

        while low <= high {
            let mid = low + ((high - low) >> 1);
            let KeyValueData {
                seq,
                key: other_key,
                ..
            } = node.read().await.get_key_value(mid).await?;

            // if matching key, we are done!
            if key == &other_key[..] {
                trace!(
                    "key {:?} == other_key {:?} at index {}",
                    key,
                    other_key,
                    mid
                );
                return Ok((Some(seq), mid));
            }

            if key < &other_key[..] {
                if mid == 0 {
                    break;
                }
                // look lower
                high = mid - 1;
            } else {
                // look higher
                low = mid + 1;
            }
        }
        break 'found low;
    };
    Ok((None, child_index))
}

/// Descend through tree to the node nearest (or matching) the provided key
/// Return value describes the path to the key. It looks like:
/// `(matched, path: Vec<(node, index)>)`
///
/// Here `matched` is a bool that indicates if the key was matched.
/// The `path` is a `Vec` that describes the path to the key. Each item is a tuple `(node, inde)`.
/// `path[0]` is the root of tree, and the last element would be final node,
/// which is always a leaf if `matched == false`.
/// In the `path` the `node` is a referenece to the node we passed through.
/// The `index` is the child index to the next node in the path.
/// In a leaf node, the `index` could be thought of as the gap between the node's keys where the provided
/// `key` would be ineserted. Or for `matched = true` the index of the matched key in the nodes's
/// keys.
#[tracing::instrument(skip(node))]
async fn nearest_node<T>(
    node: SharedNode,
    key: &T,
) -> Result<(Option<u64>, NodePath), HyperbeeError>
where
    T: PartialOrd<[u8]> + Debug + ?Sized,
{
    let mut current_node = node;
    let mut out_path: NodePath = vec![];
    loop {
        let next_node = {
            let (matched, child_index) = get_index_of_key(current_node.clone(), key).await?;
            out_path.push((current_node.clone(), child_index));

            // found match or reached leaf
            if matched.is_some() || current_node.read().await.is_leaf().await {
                return Ok((matched, out_path));
            }

            // continue to next node
            current_node.read().await.get_child(child_index).await?
        };
        current_node = next_node;
    }
}
