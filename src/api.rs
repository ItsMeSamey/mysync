use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_stream::try_stream;
use futures_lite::{Stream, StreamExt};
use hypercore::replication::{ReadOptions, SessionOptions, SharedAtom, SharedCore, UpdateOptions};
use peeroxide::SwarmConnection;
use prost::Message;

use crate::messages::Header;
use crate::traverse::{KeyDataStream, TraverseConfig};
use crate::{Hyperbee, HyperbeeError, HyperbeeHeader, KeyValueData, Tree};

/// A running Hyperbee-over-Peeroxide replication loop.
pub type ReplicationTask = tokio::task::JoinHandle<Result<(), HyperbeeError>>;

/// The operation represented by a history entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeType {
    Put,
    Del,
}

/// One append from Hyperbee's mutation history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub change: ChangeType,
    pub entry: KeyValueData,
}

/// Bounds for [`Hyperbee::create_history_stream`].
#[derive(Clone, Debug, Default)]
pub struct HistoryOptions {
    pub live: bool,
    pub reverse: bool,
    pub gt: Option<i64>,
    pub gte: Option<i64>,
    pub lt: Option<i64>,
    pub lte: Option<i64>,
    pub limit: Option<usize>,
}

/// A shallow key difference between two Hyperbee versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffEntry {
    pub left: Option<KeyValueData>,
    pub right: Option<KeyValueData>,
}

/// Bounds for pruning mutation blocks that are no longer linked by the tree.
#[derive(Clone, Debug, Default)]
pub struct ClearOptions {
    pub gte: u64,
    pub lt: Option<u64>,
}

/// A version transition yielded by [`Hyperbee::watch`].
#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub current: Hyperbee,
    pub previous: Hyperbee,
}

/// Atomic write batch backed by a Hypercore storage atom.
#[derive(Debug)]
pub struct Batch {
    bee: Hyperbee,
    core: SharedCore,
    atom: SharedAtom,
    closed: AtomicBool,
}

impl Batch {
    pub async fn get(&self, key: &[u8]) -> Result<Option<KeyValueData>, HyperbeeError> {
        self.ensure_open()?;
        self.bee.get_entry(key).await
    }

    pub async fn put(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(Option<u64>, u64), HyperbeeError> {
        self.ensure_open()?;
        self.bee.put(key, value).await
    }

    pub async fn del(&self, key: &[u8]) -> Result<Option<u64>, HyperbeeError> {
        self.ensure_open()?;
        self.bee.del(key).await
    }

    pub async fn get_by_seq(&self, seq: u64) -> Result<Option<KeyValueData>, HyperbeeError> {
        self.ensure_open()?;
        self.bee.get_by_seq(seq).await
    }

    pub async fn peek(
        &self,
        config: TraverseConfig,
    ) -> Result<Option<KeyValueData>, HyperbeeError> {
        self.ensure_open()?;
        self.bee.peek(config).await
    }

    pub async fn create_read_stream(
        &self,
        config: TraverseConfig,
    ) -> Result<KeyDataStream, HyperbeeError> {
        self.ensure_open()?;
        self.bee.traverse(config).await
    }

    pub async fn put_compare_and_swap(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        cas: impl FnOnce(Option<&KeyValueData>, &KeyValueData) -> bool,
    ) -> Result<(Option<u64>, Option<u64>), HyperbeeError> {
        self.ensure_open()?;
        self.bee.put_compare_and_swap(key, value, cas).await
    }

    pub async fn del_compare_and_swap(
        &self,
        key: &[u8],
        cas: impl FnOnce(&KeyValueData) -> bool,
    ) -> Result<Option<(bool, u64)>, HyperbeeError> {
        self.ensure_open()?;
        self.bee.del_compare_and_swap(key, cas).await
    }

    pub async fn flush(&self) -> Result<(), HyperbeeError> {
        self.ensure_open()?;
        self.atom.flush().await?;
        Ok(())
    }

    pub async fn close(&self) -> Result<(), HyperbeeError> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.core.close().await?;
        }
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), HyperbeeError> {
        if self.closed.load(Ordering::Acquire) {
            Err(HyperbeeError::BatchClosed)
        } else {
            Ok(())
        }
    }
}

/// Polling key watcher with the same sequence-based change semantics as JS Hyperbee.
#[derive(Debug)]
pub struct EntryWatcher {
    bee: Hyperbee,
    key: Vec<u8>,
    version: u64,
    pub node: Option<KeyValueData>,
    closed: bool,
}

