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
        self.project_key_value(index, |seq, key, value| KeyValueData {
            seq,
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
        })
        .await
    }

    // Searches need only the key. Load the same complete block and preserve its
    // validation before projecting, without copying values discarded by search.
    async fn project_key_value<T>(
        &self,
        index: usize,
        project: impl FnOnce(u64, &[u8], Option<&[u8]>) -> T,
    ) -> Result<T, HyperbeeError> {
        let KeyValue { seq, .. } = *self.keys.get(index).ok_or_else(|| {
            HyperbeeError::CorruptTree(format!(
                "key index {index} is out of bounds for {} keys",
                self.keys.len()
            ))
        })?;
        let blocks = self.children.blocks()?;
        let block = blocks.read().await.get(&seq, blocks.clone()).await?;
        let block = block.read().await;
        Ok(project(seq, &block.key, block.value.as_deref()))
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
            let (seq, other_key) = node
                .read()
                .await
                .project_key_value(mid, |seq, key, _| (seq, key.to_vec()))
                .await?;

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

#[cfg(test)]
mod key_search_tests {
    use super::*;

    // Measures local point reads, including complete result comparisons. No
    // output history is retained: each result is checked and dropped in turn.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "opt-in local point-lookup workload"]
    async fn key_search_workload() {
        fn cpu_ticks() -> u64 {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
            let fields: Vec<_> = stat
                .rsplit_once(") ")
                .unwrap()
                .1
                .split_whitespace()
                .collect();
            fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
        }
        fn kib(status: &str, label: &str) -> u64 {
            status
                .lines()
                .find_map(|line| {
                    line.strip_prefix(label)?
                        .split_whitespace()
                        .next()?
                        .parse()
                        .ok()
                })
                .unwrap()
        }

        let case = std::env::var("R90_CASE").expect("empty|small|large-hot|large-full");
        let (entries, value_bytes, hot) = match case.as_str() {
            "empty" => (256usize, 0usize, false),
            "small" => (256, 1024, false),
            "large-hot" => (64, 65536, true),
            "large-full" => (64, 65536, false),
            _ => panic!("invalid R90_CASE"),
        };
        let arm = std::env::var("R90_SEARCH").expect("legacy|candidate");
        let legacy = match arm.as_str() {
            "legacy" => true,
            "candidate" => false,
            _ => panic!("invalid R90_SEARCH"),
        };
        let lookups = std::env::var("R90_LOOKUPS")
            .expect("fixed query count")
            .parse::<usize>()
            .unwrap();
        let tree = Tree::from_ram().await.unwrap();
        let mut records = Vec::with_capacity(entries);
        for index in 0..entries {
            let key = (2 * index as u64).to_be_bytes();
            let value = vec![(index % 251) as u8; value_bytes];
            let (_, seq) = tree.put(&key, Some(&value)).await.unwrap();
            records.push((seq, Some(value)));
        }
        let version = tree.version().await.unwrap();
        let selected: Vec<_> = if hot {
            vec![1, 17, 33, 49]
        } else {
            (0..entries).collect()
        };
        let mut queries = Vec::with_capacity(selected.len() * 2);
        for index in selected {
            queries.push(((2 * index as u64).to_be_bytes(), Some(index)));
            queries.push(((2 * index as u64 + 1).to_be_bytes(), None));
        }
        assert!(lookups >= queries.len() && lookups % queries.len() == 0);

        // Both arms use the same production warm pass and exact query order.
        for (key, record) in &queries {
            assert_eq!(
                tree.get(key).await.unwrap().as_ref(),
                record.map(|i| &records[i])
            );
        }
        let setup_hwm = kib(
            &std::fs::read_to_string("/proc/self/status").unwrap(),
            "VmHWM:",
        );
        let before_cpu = cpu_ticks();
        let started = std::time::Instant::now();
        let mut all_valid = true;
        let mut returned_bytes = 0usize;
        let mut hits = 0usize;
        for index in 0..lookups {
            let (key, record) = &queries[index % queries.len()];
            let result = if legacy {
                legacy_get(&tree, key).await.unwrap()
            } else {
                tree.get(key).await.unwrap()
            };
            // Check every actual timed result, including sequence, presence and
            // all value bytes. &= keeps checking after any mismatch.
            all_valid &= result.as_ref() == record.map(|i| &records[i]);
            if let Some((_, value)) = &result {
                hits += 1;
                returned_bytes += value.as_ref().map_or(0, Vec::len);
            }
            std::hint::black_box(result);
        }
        let elapsed = started.elapsed();
        let cpu = cpu_ticks() - before_cpu;
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let hwm = kib(&status, "VmHWM:");
        let rss = kib(&status, "VmRSS:");

        assert!(
            all_valid,
            "a timed point lookup returned an incorrect result"
        );
        assert_eq!(hits, lookups / 2);
        assert_eq!(returned_bytes, hits * value_bytes);
        // Recheck every stored value, including those outside the hot query set.
        for (index, expected) in records.iter().enumerate() {
            let key = (2 * index as u64).to_be_bytes();
            assert_eq!(tree.get(&key).await.unwrap().as_ref(), Some(expected));
            assert_eq!(
                legacy_get(&tree, &key).await.unwrap().as_ref(),
                Some(expected)
            );
        }
        assert_eq!(tree.version().await.unwrap(), version);
        println!(
            "search={arm} case={case} entries={entries} value_bytes={value_bytes} lookups={lookups} hits={hits} returned_bytes={returned_bytes} lookup_us={} cpu_ticks={cpu} setup_hwm_kib={setup_hwm} hwm_kib={hwm} rss_kib={rss} version={version} complete_timed_results_valid=true",
            elapsed.as_micros(),
        );
    }

    #[tokio::test]
    async fn key_projection_preserves_search_at_every_tree_level() -> Result<(), HyperbeeError> {
        let tree = Tree::from_ram().await?;
        let mut expected = Vec::new();
        for index in 0..48 {
            let key = format!("entry-{:04}", index * 2).into_bytes();
            let value = match index % 3 {
                0 => None,
                1 => Some(Vec::new()),
                _ => Some(vec![index as u8; 64 * 1024]),
            };
            let (_, seq) = tree.put(&key, value.as_deref()).await?;
            expected.push((key, seq, value));
        }
        let version = tree.version().await?;
        let mut queries: Vec<Vec<u8>> = (0..97)
            .map(|index| format!("entry-{index:04}").into_bytes())
            .collect();
        queries.extend([vec![], vec![0], vec![255]]);
        let root = tree.get_root(false).await?.unwrap();
        let mut pending = vec![root];
        let mut visited = 0;
        while let Some(node) = pending.pop() {
            visited += 1;
            for query in &queries {
                assert_eq!(
                    get_index_of_key(node.clone(), query.as_slice()).await?,
                    legacy_index_of_key(node.clone(), query.as_slice()).await?,
                );
            }
            let node = node.read().await;
            let missing = node.keys.len();
            let full_error = node.get_key_value(missing).await.unwrap_err().to_string();
            let projected_error = node
                .project_key_value(missing, |_, _, _| ())
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(projected_error, full_error);
            for index in 0..node.n_children().await {
                pending.push(node.get_child(index).await?);
            }
        }
        assert!(visited > 1, "fixture must search internal and leaf nodes");
        for (key, seq, value) in expected {
            assert_eq!(tree.get(&key).await?, Some((seq, value)));
        }
        assert_eq!(tree.get(b"entry-0001").await?, None);
        assert_eq!(tree.version().await?, version);
        let empty = Arc::new(RwLock::new(Node::new(vec![], vec![], tree.blocks.clone())));
        assert_eq!(
            get_index_of_key(empty, b"anything".as_slice()).await?,
            (None, 0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn key_search_retains_full_values_for_reads_snapshots_and_cas(
    ) -> Result<(), HyperbeeError> {
        let tree = Tree::from_ram().await?;
        let original = vec![17; 64 * 1024];
        for index in 0..48 {
            tree.put(format!("entry-{index:04}").as_bytes(), Some(&original))
                .await?;
        }
        let version = tree.version().await?;
        let mut snapshot = tree.clone();
        snapshot.checkout = Some(version);
        for index in [0, 23, 47] {
            let key = format!("entry-{index:04}").into_bytes();
            let (seq, value) = tree.get(&key).await?.unwrap();
            assert_eq!(value.as_deref(), Some(original.as_slice()));
            let replacement = vec![index as u8; 32 * 1024];
            let before = tree.version().await?;
            let rejected = tree
                .put_compare_and_swap(&key, Some(&replacement), |old, new| {
                    let old = old.unwrap();
                    assert_eq!((old.seq, old.key.as_slice()), (seq, key.as_slice()));
                    assert_eq!(old.value.as_deref(), Some(original.as_slice()));
                    assert_eq!(new.value.as_deref(), Some(replacement.as_slice()));
                    false
                })
                .await?;
            assert_eq!(rejected, (Some(seq), None));
            assert_eq!(tree.version().await?, before);
            let accepted = tree
                .put_compare_and_swap(&key, Some(&replacement), |old, new| {
                    assert_eq!(old.unwrap().value.as_deref(), Some(original.as_slice()));
                    assert_eq!(new.value.as_deref(), Some(replacement.as_slice()));
                    true
                })
                .await?;
            let new_seq = accepted.1.unwrap();
            assert_eq!(accepted.0, Some(seq));
            assert_eq!(
                tree.get(&key).await?,
                Some((new_seq, Some(replacement.clone())))
            );
            assert_eq!(
                snapshot.get(&key).await?,
                Some((seq, Some(original.clone())))
            );
            let before = tree.version().await?;
            let rejected = tree
                .del_compare_and_swap(&key, |old| {
                    assert_eq!(old.value.as_deref(), Some(replacement.as_slice()));
                    false
                })
                .await?;
            assert_eq!(rejected, Some((false, new_seq)));
            assert_eq!(tree.version().await?, before);
            assert_eq!(
                tree.del_compare_and_swap(&key, |old| {
                    assert_eq!(old.value.as_deref(), Some(replacement.as_slice()));
                    true
                })
                .await?,
                Some((true, new_seq))
            );
            assert_eq!(tree.get(&key).await?, None);
            assert_eq!(
                snapshot.get(&key).await?,
                Some((seq, Some(original.clone())))
            );
        }
        Ok(())
    }

    // Frozen pre-projection search: value copies remain intentionally intact.

    #[tracing::instrument(name = "get_index_of_key", skip(node))]
    async fn legacy_index_of_key<T>(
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
                } = legacy_key_value(&*node.read().await, mid).await?;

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

    #[tracing::instrument(name = "get_key_value", skip(node))]
    async fn legacy_key_value(node: &Node, index: usize) -> Result<KeyValueData, HyperbeeError> {
        let KeyValue { seq, .. } = *node.keys.get(index).ok_or_else(|| {
            HyperbeeError::CorruptTree(format!(
                "key index {index} is out of bounds for {} keys",
                node.keys.len()
            ))
        })?;
        let blocks = node.children.blocks()?;
        let block = blocks.read().await.get(&seq, blocks.clone()).await?;
        let block = block.read().await;
        let key = block.key.clone();
        let value = block.value.clone();
        Ok(KeyValueData { seq, key, value })
    }

    #[cfg(target_os = "linux")]
    #[tracing::instrument(name = "nearest_node", skip(node))]
    async fn legacy_nearest_node<T>(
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
                let (matched, child_index) = legacy_index_of_key(current_node.clone(), key).await?;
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
    #[cfg(target_os = "linux")]
    async fn legacy_get(
        tree: &Tree,
        key: &[u8],
    ) -> Result<Option<(u64, Option<Vec<u8>>)>, HyperbeeError> {
        let node = match tree.get_root(false).await? {
            None => return Ok(None),
            Some(node) => node,
        };
        let (matched, path) = legacy_nearest_node(node, key).await?;
        if matched.is_some() {
            let (node, key_index) = path.last().ok_or_else(|| {
                HyperbeeError::CorruptTree(
                    "matched key was returned without a traversal node".to_string(),
                )
            })?;
            let kv = legacy_key_value(&*node.read().await, *key_index).await?;
            return Ok(Some((kv.seq, kv.value)));
        }
        Ok(None)
    }
}
