use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use async_stream::try_stream;
use futures::{Stream, StreamExt};
use hypercore::replication::{
    Event as CoreEvent, EventReceiver, ReadOptions, ReplicationMethods, SessionOptions, SharedCore,
    UpdateOptions,
};
use peeroxide::SwarmConnection;
use prost::Message;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::messages::{Header, Node as NodeSchema, YoloIndex};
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

/// Options controlling [`Hyperbee::watch_with_options`] and
/// [`Hyperbee::watch_range_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchOptions {
    /// Start from Hyperbee version 1 so existing shallow state is yielded immediately.
    ///
    /// This matches Hyperbee JS `watch(..., { eager: true })`. If the current
    /// state is shallowly equal to version 1, the watcher still waits for a
    /// meaningful change.
    pub eager: bool,
}

/// A version transition yielded by [`Hyperbee::watch`].
#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub current: Hyperbee,
    pub previous: Hyperbee,
}

/// Atomic write batch published with JavaScript-compatible block layout.
#[derive(Debug)]
pub struct Batch {
    parent: Hyperbee,
    operation_lock: Mutex<()>,
    state: Mutex<Option<BatchState>>,
    write_lock: Arc<Mutex<()>>,
    write_guard: Mutex<Option<OwnedMutexGuard<()>>>,
    closed: AtomicBool,
}

#[derive(Debug)]
struct BatchState {
    bee: Hyperbee,
    core: SharedCore,
    start: u64,
}