impl EntryWatcher {
    pub async fn next(&mut self) -> Result<Option<KeyValueData>, HyperbeeError> {
        loop {
            if self.closed {
                return Ok(None);
            }
            if !self.bee.readable().await {
                return Ok(None);
            }
            let version = self.bee.version().await;
            if version != self.version {
                self.version = version;
                let next = self.bee.get_entry(&self.key).await?;
                if next.as_ref().map(|entry| entry.seq) != self.node.as_ref().map(|entry| entry.seq)
                {
                    self.node = next.clone();
                    return Ok(next);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn close(&mut self) {
        self.closed = true;
    }
}

impl Hyperbee {
    async fn core(&self) -> SharedCore {
        let tree = self.tree.read().await;
        let core = tree.blocks.read().await.core();
        core
    }

    /// Return the full entry corresponding to a key.
    pub async fn get_entry(&self, key: &[u8]) -> Result<Option<KeyValueData>, HyperbeeError> {
        Ok(self.get(key).await?.map(|(seq, value)| KeyValueData {
            seq,
            key: key.to_vec(),
            value,
        }))
    }

    /// Decode a mutation block by Hypercore sequence number.
    pub async fn get_by_seq(&self, seq: u64) -> Result<Option<KeyValueData>, HyperbeeError> {
        self.get_by_seq_with_options(seq, ReadOptions::default())
            .await
    }

    /// Decode a mutation block with Hypercore wait/timeout controls.
    pub async fn get_by_seq_with_options(
        &self,
        seq: u64,
        options: ReadOptions,
    ) -> Result<Option<KeyValueData>, HyperbeeError> {
        if seq == 0 || seq >= self.version().await {
            return Ok(None);
        }
        let tree = self.tree.read().await;
        let blocks = tree.blocks.clone();
        let core = blocks.read().await.core();
        let Some(raw) = core.get_with_options(seq, options).await? else {
            return Ok(None);
        };
        let entry = crate::messages::Node::decode(raw.as_slice())?;
        let block = crate::blocks::BlockEntry::new(entry, blocks)?;
        Ok(Some(KeyValueData {
            seq,
            key: block.key.clone(),
            value: block.value.clone(),
        }))
    }

    /// Return and decode block zero.
    pub async fn get_header(&self) -> Result<Option<HyperbeeHeader>, HyperbeeError> {
        let Some(raw) = self.core().await.get(0).await? else {
            return Ok(None);
        };
        Ok(Some(Header::decode(raw.as_slice())?))
    }

    /// Test whether a Hypercore's first block is a Hyperbee header.
    pub async fn is_hyperbee<T: Into<SharedCore>>(core: T) -> Result<bool, HyperbeeError> {
        let core = core.into();
        let Some(raw) = core.get(0).await? else {
            return Ok(false);
        };
        Ok(Header::decode(raw.as_slice()).is_ok_and(|header| header.protocol == "hyperbee"))
    }

    pub async fn id(&self) -> String {
        self.core().await.id().to_owned()
    }
    pub async fn key(&self) -> Result<[u8; 32], HyperbeeError> {
        Ok(self.core().await.key().await?)
    }
    pub async fn discovery_key(&self) -> Result<[u8; 32], HyperbeeError> {
        Ok(self.core().await.discovery_key().await?)
    }
    pub async fn writable(&self) -> bool {
        self.tree.read().await.checkout.is_none() && self.core().await.writable()
    }
    pub async fn readable(&self) -> bool {
        self.core().await.readable()
    }
    pub async fn update(&self) -> Result<bool, HyperbeeError> {
        Ok(self.core().await.update(UpdateOptions::default()).await?)
    }
    pub async fn close(&self) -> Result<(), HyperbeeError> {
        self.tree
            .read()
            .await
            .blocks
            .read()
            .await
            .clear_cache()
            .await;
        Ok(self.core().await.close().await?)
    }

    /// Create a read-only view at a prior Hyperbee version.
    pub async fn checkout(&self, version: u64) -> Result<Self, HyperbeeError> {
        let tree = self.tree.read().await;
        let version = version.max(1);
        if version > tree.blocks.read().await.info().await.length.max(1) {
            return Err(HyperbeeError::NoBlockAtSeqError(version - 1));
        }
        Self::from_tree(Tree {
            blocks: tree.blocks.clone(),
            checkout: Some(version),
        })
    }

    pub async fn snapshot(&self) -> Result<Self, HyperbeeError> {
        self.checkout(self.version().await).await
    }

    /// Clear locally stored mutation blocks that are not reachable from the current root.
    pub async fn clear_unlinked(&self, options: ClearOptions) -> Result<u64, HyperbeeError> {
        let tree = self.tree.read().await;
        let version = tree.version().await;
        let end = options.lt.unwrap_or(version.saturating_sub(1)).min(version);
        let mut linked = BTreeSet::from([0, version.saturating_sub(1)]);
        if let Some(root) = tree.get_root(false).await? {
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                let node = node.read().await;
                linked.extend(node.keys.iter().map(|key| key.seq));
                for index in 0..node.n_children().await {
                    let child_ref = node.children.children.read().await[index].clone();
                    linked.insert(child_ref.seq);
                    stack.push(node.get_child(index).await?);
                }
            }
        }
        let core = tree.blocks.read().await.core();
        drop(tree);
        for seq in options.gte..end {
            if !linked.contains(&seq) {
                core.clear(seq, seq + 1).await?;
            }
        }
        Ok(end)
    }

    /// Start an isolated atomic batch. `flush` publishes all staged appends together.
    pub async fn batch(&self) -> Result<Batch, HyperbeeError> {
        if !self.writable().await {
            return Err(HyperbeeError::ReadOnly);
        }
        let atom = SharedAtom::new();
        let core = self
            .core()
            .await
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await?;
        let bee = Self::from_hypercore(core.clone())?;
        Ok(Batch {
            bee,
            core,
            atom,
            closed: AtomicBool::new(false),
        })
    }

    /// Return the first entry in a sorted range.
    pub async fn peek(
        &self,
        config: TraverseConfig,
    ) -> Result<Option<KeyValueData>, HyperbeeError> {
        let mut stream = self.traverse(config).await?;
        stream.next().await.transpose()
    }

    /// JavaScript-compatible name for sorted range traversal.
    pub async fn create_read_stream(
        &self,
        config: TraverseConfig,
    ) -> Result<KeyDataStream, HyperbeeError> {
        self.traverse(config).await
    }

    /// Return a stream of mutation history entries.
    pub async fn create_history_stream(
        &self,
        options: HistoryOptions,
    ) -> Result<impl Stream<Item = Result<HistoryEntry, HyperbeeError>> + use<>, HyperbeeError>
    {
        if options.live && options.reverse {
            return Err(HyperbeeError::InvalidArgument(
                "live and reverse history cannot be combined".into(),
            ));
        }
        let bee = self.clone();
        let version = self.version().await as i64;
        let resolve = |value: i64| if value < 0 { version + value } else { value };
        let mut next = options
            .gt
            .map(|v| resolve(v) + 1)
            .or_else(|| options.gte.map(resolve))
            .unwrap_or(1)
            .max(0) as u64;
        let mut end = options
            .lte
            .map(|v| resolve(v) + 1)
            .or_else(|| options.lt.map(resolve))
            .unwrap_or(version)
            .max(0) as u64;
        if options.reverse {
            std::mem::swap(&mut next, &mut end);
        }
        let stream = try_stream! {
            let mut remaining = options.limit.unwrap_or(usize::MAX);
            let mut cursor = next;
            let mut boundary = end;
            loop {
                if remaining == 0 { break; }
                if options.reverse {
                    if cursor <= boundary || cursor <= 1 { break; }
                    cursor -= 1;
                } else {
                    if cursor >= boundary {
                        if !options.live { break; }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        boundary = bee.version().await;
                        continue;
                    }
                }
                let seq = cursor;
                let tree = bee.tree.read().await;
                let block = tree.blocks.read().await.get(&seq, tree.blocks.clone()).await?;
                let block = block.read().await;
                let change = if block.is_deletion(seq).await { ChangeType::Del } else { ChangeType::Put };
                yield HistoryEntry { change, entry: KeyValueData { seq, key: block.key.clone(), value: block.value.clone() } };
                remaining -= 1;
                if !options.reverse { cursor += 1; }
            }
        };
        Ok(stream)
    }

    /// Compute sorted shallow changes against another version.
    pub async fn create_diff_stream(
        &self,
        other_version: u64,
        mut config: TraverseConfig,
    ) -> Result<impl Stream<Item = Result<DiffEntry, HyperbeeError>> + use<>, HyperbeeError> {
        let limit = config.limit.take().unwrap_or(usize::MAX);
        let other = self.checkout(other_version).await?;
        let left = collect_entries(self.traverse(config.clone()).await?).await?;
        let right = collect_entries(other.traverse(config).await?).await?;
        let mut keys: Vec<Vec<u8>> = left.keys().chain(right.keys()).cloned().collect();
        keys.sort();
        keys.dedup();
        let entries = keys
            .into_iter()
            .filter_map(|key| {
                let l = left.get(&key).cloned();
                let r = right.get(&key).cloned();
                if l.as_ref().map(|v| v.seq) == r.as_ref().map(|v| v.seq) {
                    None
                } else {
                    Some(Ok(DiffEntry { left: l, right: r }))
                }
            })
            .take(limit)
            .collect::<Vec<_>>();
        Ok(futures_lite::stream::iter(entries))
    }

    /// Watch version transitions on the main bee.
    pub fn watch(&self) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        let bee = self.clone();
        try_stream! {
            let mut previous_version = bee.version().await;
            loop {
                if !bee.readable().await { break; }
                let current_version = bee.version().await;
                if current_version != previous_version {
                    yield WatchEvent { current: bee.checkout(current_version).await?, previous: bee.checkout(previous_version).await? };
                    previous_version = current_version;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    /// Watch only version transitions that change keys inside `range`.
    pub fn watch_range(
        &self,
        range: TraverseConfig,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        let bee = self.clone();
        try_stream! {
            let mut previous_version = bee.version().await;
            loop {
                if !bee.readable().await { break; }
                let current_version = bee.version().await;
                if current_version != previous_version {
                    let diff = bee.create_diff_stream(previous_version, range.clone()).await?;
                    futures_lite::pin!(diff);
                    if let Some(change) = diff.next().await { change?; yield WatchEvent { current: bee.checkout(current_version).await?, previous: bee.checkout(previous_version).await? }; }
                    previous_version = current_version;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    pub async fn get_and_watch(&self, key: &[u8]) -> Result<EntryWatcher, HyperbeeError> {
        Ok(EntryWatcher {
            bee: self.clone(),
            key: key.to_vec(),
            version: self.version().await,
            node: self.get_entry(key).await?,
            closed: false,
        })
    }

    /// Replicate this bee over an established Peeroxide/Hyperswarm connection.
    pub async fn replicate(
        &self,
        mut connection: SwarmConnection,
    ) -> Result<ReplicationTask, HyperbeeError> {
        self.register_extension().await?;
        let core = self.core().await;
        let handshake_hash = *connection.peer.stream.handshake_hash();
        let (channel, open) = core
            .create_protocol_channel(1, connection.is_initiator, handshake_hash)
            .await?;
        Ok(tokio::spawn(async move {
            connection
                .peer
                .stream
                .write(&open)
                .await
                .map_err(|e| HyperbeeError::PeeroxideReplication(e.to_string()))?;
            loop {
                for packet in channel.drain()? {
                    connection
                        .peer
                        .stream
                        .write(&packet)
                        .await
                        .map_err(|e| HyperbeeError::PeeroxideReplication(e.to_string()))?;
                }
                match tokio::time::timeout(Duration::from_millis(20), connection.peer.stream.read())
                    .await
                {
                    Ok(Ok(Some(packet))) => {
                        channel.receive(&packet).await?;
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(error)) => {
                        return Err(HyperbeeError::PeeroxideReplication(error.to_string()))
                    }
                    Err(_) => {}
                }
            }
            Ok(())
        }))
    }
}

async fn collect_entries(
    mut stream: KeyDataStream,
) -> Result<BTreeMap<Vec<u8>, KeyValueData>, HyperbeeError> {
    let mut entries = BTreeMap::new();
    while let Some(entry) = stream.next().await {
        let entry = entry?;
        entries.insert(entry.key.clone(), entry);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batch_checkout_history_and_diff() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let batch = bee.batch().await?;
        batch.put(b"a", Some(b"one")).await?;
        batch.put(b"b", Some(b"two")).await?;
        assert!(bee.get(b"a").await?.is_none());
        assert_eq!(batch.get(b"a").await?.unwrap().value, Some(b"one".to_vec()));
        batch.flush().await?;
        assert_eq!(bee.version().await, 3);
        assert_eq!(batch.get(b"a").await?.unwrap().value, Some(b"one".to_vec()));

        let old = bee.checkout(2).await?;
        assert!(old.get(b"a").await?.is_some());
        assert!(old.get(b"b").await?.is_none());
        assert!(matches!(
            old.put(b"x", None).await,
            Err(HyperbeeError::ReadOnly)
        ));

        bee.del(b"a").await?;
        let history = bee.create_history_stream(HistoryOptions::default()).await?;
        futures_lite::pin!(history);
        let mut entries = Vec::new();
        while let Some(entry) = history.next().await {
            entries.push(entry?);
        }
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].change, ChangeType::Del);

        let diff = bee.create_diff_stream(3, TraverseConfig::default()).await?;
        futures_lite::pin!(diff);
        let changes = diff.collect::<Vec<_>>().await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].as_ref().unwrap().left, None);
        Ok(())
    }

    #[tokio::test]
    async fn header_and_identity() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        assert_eq!(bee.version().await, 1);
        bee.put(b"key", Some(b"value")).await?;
        assert_eq!(bee.get_header().await?.unwrap().protocol, "hyperbee");
        assert_eq!(bee.get_by_seq(1).await?.unwrap().key, b"key");
        assert!(!bee.id().await.is_empty());
        assert_eq!(bee.key().await?.len(), 32);
        assert_eq!(bee.discovery_key().await?.len(), 32);
        Ok(())
    }

    #[tokio::test]
    async fn range_limit_and_clear_unlinked() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"a", Some(b"old")).await?;
        bee.put(b"a", Some(b"new")).await?;
        bee.put(b"b", Some(b"value")).await?;

        let stream = bee
            .create_read_stream(TraverseConfig {
                limit: Some(1),
                ..TraverseConfig::default()
            })
            .await?;
        assert_eq!(stream.collect::<Vec<_>>().await.len(), 1);

        assert_eq!(bee.clear_unlinked(ClearOptions::default()).await?, 3);
        assert!(bee
            .get_by_seq_with_options(
                1,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                }
            )
            .await?
            .is_none());
        assert_eq!(
            bee.get_entry(b"a").await?.unwrap().value,
            Some(b"new".to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn history_matches_javascript_bounds_and_reverse() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        for index in 0..10 {
            bee.put(format!("{index:02}").as_bytes(), None).await?;
        }

        async fn seqs(bee: &Hyperbee, options: HistoryOptions) -> Result<Vec<u64>, HyperbeeError> {
            let stream = bee.create_history_stream(options).await?;
            futures_lite::pin!(stream);
            let mut result = Vec::new();
            while let Some(entry) = stream.next().await {
                result.push(entry?.entry.seq);
            }
            Ok(result)
        }

        assert_eq!(
            seqs(&bee, HistoryOptions::default()).await?,
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(
            seqs(
                &bee,
                HistoryOptions {
                    gte: Some(3),
                    ..Default::default()
                }
            )
            .await?,
            (3..=10).collect::<Vec<_>>()
        );
        assert_eq!(
            seqs(
                &bee,
                HistoryOptions {
                    gte: Some(3),
                    lte: Some(5),
                    ..Default::default()
                }
            )
            .await?,
            vec![3, 4, 5]
        );
        assert_eq!(
            seqs(
                &bee,
                HistoryOptions {
                    gt: Some(3),
                    lt: Some(5),
                    ..Default::default()
                }
            )
            .await?,
            vec![4]
        );
        assert_eq!(
            seqs(
                &bee,
                HistoryOptions {
                    reverse: true,
                    ..Default::default()
                }
            )
            .await?,
            (1..=10).rev().collect::<Vec<_>>()
        );
        assert_eq!(
            seqs(
                &bee,
                HistoryOptions {
                    gte: Some(3),
                    lte: Some(5),
                    reverse: true,
                    ..Default::default()
                }
            )
            .await?,
            vec![5, 4, 3]
        );
        assert_eq!(
            seqs(
                &bee,
                HistoryOptions {
                    gte: Some(-2),
                    ..Default::default()
                }
            )
            .await?,
            vec![9, 10]
        );
        Ok(())
    }

    #[tokio::test]
    async fn batch_close_discards_and_parallel_batches_publish() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let discarded = bee.batch().await?;
        discarded.put(b"discarded", Some(b"value")).await?;
        discarded.close().await?;
        assert!(bee.get(b"discarded").await?.is_none());

        let first = bee.batch().await?;
        let second = bee.batch().await?;
        first.put(b"a", Some(b"one")).await?;
        second.put(b"b", Some(b"two")).await?;
        first.flush().await?;
        second.flush().await?;
        assert_eq!(bee.get(b"a").await?.unwrap().1, Some(b"one".to_vec()));
        assert_eq!(bee.get(b"b").await?.unwrap().1, Some(b"two".to_vec()));
        Ok(())
    }
}