impl Batch {
    pub async fn get(&self, key: &[u8]) -> Result<Option<KeyValueData>, HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.read_bee().await?.get_entry(key).await
    }

    pub async fn put(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(Option<u64>, u64), HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.active_bee()
            .await?
            .tree
            .read()
            .await
            .put(key, value)
            .await
    }

    pub async fn del(&self, key: &[u8]) -> Result<Option<u64>, HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.active_bee().await?.tree.read().await.del(key).await
    }

    pub async fn get_by_seq(&self, seq: u64) -> Result<Option<KeyValueData>, HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.read_bee().await?.get_by_seq(seq).await
    }

    pub async fn peek(
        &self,
        config: TraverseConfig,
    ) -> Result<Option<KeyValueData>, HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.read_bee().await?.peek(config).await
    }

    pub async fn create_read_stream(
        &self,
        config: TraverseConfig,
    ) -> Result<KeyDataStream, HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.read_bee().await?.traverse(config).await
    }

    pub async fn put_compare_and_swap(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        cas: impl FnOnce(Option<&KeyValueData>, &KeyValueData) -> bool,
    ) -> Result<(Option<u64>, Option<u64>), HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.active_bee()
            .await?
            .tree
            .read()
            .await
            .put_compare_and_swap(key, value, cas)
            .await
    }

    pub async fn del_compare_and_swap(
        &self,
        key: &[u8],
        cas: impl FnOnce(&KeyValueData) -> bool,
    ) -> Result<Option<(bool, u64)>, HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.active_bee()
            .await?
            .tree
            .read()
            .await
            .del_compare_and_swap(key, cas)
            .await
    }

    pub async fn flush(&self) -> Result<(), HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        self.ensure_open()?;
        let mut state = self.state.lock().await;
        if let Some(active) = state.as_ref() {
            let blocks = canonical_batch_blocks(active).await?;
            if !blocks.is_empty() {
                self.parent.core().await.append_batch(blocks).await?;
            }
            active.core.close().await?;
        }
        state.take();
        drop(state);
        self.write_guard.lock().await.take();
        Ok(())
    }

    pub async fn close(&self) -> Result<(), HyperbeeError> {
        let _operation = self.operation_lock.lock().await;
        if !self.closed.swap(true, Ordering::AcqRel) {
            if let Some(active) = self.state.lock().await.take() {
                active.core.close().await?;
            }
            self.write_guard.lock().await.take();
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

    async fn read_bee(&self) -> Result<Hyperbee, HyperbeeError> {
        self.ensure_open()?;
        Ok(self
            .state
            .lock()
            .await
            .as_ref()
            .map_or_else(|| self.parent.clone(), |state| state.bee.clone()))
    }

    async fn active_bee(&self) -> Result<Hyperbee, HyperbeeError> {
        self.ensure_open()?;
        let mut guard = self.write_guard.lock().await;
        if guard.is_none() {
            *guard = Some(self.write_lock.clone().lock_owned().await);
            self.ensure_open()?;
        }
        let mut state = self.state.lock().await;
        if state.is_none() {
            let parent_core = self.parent.core().await;
            let start = parent_core.info().await?.length;
            let core = parent_core
                .session(SessionOptions {
                    atomic: true,
                    ..SessionOptions::default()
                })
                .await?;
            let mut tree = Tree::from_hypercore(core.clone())?;
            tree.write_lock = self.write_lock.clone();
            *state = Some(BatchState {
                bee: Hyperbee::from_tree(tree)?,
                core,
                start,
            });
        }
        state
            .as_ref()
            .map(|state| state.bee.clone())
            .ok_or_else(|| HyperbeeError::CorruptTree("batch state failed to initialize".into()))
    }
}

/// Event-driven key watcher with the same sequence/fork change semantics as JS Hyperbee.
#[derive(Debug)]
pub struct EntryWatcher {
    bee: Hyperbee,
    key: Vec<u8>,
    version: u64,
    fork: u64,
    events: EventReceiver,
    pub node: Option<KeyValueData>,
    closed: bool,
}

impl EntryWatcher {
    pub async fn next(&mut self) -> Result<Option<KeyValueData>, HyperbeeError> {
        loop {
            if self.closed || !self.bee.readable().await {
                return Ok(None);
            }
            if !wait_for_core_change(&mut self.events).await {
                return Ok(None);
            }
            let core = self.bee.core().await;
            let version = self.bee.version().await?;
            let fork = core.fork().await?;
            if version == self.version && fork == self.fork {
                continue;
            }
            let force = fork != self.fork;
            self.version = version;
            self.fork = fork;
            let next = self.bee.get_entry(&self.key).await?;
            if force || next.as_ref().map(|entry| entry.seq) != self.node.as_ref().map(|entry| entry.seq)
            {
                self.node = next.clone();
                return Ok(next);
            }
        }
    }

    pub fn close(&mut self) {
        self.closed = true;
    }
}

async fn wait_for_core_change(events: &mut EventReceiver) -> bool {
    loop {
        match events.recv().await {
            Ok(CoreEvent::DataUpgrade(_) | CoreEvent::Have(_) | CoreEvent::GroupUpdate(_)) => {
                return true;
            }
            Ok(_) => continue,
            Err(_) => return false,
        }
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
        if seq == 0 || seq >= self.version().await? {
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
            key: block.key,
            value: block.value,
        }))
    }

    /// Return and decode block zero.
    pub async fn get_header(&self) -> Result<Option<HyperbeeHeader>, HyperbeeError> {
        self.get_header_with_options(ReadOptions::default()).await
    }

    /// Return and decode block zero with Hypercore wait/timeout controls.
    pub async fn get_header_with_options(
        &self,
        options: ReadOptions,
    ) -> Result<Option<HyperbeeHeader>, HyperbeeError> {
        let Some(raw) = self.core().await.get_with_options(0, options).await? else {
            return Ok(None);
        };
        Ok(Some(Header::decode(raw.as_slice())?))
    }

    /// Test whether a Hypercore's first block is a Hyperbee header.
    ///
    /// Like Hyperbee JS, an unavailable block zero is an error rather than a negative result.
    pub async fn is_hyperbee<T: Into<SharedCore>>(core: T) -> Result<bool, HyperbeeError> {
        Self::is_hyperbee_with_options(core, ReadOptions::default()).await
    }

    /// Test a Hypercore header with Hypercore-compatible wait/timeout controls.
    pub async fn is_hyperbee_with_options<T: Into<SharedCore>>(
        core: T,
        options: ReadOptions,
    ) -> Result<bool, HyperbeeError> {
        let core = core.into();
        let raw = core
            .get_with_options(0, options)
            .await?
            .ok_or(HyperbeeError::NoBlockAtSeqError(0))?;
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
        self.update_with_options(UpdateOptions::default()).await
    }

    /// Ask peers for a newer authenticated head with Hypercore-compatible wait/timeout controls.
    pub async fn update_with_options(
        &self,
        options: UpdateOptions,
    ) -> Result<bool, HyperbeeError> {
        Ok(self.core().await.update(options).await?)
    }

    /// Create a lightweight view whose tree block reads use the supplied Hypercore read options.
    ///
    /// The view shares the same authenticated Hypercore, checkout and write lock; only the
    /// missing-data wait/timeout policy changes. Its decoded-block cache is view-local so cached
    /// nodes cannot retain the read policy of a different view. This makes operation-local
    /// Hyperbee/Hyperdrive read controls possible without creating or leaking a new Hypercore
    /// session.
    pub async fn with_read_options(&self, options: ReadOptions) -> Result<Self, HyperbeeError> {
        let tree = self.tree.read().await;
        let blocks = tree.blocks.read().await.with_read_options(options);
        Self::from_tree(Tree {
            blocks: Arc::new(tokio::sync::RwLock::new(blocks)),
            write_lock: tree.write_lock.clone(),
            checkout: tree.checkout,
            owns_core_session: false,
        })
    }
    pub async fn close(&self) -> Result<(), HyperbeeError> {
        let (owns_core_session, blocks) = {
            let tree = self.tree.read().await;
            (tree.owns_core_session, tree.blocks.clone())
        };
        blocks.read().await.clear_cache().await;
        if !owns_core_session {
            return Ok(());
        }
        let core = blocks.read().await.core();
        Ok(core.close().await?)
    }

    /// Create a read-only view at a Hyperbee version.
    ///
    /// Versions beyond the current head are valid, matching Hyperbee JS: reads on the view
    /// wait for the requested authenticated head according to the underlying Hypercore policy.
    pub async fn checkout(&self, version: u64) -> Result<Self, HyperbeeError> {
        let version = version.max(1);
        let (core, write_lock) = {
            let tree = self.tree.read().await;
            let core = tree.blocks.read().await.core();
            (core, tree.write_lock.clone())
        };
        let current_length = core.info().await?.length;
        let session = core
            .session(SessionOptions {
                writable: Some(false),
                snapshot: version <= current_length || version <= 1,
                ..SessionOptions::default()
            })
            .await?;
        let mut tree = Tree::from_hypercore(session)?;
        tree.write_lock = write_lock;
        tree.checkout = Some(version);
        tree.owns_core_session = true;
        Self::from_tree(tree)
    }

    pub async fn snapshot(&self) -> Result<Self, HyperbeeError> {
        self.checkout(self.version().await?).await
    }

    /// Clear locally stored mutation blocks that are not reachable from the current root.
    pub async fn clear_unlinked(&self, options: ClearOptions) -> Result<u64, HyperbeeError> {
        let tree = self.tree.read().await;
        let version = tree.version().await?;
        let previous = version.checked_sub(1).unwrap_or(0);
        let end = options.lt.unwrap_or(previous).min(version);
        // Only sequences inside the clear window can affect the decision below.
        // A BTreeSet retained one allocation-heavy tree entry for every live key/child
        // in the entire Hyperbee; a compact vector is materially smaller and lets the
        // final clear pass advance linearly through the sorted live sequences.
        let mut linked = Vec::new();
        let in_clear_window = |seq: u64| seq >= options.gte && seq < end;
        if in_clear_window(0) {
            linked.push(0);
        }
        if in_clear_window(previous) {
            linked.push(previous);
        }
        if let Some(root) = tree.get_root(false).await? {
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                let node = node.read().await;
                linked.extend(
                    node.keys
                        .iter()
                        .map(|key| key.seq)
                        .filter(|seq| in_clear_window(*seq)),
                );
                for index in 0..node.n_children().await {
                    let child_ref = node.children.children.read().await[index].clone();
                    if in_clear_window(child_ref.seq) {
                        linked.push(child_ref.seq);
                    }
                    stack.push(node.get_child(index).await?);
                }
            }
        }
        linked.sort_unstable();
        linked.dedup();

        let core = tree.blocks.read().await.core();
        drop(tree);
        let mut live = linked.into_iter().peekable();
        for seq in options.gte..end {
            while live.peek().is_some_and(|linked_seq| *linked_seq < seq) {
                live.next();
            }
            if live.peek().is_some_and(|linked_seq| *linked_seq == seq) {
                live.next();
                continue;
            }
            let end = seq.checked_add(1).ok_or_else(|| {
                HyperbeeError::CorruptTree("mutation sequence overflows u64".into())
            })?;
            core.clear(seq, end).await?;
        }
        Ok(end)
    }

    /// Start an isolated atomic batch. `flush` publishes all staged appends together.
    pub async fn batch(&self) -> Result<Batch, HyperbeeError> {
        if !self.writable().await {
            return Err(HyperbeeError::ReadOnly);
        }
        let write_lock = self.tree.read().await.write_lock.clone();
        Ok(Batch {
            parent: self.clone(),
            operation_lock: Mutex::new(()),
            state: Mutex::new(None),
            write_lock,
            write_guard: Mutex::new(None),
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
        let version = self.version().await? as i64;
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
                        boundary = bee.version().await?;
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
        config: TraverseConfig,
    ) -> Result<impl Stream<Item = Result<DiffEntry, HyperbeeError>> + use<>, HyperbeeError> {
        let other = self.checkout(other_version).await?;
        self.create_diff_stream_with(&other, config).await
    }

    /// Compute sorted shallow changes against another Hyperbee view.
    pub async fn create_diff_stream_with(
        &self,
        other: &Hyperbee,
        mut config: TraverseConfig,
    ) -> Result<impl Stream<Item = Result<DiffEntry, HyperbeeError>> + use<>, HyperbeeError> {
        let limit = config.limit.take().unwrap_or(usize::MAX);
        // The existing API emits diffs in ascending key order even when the
        // caller requests a reverse traversal. Normalize both inputs to that
        // canonical order so they can be merged without materializing either tree.
        config.reversed = false;
        let other = other.clone();
        let mut left = self.traverse(config.clone()).await?;
        let mut right = other.traverse(config).await?;
        let stream = try_stream! {
            let mut left_entry = left.next().await.transpose()?;
            let mut right_entry = right.next().await.transpose()?;
            let mut emitted = 0usize;
            while emitted < limit && (left_entry.is_some() || right_entry.is_some()) {
                match (&left_entry, &right_entry) {
                    (Some(left_value), Some(right_value)) => {
                        let ordering = left_value.key.cmp(&right_value.key);
                        let changed = left_value.seq != right_value.seq;
                        match ordering {
                            std::cmp::Ordering::Less => {
                                let current = left_entry.take();
                                left_entry = left.next().await.transpose()?;
                                emitted += 1;
                                yield DiffEntry { left: current, right: None };
                            }
                            std::cmp::Ordering::Greater => {
                                let previous = right_entry.take();
                                right_entry = right.next().await.transpose()?;
                                emitted += 1;
                                yield DiffEntry { left: None, right: previous };
                            }
                            std::cmp::Ordering::Equal => {
                                let current = left_entry.take();
                                let previous = right_entry.take();
                                left_entry = left.next().await.transpose()?;
                                right_entry = right.next().await.transpose()?;
                                if changed {
                                    emitted += 1;
                                    yield DiffEntry { left: current, right: previous };
                                }
                            }
                        }
                    }
                    (Some(_), None) => {
                        let current = left_entry.take();
                        left_entry = left.next().await.transpose()?;
                        emitted += 1;
                        yield DiffEntry { left: current, right: None };
                    }
                    (None, Some(_)) => {
                        let previous = right_entry.take();
                        right_entry = right.next().await.transpose()?;
                        emitted += 1;
                        yield DiffEntry { left: None, right: previous };
                    }
                    (None, None) => break,
                }
            }
        };
        Ok(stream)
    }

    /// Watch version/fork transitions on the main bee using Hypercore events.
    pub fn watch(&self) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        self.watch_with_options(WatchOptions::default())
    }

    /// Watch version/fork transitions with Hyperbee JS-compatible watcher options.
    pub fn watch_with_options(
        &self,
        options: WatchOptions,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        let bee = self.clone();
        try_stream! {
            if bee.tree.read().await.checkout.is_some() {
                Err(HyperbeeError::InvalidArgument("Can only watch the main bee instance".into()))?;
            }
            let core = bee.core().await;
            let mut events = ReplicationMethods::event_subscribe(&core).await;
            let mut previous_version = if options.eager { 1 } else { bee.version().await? };
            let mut previous_fork = core.fork().await?;
            let mut previous = if options.eager { bee.checkout(1).await? } else { bee.snapshot().await? };
            let mut eager = options.eager;
            loop {
                if eager {
                    eager = false;
                } else if !bee.readable().await || !wait_for_core_change(&mut events).await {
                    let _ = previous.close().await;
                    break;
                }
                let current_version = bee.version().await?;
                let current_fork = core.fork().await?;
                if current_version == previous_version && current_fork == previous_fork { continue; }
                let current = bee.snapshot().await?;
                if options.eager && previous_version == 1 && current_fork == previous_fork {
                    let diff = current
                        .create_diff_stream_with(&previous, TraverseConfig::default())
                        .await?;
                    futures::pin_mut!(diff);
                    let changed = match diff.next().await {
                        Some(change) => { change?; true }
                        None => false,
                    };
                    if !changed {
                        previous.close().await?;
                        previous = current;
                        previous_version = current_version;
                        previous_fork = current_fork;
                        continue;
                    }
                }
                let next_previous = current.snapshot().await?;
                let close_current = current.clone();
                let close_previous = previous.clone();
                yield WatchEvent { current, previous };
                close_current.close().await?;
                close_previous.close().await?;
                previous = next_previous;
                previous_version = current_version;
                previous_fork = current_fork;
            }
        }
    }

    /// Watch only version/fork transitions that change keys inside `range`.
    pub fn watch_range(
        &self,
        range: TraverseConfig,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        self.watch_range_with_options(range, WatchOptions::default())
    }

    /// Watch a key range with Hyperbee JS-compatible watcher options.
    pub fn watch_range_with_options(
        &self,
        range: TraverseConfig,
        options: WatchOptions,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        let bee = self.clone();
        try_stream! {
            if bee.tree.read().await.checkout.is_some() {
                Err(HyperbeeError::InvalidArgument("Can only watch the main bee instance".into()))?;
            }
            let core = bee.core().await;
            let mut events = ReplicationMethods::event_subscribe(&core).await;
            let mut previous_version = if options.eager { 1 } else { bee.version().await? };
            let mut previous_fork = core.fork().await?;
            let mut previous = if options.eager { bee.checkout(1).await? } else { bee.snapshot().await? };
            let mut eager = options.eager;
            loop {
                if eager {
                    eager = false;
                } else if !bee.readable().await || !wait_for_core_change(&mut events).await {
                    let _ = previous.close().await;
                    break;
                }
                let current_version = bee.version().await?;
                let current_fork = core.fork().await?;
                if current_version == previous_version && current_fork == previous_fork { continue; }
                let current = bee.snapshot().await?;
                let diff = current.create_diff_stream_with(&previous, range.clone()).await?;
                futures::pin_mut!(diff);
                let changed = match diff.next().await {
                    Some(change) => { change?; true }
                    None => false,
                };
                if changed || current_fork != previous_fork {
                    let next_previous = current.snapshot().await?;
                    let close_current = current.clone();
                    let close_previous = previous.clone();
                    yield WatchEvent { current, previous };
                    close_current.close().await?;
                    close_previous.close().await?;
                    previous = next_previous;
                } else {
                    previous.close().await?;
                    previous = current;
                }
                previous_version = current_version;
                previous_fork = current_fork;
            }
        }
    }

    pub async fn get_and_watch(&self, key: &[u8]) -> Result<EntryWatcher, HyperbeeError> {
        if self.tree.read().await.checkout.is_some() {
            return Err(HyperbeeError::InvalidArgument(
                "Can only watch the main bee instance".into(),
            ));
        }
        let core = self.core().await;
        let events = ReplicationMethods::event_subscribe(&core).await;
        Ok(EntryWatcher {
            bee: self.clone(),
            key: key.to_vec(),
            version: self.version().await?,
            fork: core.fork().await?,
            events,
            node: self.get_entry(key).await?,
            closed: false,
        })
    }

    /// Replicate this bee over an established Peeroxide/Hyperswarm connection.
    pub async fn replicate(
        &self,
        mut connection: SwarmConnection,
    ) -> Result<ReplicationTask, HyperbeeError> {
        let _extension = self.register_extension().await?;
        let core = self.core().await;
        let handshake_hash = *connection.peer.stream.handshake_hash();
        let remote_public_key = *connection.remote_public_key();
        let (channel, open) = core
            .create_protocol_channel(1, connection.is_initiator, handshake_hash)
            .await?;
        core.set_replication_remote_public_key(channel.peer(), remote_public_key)
            .await?;
        Ok(tokio::spawn(async move {
            connection
                .peer
                .stream
                .write(&open)
                .await
                .map_err(|e| HyperbeeError::PeeroxideReplication(e.to_string()))?;
            let result = async {
                loop {
                    for packet in channel.drain()? {
                        connection
                            .peer
                            .stream
                            .write(&packet)
                            .await
                            .map_err(|e| HyperbeeError::PeeroxideReplication(e.to_string()))?;
                    }
                    match tokio::time::timeout(
                        Duration::from_millis(20),
                        connection.peer.stream.read(),
                    )
                    .await
                    {
                        Ok(Ok(Some(packet))) => {
                            channel.receive(&packet).await?;
                        }
                        Ok(Ok(None)) => break Ok(()),
                        Ok(Err(error)) => {
                            break Err(HyperbeeError::PeeroxideReplication(error.to_string()))
                        }
                        Err(_) => {}
                    }
                }
            }
            .await;
            if let Ok(close) = channel.close().await {
                let _ = connection.peer.stream.write(&close).await;
            }
            result
        }))
    }
}

#[derive(Clone, PartialEq, Message)]
struct BatchNodeIndex {
    #[prost(bytes = "vec", required, tag = "1")]
    index: Vec<u8>,
}

async fn batch_block(active: &BatchState, seq: u64) -> Result<Vec<u8>, HyperbeeError> {
    active
        .core
        .get(seq)
        .await?
        .ok_or(HyperbeeError::NoBlockAtSeqError(seq))
}

async fn load_batch_index(active: &BatchState, seq: u64) -> Result<YoloIndex, HyperbeeError> {
    let block = batch_block(active, seq).await?;
    // Only decode the outer index field during graph/offset passes. Decoding a
    // full NodeSchema here would duplicate every staged key/value merely to
    // inspect tree links. Unknown protobuf fields are skipped without being
    // materialized by this narrow schema.
    let node = BatchNodeIndex::decode(block.as_slice())?;
    Ok(YoloIndex::decode(node.index.as_slice())?)
}

async fn load_batch_node(
    active: &BatchState,
    seq: u64,
) -> Result<(NodeSchema, YoloIndex), HyperbeeError> {
    let block = batch_block(active, seq).await?;
    let node = NodeSchema::decode(block.as_slice())?;
    let index = YoloIndex::decode(node.index.as_slice())?;
    Ok((node, index))
}

fn canonical_level_order(
    level_count: usize,
    reachable: Option<&BTreeSet<usize>>,
    final_node: bool,
) -> Result<Vec<usize>, HyperbeeError> {
    if final_node {
        return Ok((0..level_count).collect());
    }

    // Hyperbee compacts holes by replacing each hole with the last remaining
    // level. Reproduce that order with two cursors instead of materializing a
    // full `Vec<Option<usize>>` for every level in the staged node.
    let mut compacted = Vec::with_capacity(reachable.map_or(0, BTreeSet::len));
    let mut cursor = 0usize;
    let mut right = level_count;
    while cursor < right {
        if cursor != 0 && reachable.is_some_and(|owned| owned.contains(&cursor)) {
            compacted.push(cursor);
            cursor += 1;
            continue;
        }

        let mut filled = false;
        while cursor < right {
            right -= 1;
            if right <= cursor {
                break;
            }
            if right != 0 && reachable.is_some_and(|owned| owned.contains(&right)) {
                compacted.push(right);
                cursor += 1;
                filled = true;
                break;
            }
        }
        if !filled && cursor >= right {
            break;
        }
    }
    Ok(compacted)
}

async fn canonical_batch_blocks(active: &BatchState) -> Result<Vec<Vec<u8>>, HyperbeeError> {
    let end = active.core.info().await?.length;
    if end <= active.start {
        return Ok(Vec::new());
    }

    let final_seq = end - 1;
    let mut reachable = BTreeMap::<u64, BTreeSet<usize>>::new();
    let mut pending = BTreeMap::<u64, BTreeSet<usize>>::new();
    pending.entry(final_seq).or_default().insert(0);
    while let Some(seq) = pending.keys().next_back().copied() {
        let mut offsets = pending.remove(&seq).unwrap_or_default();
        if seq == 0 {
            reachable.entry(seq).or_default().append(&mut offsets);
            continue;
        }
        let index = load_batch_index(active, seq).await?;
        let mut local = offsets;
        while let Some(offset) = local.pop_last() {
            if !reachable.entry(seq).or_default().insert(offset) {
                continue;
            }
            let Some(level) = index.levels.get(offset) else {
                return Err(HyperbeeError::InvalidArgument(format!(
                    "batch node {seq}:{offset} is out of bounds"
                )));
            };
            for child in level.children.chunks_exact(2) {
                let child_seq = child[0];
                let child_offset = usize::try_from(child[1]).map_err(|error| {
                    HyperbeeError::InvalidArgument(format!("batch child offset overflow: {error}"))
                })?;
                if child_seq == seq {
                    local.insert(child_offset);
                } else if child_seq < active.start {
                    // Pre-batch blocks are immutable inputs. Hyperbee child
                    // pointers only reference the same or an older sequence,
                    // so an old block cannot lead back into this staged batch.
                    // Treat it as a terminal edge instead of walking the
                    // historical tree just to discover nodes we will not
                    // rewrite.
                    continue;
                } else if !reachable
                    .get(&child_seq)
                    .is_some_and(|seen| seen.contains(&child_offset))
                {
                    pending.entry(child_seq).or_default().insert(child_offset);
                }
            }
        }
    }

    let capacity = usize::try_from(end - active.start)
        .map_err(|_| HyperbeeError::CorruptTree("batch range exceeds platform usize".into()))?;

    // Compute only the old->new child offsets required to rewrite references.
    // Keep one compact sorted vector per staged sequence instead of a tree node
    // allocation for every `(seq, offset)` pair.
    let mut offset_maps = vec![Vec::<(u64, u64)>::new(); capacity];
    for seq in active.start..end {
        if seq == 0 {
            continue;
        }
        let index = load_batch_index(active, seq).await?;
        let order = canonical_level_order(
            index.levels.len(),
            reachable.get(&seq),
            seq == final_seq,
        )?;
        let relative = usize::try_from(seq - active.start).map_err(|_| {
            HyperbeeError::CorruptTree("batch sequence offset exceeds platform usize".into())
        })?;
        let mapping = &mut offset_maps[relative];
        mapping.reserve(order.len());
        for (new_offset, old_offset) in order.into_iter().enumerate() {
            mapping.push((
                u64::try_from(old_offset).map_err(|_| {
                    HyperbeeError::CorruptTree("batch level offset exceeds u64".into())
                })?,
                u64::try_from(new_offset).map_err(|_| {
                    HyperbeeError::CorruptTree("batch compacted offset exceeds u64".into())
                })?,
            ));
        }
        mapping.sort_unstable_by_key(|(old_offset, _)| *old_offset);
    }

    let mut result = Vec::with_capacity(capacity);
    for seq in active.start..end {
        if seq == 0 {
            result.push(
                batch_block(active, seq).await?,
            );
            continue;
        }
        let (node, index) = load_batch_node(active, seq).await?;
        let order = canonical_level_order(
            index.levels.len(),
            reachable.get(&seq),
            seq == final_seq,
        )?;
        let mut levels = Vec::with_capacity(order.len());
        for old_offset in order {
            let mut level = index.levels.get(old_offset).cloned().ok_or_else(|| {
                HyperbeeError::CorruptTree(format!(
                    "batch node {seq} level {old_offset} is out of bounds"
                ))
            })?;
            for child in level.children.chunks_exact_mut(2) {
                let Some(relative) = child[0]
                    .checked_sub(active.start)
                    .and_then(|relative| usize::try_from(relative).ok())
                    .filter(|relative| *relative < offset_maps.len())
                else {
                    continue;
                };
                let mapping = &offset_maps[relative];
                if let Ok(position) =
                    mapping.binary_search_by_key(&child[1], |(old_offset, _)| *old_offset)
                {
                    child[1] = mapping[position].1;
                }
            }
            levels.push(level);
        }
        let index = YoloIndex { levels }.encode_to_vec();
        result.push(
            NodeSchema {
                index,
                key: node.key,
                value: node.value,
            }
            .encode_to_vec(),
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_level_order_matches_swap_compaction() {
        let cases = [
            (0, vec![]),
            (1, vec![]),
            (6, vec![1, 2, 3, 4, 5]),
            (6, vec![2, 5]),
            (9, vec![1, 4, 7, 8]),
            (12, vec![3, 5, 6, 11]),
        ];
        for (level_count, offsets) in cases {
            let reachable = offsets.into_iter().collect::<BTreeSet<_>>();
            let got = canonical_level_order(level_count, Some(&reachable), false).unwrap();

            let mut pending = (0..level_count)
                .map(|offset| reachable.contains(&offset).then_some(offset))
                .collect::<Vec<_>>();
            if !pending.is_empty() {
                pending[0] = None;
            }
            let mut expected = Vec::new();
            let mut cursor = 0;
            while cursor < pending.len() {
                if let Some(offset) = pending[cursor] {
                    expected.push(offset);
                    cursor += 1;
                } else if cursor + 1 == pending.len() {
                    pending.pop();
                } else {
                    pending[cursor] = pending.pop().unwrap();
                }
            }
            assert_eq!(got, expected);
        }
    }

    #[tokio::test]
    async fn batch_checkout_history_and_diff() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let batch = bee.batch().await?;
        batch.put(b"a", Some(b"one")).await?;
        batch.put(b"b", Some(b"two")).await?;
        assert!(bee.get(b"a").await?.is_none());
        assert_eq!(batch.get(b"a").await?.unwrap().value, Some(b"one".to_vec()));
        batch.flush().await?;
        assert_eq!(bee.version().await?, 3);
        assert_eq!(batch.get(b"a").await?.unwrap().value, Some(b"one".to_vec()));

        let old = bee.checkout(3).await?;
        assert!(old.get(b"a").await?.is_some());
        assert!(old.get(b"b").await?.is_some());
        assert!(matches!(
            old.put(b"x", None).await,
            Err(HyperbeeError::ReadOnly)
        ));

        bee.del(b"a").await?;
        let history = bee.create_history_stream(HistoryOptions::default()).await?;
        futures::pin_mut!(history);
        let mut entries = Vec::new();
        while let Some(entry) = history.next().await {
            entries.push(entry?);
        }
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].change, ChangeType::Del);

        let diff = bee.create_diff_stream(3, TraverseConfig::default()).await?;
        futures::pin_mut!(diff);
        let changes = diff.collect::<Vec<_>>().await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].as_ref().unwrap().left, None);
        Ok(())
    }

    #[tokio::test]
    async fn future_checkout_waits_for_requested_version() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let future = bee.checkout(2).await?;

        let read = tokio::spawn(async move { future.get_entry(b"later").await });
        tokio::task::yield_now().await;
        bee.put(b"later", Some(b"value")).await?;

        let entry = tokio::time::timeout(Duration::from_secs(2), read)
            .await
            .expect("future checkout should unblock")
            .expect("future checkout task should not panic")?
            .expect("future checkout should see requested version");
        assert_eq!(entry.value, Some(b"value".to_vec()));
        Ok(())
    }

    #[tokio::test]
    async fn is_hyperbee_reports_unavailable_header() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let core = bee.core().await;
        let result = Hyperbee::is_hyperbee_with_options(
            core,
            ReadOptions {
                wait: Some(false),
                ..ReadOptions::default()
            },
        )
        .await;
        assert!(matches!(result, Err(HyperbeeError::NoBlockAtSeqError(0))));
        Ok(())
    }

    #[tokio::test]
    async fn checkout_watchers_are_rejected() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"key", Some(b"value")).await?;
        let checkout = bee.snapshot().await?;

        let watch = checkout.watch();
        futures::pin_mut!(watch);
        assert!(matches!(
            watch.next().await,
            Some(Err(HyperbeeError::InvalidArgument(_)))
        ));
        assert!(matches!(
            checkout.get_and_watch(b"key").await,
            Err(HyperbeeError::InvalidArgument(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_keeps_old_fork_after_parent_truncates() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"a", Some(b"one")).await?;
        bee.put(b"b", Some(b"old-fork")).await?;
        let snapshot = bee.snapshot().await?;

        bee.core().await.truncate(2, None).await?;
        bee.clear_read_cache().await;
        bee.put(b"c", Some(b"new-fork")).await?;

        assert_eq!(
            snapshot.get_entry(b"b").await?.unwrap().value,
            Some(b"old-fork".to_vec())
        );
        assert!(snapshot.get_entry(b"c").await?.is_none());
        assert!(bee.get_entry(b"b").await?.is_none());
        assert_eq!(
            bee.get_entry(b"c").await?.unwrap().value,
            Some(b"new-fork".to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn watchers_follow_hypercore_events() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let watch = bee.watch();
        futures::pin_mut!(watch);
        let mut entry = bee.get_and_watch(b"key").await?;

        let (watch_event, entry_event, put) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), watch.next()),
            tokio::time::timeout(Duration::from_secs(2), entry.next()),
            async {
                tokio::task::yield_now().await;
                bee.put(b"key", Some(b"value")).await
            }
        );
        put?;
        let watch_event = watch_event.expect("watch should receive append event").unwrap()?;
        assert_eq!(watch_event.current.get_entry(b"key").await?.unwrap().value, Some(b"value".to_vec()));
        assert!(watch_event.previous.get_entry(b"key").await?.is_none());
        assert_eq!(
            entry_event.expect("entry watcher should receive append event")?.unwrap().value,
            Some(b"value".to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn watch_auto_closes_previous_snapshot_pair_on_next_value() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        let watch = bee.watch();
        futures::pin_mut!(watch);

        let (first, put) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), watch.next()),
            async {
                tokio::task::yield_now().await;
                bee.put(b"first", Some(b"one")).await
            }
        );
        put?;
        let first = first
            .expect("first watch event should arrive")
            .expect("first watch event should be present")?;
        let old_current = first.current.clone();
        let old_previous = first.previous.clone();

        let (second, put) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), watch.next()),
            async {
                tokio::task::yield_now().await;
                bee.put(b"second", Some(b"two")).await
            }
        );
        put?;
        let second = second
            .expect("second watch event should arrive")
            .expect("second watch event should be present")?;

        assert!(second.current.get_entry(b"second").await?.is_some());
        assert!(!old_current.readable().await);
        assert!(!old_previous.readable().await);
        Ok(())
    }

    #[tokio::test]
    async fn eager_watch_yields_existing_shallow_state() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"existing", Some(b"value")).await?;

        let watch = bee.watch_with_options(WatchOptions { eager: true });
        futures::pin_mut!(watch);
        let event = tokio::time::timeout(Duration::from_secs(2), watch.next())
            .await
            .expect("eager watcher should not wait for a new append")
            .expect("eager watcher should yield")?;

        assert_eq!(event.current.version().await?, bee.version().await?);
        assert_eq!(event.previous.version().await?, 1);
        assert_eq!(
            event.current.get_entry(b"existing").await?.unwrap().value,
            Some(b"value".to_vec())
        );
        assert!(event.previous.get_entry(b"existing").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn eager_watch_skips_shallowly_empty_history() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"gone", Some(b"value")).await?;
        bee.del(b"gone").await?;

        let watch = bee.watch_with_options(WatchOptions { eager: true });
        futures::pin_mut!(watch);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), watch.next())
                .await
                .is_err()
        );

        let next = tokio::time::timeout(Duration::from_secs(2), watch.next());
        tokio::pin!(next);
        tokio::task::yield_now().await;
        bee.put(b"visible", Some(b"now")).await?;
        let event = next
            .await
            .expect("eager watcher should resume on a shallow change")
            .expect("watcher should yield after a shallow change")?;
        assert_eq!(
            event.current.get_entry(b"visible").await?.unwrap().value,
            Some(b"now".to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn eager_range_watch_ignores_existing_keys_outside_range() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"outside", Some(b"old")).await?;

        let watch = bee.watch_range_with_options(
            TraverseConfig {
                min_value: crate::traverse::LimitValue::Finite(b"target".to_vec()),
                min_inclusive: true,
                max_value: crate::traverse::LimitValue::Finite(b"target\xff".to_vec()),
                max_inclusive: false,
                ..TraverseConfig::default()
            },
            WatchOptions { eager: true },
        );
        futures::pin_mut!(watch);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), watch.next())
                .await
                .is_err()
        );

        let next = tokio::time::timeout(Duration::from_secs(2), watch.next());
        tokio::pin!(next);
        tokio::task::yield_now().await;
        bee.put(b"target-a", Some(b"new")).await?;
        let event = next
            .await
            .expect("range watcher should resume on an in-range change")
            .expect("range watcher should yield after an in-range change")?;
        assert_eq!(
            event.current.get_entry(b"target-a").await?.unwrap().value,
            Some(b"new".to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn closing_checkout_keeps_parent_core_live() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        bee.put(b"before", Some(b"one")).await?;
        let checkout = bee.snapshot().await?;

        checkout.close().await?;

        assert_eq!(
            bee.get_entry(b"before").await?.unwrap().value,
            Some(b"one".to_vec())
        );
        bee.put(b"after", Some(b"two")).await?;
        assert_eq!(
            bee.get_entry(b"after").await?.unwrap().value,
            Some(b"two".to_vec())
        );
        Ok(())
    }

    #[tokio::test]
    async fn header_and_identity() -> Result<(), HyperbeeError> {
        let bee = Hyperbee::from_ram().await?;
        assert_eq!(bee.version().await?, 1);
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
            futures::pin_mut!(stream);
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
        let (first_result, second_result) = tokio::join!(
            async move {
                first.put(b"a", Some(b"one")).await?;
                first.flush().await
            },
            async move {
                second.put(b"b", Some(b"two")).await?;
                second.flush().await
            }
        );
        first_result?;
        second_result?;
        assert_eq!(bee.get(b"a").await?.unwrap().1, Some(b"one".to_vec()));
        assert_eq!(bee.get(b"b").await?.unwrap().1, Some(b"two".to_vec()));

        let batch = bee.batch().await?;
        let (third, fourth, fifth) = tokio::join!(
            batch.put(b"c", Some(b"three")),
            batch.put(b"d", Some(b"four")),
            batch.put(b"e", Some(b"five")),
        );
        third?;
        fourth?;
        fifth?;
        batch.flush().await?;
        assert_eq!(bee.get(b"c").await?.unwrap().1, Some(b"three".to_vec()));
        assert_eq!(bee.get(b"d").await?.unwrap().1, Some(b"four".to_vec()));
        assert_eq!(bee.get(b"e").await?.unwrap().1, Some(b"five".to_vec()));
        Ok(())
    }
}
