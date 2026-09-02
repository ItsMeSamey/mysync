//! High-level Corestore factory compatible with the current Holepunch Corestore model.

use async_lock::Mutex;
use futures::{
    StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use std::future::Future;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    GlobalCache, HypercoreBuilder, HypercoreError, Manifest, ManifestPrologue, PartialKeypair, Storage,
    default_signer_manifest, discovery_key,
    core::GroupUpdateHook,
    replication::{
        EncryptionProvider, FindingPeers, PeerEvent, ProtocolChannel, SessionHook,
        SessionOptions, SharedCore, ValueEncoding,
    },
    storage::{
        CorestoreAuth, CorestoreConfig, CorestoreDataAuditOptions, CorestoreDataAuditStats,
        CorestoreHandle, derive_corestore_namespace,
    },
};
use crate::replication::protomux::Frame;

const DEFAULT_NAMESPACE: [u8; 32] = [0; 32];

#[inline]
fn constructor_manifest_version(version: u64) -> u64 {
    if version == 0 {
        1
    } else {
        version
    }
}

/// Store-wide Merkle-node cache options matching Corestore 7.12.2 `treeCache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorestoreTreeCacheOptions {
    /// Xache generation-rotation threshold across all cores in this store.
    /// The physical cache can transiently retain more than this many entries,
    /// matching pinned Xache's approximate `maxSize` semantics.
    pub max_size: usize,
    /// Pinned Xache `maxAge` in milliseconds. Xache rotates two generations
    /// every `ceil(2 / 3 * maxAge)` milliseconds instead of tracking per-entry TTLs.
    /// `0` disables timed rotation, matching omitted/zero `maxAge`.
    pub max_age_ms: u64,
}

impl Default for CorestoreTreeCacheOptions {
    fn default() -> Self {
        Self {
            max_size: 8192,
            max_age_ms: 0,
        }
    }
}

/// Root Corestore constructor options corresponding to Corestore 7.12.2.
#[derive(Debug, Clone)]
pub struct CorestoreOptions {
    /// Optional persistent primary key. Supplying it requires [`Self::unsafe_primary_key`].
    pub primary_key: Option<[u8; 32]>,
    /// Explicit acknowledgement required by pinned Corestore when `primaryKey` is supplied.
    pub unsafe_primary_key: bool,
    /// Optional DeviceFile identifier.
    pub id: Option<String>,
    /// Skip DeviceFile validation/locking for explicitly backup-safe storage.
    pub allow_backup: bool,
    /// Wait for the DeviceFile lock instead of failing fast.
    pub wait: bool,
    /// Open physical Corestore storage read-only.
    pub read_only: bool,
    /// Override the Corestore-level default Hypercore writability. `Some(false)`
    /// marks the Corestore logically read-only without changing physical storage mode.
    pub writable: Option<bool>,
    /// Initial Corestore namespace.
    pub namespace: [u8; 32],
    /// Manifest version used for newly created named cores.
    pub manifest_version: u64,
    /// Store-wide physical Merkle-node cache.
    pub tree_cache: CorestoreTreeCacheOptions,
    /// Opaque cache inherited by newly opened underlying Hypercores.
    pub global_cache: Option<GlobalCache>,
    /// Whether `suspend()` should actually suspend physical storage.
    pub suspend: bool,
    /// Whether aggregate replication streams attach downloading cores.
    pub active: bool,
}

impl Default for CorestoreOptions {
    fn default() -> Self {
        Self {
            primary_key: None,
            unsafe_primary_key: false,
            id: None,
            allow_backup: false,
            wait: false,
            read_only: false,
            writable: None,
            namespace: DEFAULT_NAMESPACE,
            manifest_version: 1,
            tree_cache: CorestoreTreeCacheOptions::default(),
            global_cache: None,
            suspend: !cfg!(target_os = "android"),
            active: true,
        }
    }
}

/// Options for a lightweight Corestore session.
#[derive(Debug, Clone, Default)]
pub struct CorestoreSessionOptions {
    /// Explicit namespace. Omitted sessions reset to Corestore's default zero namespace,
    /// matching pinned `session(opts)` constructor behavior.
    pub namespace: Option<[u8; 32]>,
    /// Override the inherited manifest version.
    pub manifest_version: Option<u64>,
    /// Mark this Corestore session logically read-only.
    pub read_only: bool,
    /// Override logical Corestore writability. `Some(false)` marks it read-only.
    pub writable: Option<bool>,
    /// Override Corestore-level aggregate replication activity. Omitted defaults to true.
    pub active: Option<bool>,
    /// Override whether `suspend()` is enabled for this Corestore session.
    pub suspend: Option<bool>,
}

#[cfg(not(test))]
const CORE_GC_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(test)]
const CORE_GC_INTERVAL: Duration = Duration::from_millis(8);
#[cfg(not(test))]
const CORE_GC_GRACE: Duration = Duration::from_secs(6);
#[cfg(test)]
const CORE_GC_GRACE: Duration = Duration::from_millis(24);
const CORE_GC_EVICT_STRIKE: u8 = 4;

/// Options forwarded by [`Corestore::get`] when opening a Hypercore.
#[derive(Debug, Clone)]
pub struct CorestoreGetOptions {
    /// Deterministic Corestore name. Named cores are derived from the store primary key.
    pub name: Option<String>,
    /// Explicit Hypercore key.
    pub key: Option<[u8; 32]>,
    /// Existing Corestore discovery key. Without a public key this is open-only,
    /// matching Corestore JS's `discoveryKey` preload path.
    pub discovery_key: Option<[u8; 32]>,
    /// Explicit signing keypair. A named core derives this automatically when omitted.
    pub key_pair: Option<PartialKeypair>,
    /// Explicit authentication manifest. Corestore forwards this to both the shared Core
    /// and the returned Hypercore session, matching Corestore 7.12.2.
    pub manifest: Option<Manifest>,
    /// Session-local custom encryption provider.
    pub encryption: Option<Arc<dyn EncryptionProvider>>,
    /// Legacy session-local encryption key.
    pub encryption_key: Option<[u8; 32]>,
    /// Interpret `encryption_key` as an already-derived block key.
    pub is_block_key: bool,
    /// Session-local value codec. Corestore 7.12.2 forwards `valueEncoding` but not
    /// Hypercore's separate `encodeBatch` constructor option.
    pub value_encoding: Option<Arc<dyn ValueEncoding>>,
    /// Request an exclusive returned Hypercore session.
    pub exclusive: bool,
    /// Session-local missing-data wait callback.
    pub onwait: Option<SessionHook>,
    /// Put the shared Hypercore replicator into push-only mode when the session opens.
    pub push_only: bool,
    /// Override Hypercore writability.
    pub writable: Option<bool>,
    /// Override missing-data wait behavior.
    pub wait: Option<bool>,
    /// Override missing-data timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Override initial replication activity.
    pub active: Option<bool>,
    /// Persistent Corestore group topic.
    pub group: Option<[u8; 32]>,
    /// Delay before an inactive core stops advertising `downloading`. `None` keeps
    /// Hypercore's randomized 20-40 second default.
    pub not_downloading_linger_ms: Option<u64>,
    /// Permit authenticated higher-fork replication updates.
    pub allow_fork: bool,
    /// Accept and advertise unsolicited proof pushes.
    pub allow_push: bool,
    /// Optional minimum/maximum per-peer inflight request window.
    pub inflight_range: Option<(usize, usize)>,
    /// Promote a stored-key mismatch into overwrite when an explicit key is supplied.
    pub force: bool,
    /// Replace stored Core data when opening a Core that is not already live in this store.
    pub overwrite: bool,
    /// Enable ultra-legacy signature verification.
    pub legacy: bool,
    /// Opaque application cache attached to a newly opened underlying Core.
    pub global_cache: Option<GlobalCache>,
    /// Require the core to exist already.
    pub create_if_missing: bool,
}

impl Default for CorestoreGetOptions {
    fn default() -> Self {
        Self {
            name: None,
            key: None,
            discovery_key: None,
            key_pair: None,
            manifest: None,
            encryption: None,
            encryption_key: None,
            is_block_key: false,
            value_encoding: None,
            exclusive: false,
            onwait: None,
            push_only: false,
            writable: None,
            wait: None,
            timeout_ms: None,
            active: None,
            group: None,
            not_downloading_linger_ms: None,
            allow_fork: true,
            allow_push: false,
            inflight_range: None,
            force: false,
            overwrite: false,
            legacy: false,
            global_cache: None,
            create_if_missing: true,
        }
    }
}

/// Options for [`Corestore::audit`], matching Hypercore's internal audit toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorestoreAuditOptions {
    /// Verify Merkle-tree structure and authenticated parent hashes.
    pub tree: bool,
    /// Verify stored blocks against availability bits and leaf hashes.
    pub blocks: bool,
    /// Verify every set availability bit still has a stored block.
    pub bitfield: bool,
    /// Report damage without mutating storage.
    pub dry_run: bool,
}

impl Default for CorestoreAuditOptions {
    fn default() -> Self {
        Self {
            tree: true,
            blocks: true,
            bitfield: true,
            dry_run: false,
        }
    }
}

/// Per-core audit counters returned by [`Corestore::audit`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CorestoreAuditStats {
    /// Authenticated tree nodes inspected.
    pub tree_nodes: u64,
    /// Data blocks inspected.
    pub blocks: u64,
    /// Availability bits inspected.
    pub bits: u64,
    /// Invalid tree nodes removed during a mutating audit.
    pub dropped_tree_nodes: u64,
    /// Invalid blocks removed during a mutating audit.
    pub dropped_blocks: u64,
    /// Invalid availability bits cleared during a mutating audit.
    pub dropped_bits: u64,
    /// Whether the audit found storage corruption.
    pub corrupt: bool,
}

impl From<CorestoreDataAuditStats> for CorestoreAuditStats {
    fn from(value: CorestoreDataAuditStats) -> Self {
        Self {
            tree_nodes: value.tree_nodes,
            blocks: value.blocks,
            bits: value.bits,
            dropped_tree_nodes: value.dropped_tree_nodes,
            dropped_blocks: value.dropped_blocks,
            dropped_bits: value.dropped_bits,
            corrupt: value.corrupt,
        }
    }
}

/// One stored-core result from [`Corestore::audit`]. `audit == None` means the
/// non-dry-run tree audit found a missing authenticated root and deleted the core,
/// matching Hypercore's `core.audit()` null result for that corruption class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorestoreAuditEntry {
    /// Discovery key identifying the stored core.
    pub discovery_key: [u8; 32],
    /// Public key of the stored core.
    pub key: [u8; 32],
    /// Audit counters, or `None` when the core was deleted as irrecoverably corrupt.
    pub audit: Option<CorestoreAuditStats>,
}

#[derive(Debug, Default)]
struct CorestoreRegistry {
    roots: HashMap<[u8; 32], SharedCore>,
    // Corestore 7 binds each Core's `ondownloading` callback to the Corestore instance
    // that first opened that underlying Core. Aggregate stream attachment on a later
    // downloading transition therefore follows this owner, not the stream owner.
    first_opener_active: HashMap<[u8; 32], Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Copy)]
struct CorestoreGcCandidate {
    since: Instant,
    strikes: u8,
}

impl CorestoreGcCandidate {
    fn first_strike() -> Self {
        Self {
            since: Instant::now(),
            strikes: 1,
        }
    }
}

#[derive(Debug, Default)]
struct CorestoreSessionRegistry {
    handles: Vec<SharedCore>,
    finding_count: usize,
    finding_guards: Vec<FindingPeers>,
    watch_ids: HashSet<u64>,
    group_active_subscribers: Vec<UnboundedSender<CorestoreGroupActive>>,
}

#[derive(Debug)]
struct CorestoreChildRegistration {
    id: u64,
    closed: Weak<AtomicBool>,
    session_registry: Weak<StdMutex<CorestoreSessionRegistry>>,
}

#[derive(Debug)]
struct CorestoreInner {
    storage: CorestoreHandle,
    // ReadyResource keeps Corestore.primaryKey as ordinary in-memory state after close.
    // Cache it independently of RocksDB so deterministic key derivation stays available.
    primary_key: [u8; 32],
    registry: StdMutex<CorestoreRegistry>,
    opening: Mutex<()>,
    watchers: StdMutex<HashMap<u64, CorestoreWatchHook>>,
    next_watcher: AtomicU64,
    group_notifiers:
        StdMutex<HashMap<[u8; 32], HashMap<u64, UnboundedSender<CorestoreGroupUpdate>>>>,
    next_group_notifier: AtomicU64,
    core_session_counts: StdMutex<HashMap<[u8; 32], usize>>,
    gc_candidates: StdMutex<HashMap<[u8; 32], CorestoreGcCandidate>>,
    gc_worker_running: AtomicBool,
    corestores: StdMutex<Vec<CorestoreChildRegistration>>,
    next_corestore: AtomicU64,
    closed: AtomicBool,
}

/// Callback invoked when a new underlying Hypercore enters the shared Corestore tracker.
#[derive(Clone)]
pub struct CorestoreWatchHook(Arc<dyn Fn(SharedCore) + Send + Sync + 'static>);

impl std::fmt::Debug for CorestoreWatchHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CorestoreWatchHook").finish_non_exhaustive()
    }
}

impl CorestoreWatchHook {
    /// Create a typed Corestore watch callback.
    pub fn new(callback: impl Fn(SharedCore) + Send + Sync + 'static) -> Self {
        Self(Arc::new(callback))
    }

    fn call(&self, core: SharedCore) {
        (self.0)(core);
    }

    fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Active registration returned by [`Corestore::watch`].
///
/// Dropping the handle is equivalent to Corestore JS `unwatch(fn)` and avoids
/// depending on dynamic function identity in Rust.
#[derive(Debug)]
pub struct CorestoreWatchHandle {
    inner: Weak<CorestoreInner>,
    session_registry: Weak<StdMutex<CorestoreSessionRegistry>>,
    id: u64,
    active: bool,
}

impl CorestoreWatchHandle {
    /// Remove this watcher. Repeated calls are harmless.
    pub fn unwatch(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(inner) = self.inner.upgrade() {
            inner
                .watchers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.id);
        }
        if let Some(registry) = self.session_registry.upgrade() {
            registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .watch_ids
                .remove(&self.id);
        }
    }
}

impl Drop for CorestoreWatchHandle {
    fn drop(&mut self) {
        self.unwatch();
    }
}

/// Authenticated head update for a member of a Corestore group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorestoreGroupUpdate {
    /// Hypercore key whose authenticated head changed.
    pub key: [u8; 32],
    /// New authenticated length.
    pub length: u64,
    /// New authenticated fork.
    pub fork: u64,
}

/// Options for [`CorestoreGroupNotifyHandle::updates_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorestoreGroupUpdatesOptions {
    /// Inclusive lower bound for the persisted group-update timestamp.
    pub since: u64,
    /// Return newest updates first. Pinned Corestore defaults this to `true`.
    pub reverse: bool,
}

impl Default for CorestoreGroupUpdatesOptions {
    fn default() -> Self {
        Self {
            since: 0,
            reverse: true,
        }
    }
}

/// Store-wide `group-active` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorestoreGroupActive {
    /// Group topic.
    pub topic: [u8; 32],
    /// Updated member head.
    pub update: CorestoreGroupUpdate,
}

/// Receiver for typed Corestore `group-active` notifications.
#[derive(Debug)]
pub struct CorestoreGroupActiveReceiver {
    live: UnboundedReceiver<CorestoreGroupActive>,
}

impl CorestoreGroupActiveReceiver {
    /// Receive the next group-active notification.
    ///
    /// Corestore close does not remove EventEmitter listeners in pinned JavaScript, so this
    /// typed receiver likewise remains registered until it is dropped. A closed child that
    /// first opened a still-live shared Core can therefore continue to receive updates.
    pub async fn recv(&mut self) -> Option<CorestoreGroupActive> {
        self.live.next().await
    }
}

/// Active handle returned by [`Corestore::notify_group`].
#[derive(Debug)]
pub struct CorestoreGroupNotifyHandle {
    // Pinned GroupNotifyHandle stores `this._store = store`, so the handle keeps
    // Corestore storage alive even if the caller drops its last store reference.
    inner: Arc<CorestoreInner>,
    topic: [u8; 32],
    id: u64,
    live: UnboundedReceiver<CorestoreGroupUpdate>,
    active: bool,
}

impl CorestoreGroupNotifyHandle {
    /// Receive the next update for this group topic.
    pub async fn recv(&mut self) -> Option<CorestoreGroupUpdate> {
        self.live.next().await
    }

    /// Read the latest durable member keys for this group, newest first.
    ///
    /// This is the typed bounded equivalent of pinned
    /// `store.notifyGroup(topic).updates()`.
    pub fn updates(&self) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.updates_with_options(CorestoreGroupUpdatesOptions::default())
    }

    /// Read durable group member keys using pinned `since` / `reverse` semantics.
    pub fn updates_with_options(
        &self,
        options: CorestoreGroupUpdatesOptions,
    ) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.inner
            .storage
            .group_updates(self.topic, options.since, options.reverse)
    }

    /// Stop receiving group updates. Repeated calls are harmless.
    pub fn close(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut groups = self
            .inner
            .group_notifiers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(handles) = groups.get_mut(&self.topic) else {
            return;
        };
        handles.remove(&self.id);
        if handles.is_empty() {
            groups.remove(&self.topic);
        }
    }
}

impl Drop for CorestoreGroupNotifyHandle {
    fn drop(&mut self) {
        self.close();
    }
}

/// One application-visible event produced by an aggregate Corestore replication transport.
#[derive(Debug)]
pub struct CorestoreReplicationEvent {
    /// Discovery key of the Hypercore channel that produced the event.
    pub discovery_key: [u8; 32],
    /// Hypercore peer event.
    pub event: PeerEvent,
}

/// Aggregate Corestore Protomux state for one caller-owned encrypted duplex transport.
///
/// This is the transport-agnostic Rust equivalent of Corestore 7.12.2 `replicate()`.
/// The caller writes packets returned by [`Self::drain`] to one transport and feeds
/// complete incoming Protomux packets to [`Self::receive`]. Multiple Hypercores are
/// multiplexed over that same transport with independent local/remote channel ids.
#[derive(Debug)]
pub struct CorestoreProtocolMux {
    inner: Arc<CorestoreInner>,
    owner_registry: Arc<StdMutex<CorestoreSessionRegistry>>,
    owner_closed: Arc<AtomicBool>,
    is_initiator: bool,
    handshake_hash: [u8; 64],
    remote_public_key: Option<[u8; 32]>,
    active: Arc<AtomicBool>,
    initial_active: bool,
    next_channel_id: u64,
    channels: HashMap<[u8; 32], ProtocolChannel>,
    root_states: HashMap<[u8; 32], CorestoreMuxRootState>,
    pending: Vec<Vec<u8>>,
    retired: HashSet<[u8; 32]>,
    closed: bool,
}


#[derive(Debug, Clone, Copy)]
struct CorestoreMuxRootState {
    runtime_id: usize,
    downloading_at_creation: bool,
    observed_generation: u64,
    initial_pending: bool,
}

impl CorestoreProtocolMux {
    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed || self.inner.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Corestore replication transport is closed".into(),
            });
        }
        Ok(())
    }

    fn allocate_channel_id(&mut self) -> Result<u64, HypercoreError> {
        let id = self.next_channel_id;
        if id == 0 {
            return Err(HypercoreError::InvalidOperation {
                context: "Corestore Protomux channel id space exhausted".into(),
            });
        }
        self.next_channel_id = id.checked_add(1).unwrap_or(0);
        Ok(id)
    }

    async fn attach_root(&mut self, root: SharedCore) -> Result<(), HypercoreError> {
        let discovery_key = root.discovery_key().await?;
        if self.channels.contains_key(&discovery_key) {
            return Ok(());
        }
        let channel_id = self.allocate_channel_id()?;
        let (channel, open) = root
            .create_protocol_channel(channel_id, self.is_initiator, self.handshake_hash)
            .await?;
        if let Some(remote_public_key) = self.remote_public_key
            && let Err(error) = root
                .set_replication_remote_public_key(channel.peer(), remote_public_key)
                .await
        {
            let _ = channel.close().await;
            return Err(error);
        }
        self.pending.push(open);
        self.channels.insert(discovery_key, channel);
        Ok(())
    }

    async fn attach_downloading_roots(&mut self) -> Result<(), HypercoreError> {
        let roots = {
            let registry = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry
                .roots
                .iter()
                .map(|(key, root)| {
                    (
                        *key,
                        root.clone(),
                        registry.first_opener_active.get(key).cloned(),
                    )
                })
                .collect::<Vec<_>>()
        };
        for (discovery_key, root, first_opener_active) in roots {
            if self.channels.contains_key(&discovery_key) {
                continue;
            }
            let runtime_id = root.corestore_runtime_id();
            if self.retired.contains(&discovery_key)
                && self
                    .root_states
                    .get(&discovery_key)
                    .is_some_and(|state| state.runtime_id == runtime_id)
            {
                continue;
            }
            self.retired.remove(&discovery_key);

            // Refresh linger expiry before reading the packed transition snapshot. Corestore
            // keys off Replicator.downloading itself, not transient in-flight requests.
            let (_, generation) = root.refresh_corestore_downloading_snapshot().await;
            let first_opener_active = first_opener_active
                .is_some_and(|active| active.load(Ordering::Acquire));

            let should_attach = match self.root_states.get_mut(&discovery_key) {
                Some(state) if state.runtime_id == runtime_id => {
                    let transitioned = generation > state.observed_generation;
                    let initial = state.initial_pending;
                    state.initial_pending = false;
                    state.observed_generation = generation;

                    // Pinned replicate() does one stream-owner-gated scan of cores that
                    // were already downloading when the stream was created. Subsequent
                    // false->true transitions run Core.ondownloading, whose closure is
                    // bound to the Corestore instance that first opened the Core and then
                    // attaches that Core to every root-shared stream.
                    (initial
                        && state.downloading_at_creation
                        && self.initial_active)
                        || (transitioned && first_opener_active)
                }
                Some(state) => {
                    // CoreTracker GC can retire and later recreate the same discovery key.
                    // A recreated Core entered after this mux existed, so it has no initial
                    // stream-owner scan; only its new first-opener transition may attach it.
                    *state = CorestoreMuxRootState {
                        runtime_id,
                        downloading_at_creation: false,
                        observed_generation: generation,
                        initial_pending: false,
                    };
                    generation > 0 && first_opener_active
                }
                None => {
                    // A Core entering the tracker after replicate() was constructed can
                    // only become eligible through the first-opener ondownloading hook.
                    self.root_states.insert(
                        discovery_key,
                        CorestoreMuxRootState {
                            runtime_id,
                            downloading_at_creation: false,
                            observed_generation: generation,
                            initial_pending: false,
                        },
                    );
                    generation > 0 && first_opener_active
                }
            };

            if should_attach {
                self.attach_root(root).await?;
            }
        }
        Ok(())
    }

    /// Associate the authenticated transport peer identity with every existing and future
    /// Hypercore channel. This is used by the pinned global recovery-peer selector.
    pub async fn set_remote_public_key(
        &mut self,
        remote_public_key: [u8; 32],
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.remote_public_key = Some(remote_public_key);
        for channel in self.channels.values() {
            channel
                .core()
                .set_replication_remote_public_key(channel.peer(), remote_public_key)
                .await?;
        }
        Ok(())
    }

    /// Feed one complete Protomux packet from the shared transport.
    ///
    /// Incoming Hypercore opens for stored discovery keys lazily reopen the hidden Corestore
    /// root without creating an application Hypercore session. Unknown discovery keys are
    /// rejected with the remote opener's channel id, matching Protomux pairing semantics.
    pub async fn receive(
        &mut self,
        packet: &[u8],
    ) -> Result<Vec<CorestoreReplicationEvent>, HypercoreError> {
        self.ensure_open()?;
        let frames = Frame::decode(packet)?;
        for frame in &frames {
            let Frame::Open {
                channel_id,
                protocol,
                id,
                ..
            } = frame
            else {
                continue;
            };
            if protocol != "hypercore/alpha" {
                continue;
            }
            let Some(id) = id.as_deref() else {
                self.pending.push(Frame::reject(*channel_id)?);
                continue;
            };
            let Ok(discovery_key) = <[u8; 32]>::try_from(id) else {
                self.pending.push(Frame::reject(*channel_id)?);
                continue;
            };
            if self.channels.contains_key(&discovery_key) {
                continue;
            }
            // Pinned Corestore's ondiscoverykey callback is bound to the Corestore
            // session that created this replication stream. Child-store close does
            // not destroy the root-shared stream record, but `_attachMaybe()` returns
            // immediately once that owning store is closing. Existing channels stay
            // usable; only new incoming discovery-key attachments are suppressed.
            if self.owner_closed.load(Ordering::Acquire) {
                continue;
            }
            self.retired.remove(&discovery_key);
            match open_replication_root(
                &self.inner,
                &self.owner_registry,
                &self.active,
                discovery_key,
            )
            .await?
            {
                Some(root) => self.attach_root(root).await?,
                None => self.pending.push(Frame::reject(*channel_id)?),
            }
        }

        let keys = self.channels.keys().copied().collect::<Vec<_>>();
        let mut events = Vec::new();
        for discovery_key in keys {
            let Some(channel) = self.channels.get(&discovery_key) else {
                continue;
            };
            for event in channel.receive(packet).await? {
                events.push(CorestoreReplicationEvent {
                    discovery_key,
                    event,
                });
            }
        }
        self.retire_closed_channels();
        Ok(events)
    }

    /// Drain all currently available outgoing Protomux packets for this transport.
    ///
    /// Newly tracked cores are attached when their shared Replicator advertises downloading.
    /// Already attached channels remain attached while inactive, matching Corestore's
    /// root-shared StreamTracker behavior.
    pub async fn drain(&mut self) -> Result<Vec<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        self.attach_downloading_roots().await?;
        let mut outgoing = std::mem::take(&mut self.pending);
        for channel in self.channels.values() {
            outgoing.extend(channel.drain()?);
        }
        self.retire_closed_channels();
        Ok(outgoing)
    }

    fn retire_closed_channels(&mut self) {
        let closed = self
            .channels
            .iter()
            .filter_map(|(key, channel)| channel.closed().then_some(*key))
            .collect::<Vec<_>>();
        for key in closed {
            self.channels.remove(&key);
            self.retired.insert(key);
        }
    }

    /// Number of live Hypercore channels on this transport.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Close every Hypercore channel and return the corresponding Protomux close frames.
    pub async fn close(&mut self) -> Result<Vec<Vec<u8>>, HypercoreError> {
        if self.closed {
            return Ok(Vec::new());
        }
        self.closed = true;
        let channels = std::mem::take(&mut self.channels);
        let mut frames = Vec::with_capacity(channels.len());
        let mut first_error = None;
        for (_, channel) in channels {
            match channel.close().await {
                Ok(frame) => frames.push(frame),
                Err(error) if first_error.is_none() => first_error = Some(error),
                Err(_) => {}
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(frames),
        }
    }
}

/// High-level Corestore factory and session.
///
/// The root owns one persistent Corestore database. [`Corestore::session`] and
/// [`Corestore::namespace`] create lightweight sessions sharing that database.
/// Repeated `get` calls reuse one underlying [`SharedCore`] and return ordinary
/// Hypercore sessions, matching Corestore JS resource sharing semantics.
#[derive(Debug)]
pub struct Corestore {
    inner: Arc<CorestoreInner>,
    namespace: [u8; 32],
    manifest_version: AtomicU64,
    global_cache: Option<GlobalCache>,
    read_only: bool,
    should_suspend: bool,
    active: Arc<AtomicBool>,
    session_registry: Arc<StdMutex<CorestoreSessionRegistry>>,
    closed: Arc<AtomicBool>,
    root_session: bool,
    child_registration_id: Option<u64>,
}

impl Corestore {
    /// Open a Corestore database with pinned 7.12.2 defaults.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, HypercoreError> {
        Self::open_with_options(path, CorestoreOptions::default())
    }

    /// Open a Corestore database with explicit root constructor options.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        options: CorestoreOptions,
    ) -> Result<Self, HypercoreError> {
        if options.primary_key.is_some() && !options.unsafe_primary_key {
            return Err(HypercoreError::InvalidOperation {
                context: "Passing the Corestore primary key requires unsafe_primary_key=true".into(),
            });
        }
        let storage = CorestoreHandle::open_with_config(
            path,
            CorestoreConfig {
                id: options.id.clone(),
                wait: options.wait,
                read_only: options.read_only,
                allow_backup: options.allow_backup,
                tree_cache_max_size: options.tree_cache.max_size,
                tree_cache_max_age_ms: options.tree_cache.max_age_ms,
                ..CorestoreConfig::default()
            },
        )?;
        let primary_key = match options.primary_key {
            Some(primary_key) => {
                match storage.seed()? {
                    Some(stored) if stored != primary_key => {
                        return Err(HypercoreError::InvalidOperation {
                            context: "Another Corestore primary key is stored here".into(),
                        });
                    }
                    Some(_) => {}
                    None => {
                        storage.set_seed(primary_key, false)?;
                    }
                }
                primary_key
            }
            None => storage.primary_key()?,
        };
        Ok(Self {
            inner: Arc::new(CorestoreInner {
                storage,
                primary_key,
                registry: StdMutex::new(CorestoreRegistry::default()),
                opening: Mutex::new(()),
                watchers: StdMutex::new(HashMap::new()),
                next_watcher: AtomicU64::new(1),
                group_notifiers: StdMutex::new(HashMap::new()),
                next_group_notifier: AtomicU64::new(1),
                core_session_counts: StdMutex::new(HashMap::new()),
                gc_candidates: StdMutex::new(HashMap::new()),
                gc_worker_running: AtomicBool::new(false),
                corestores: StdMutex::new(Vec::new()),
                next_corestore: AtomicU64::new(1),
                closed: AtomicBool::new(false),
            }),
            namespace: options.namespace,
            manifest_version: AtomicU64::new(constructor_manifest_version(
                options.manifest_version,
            )),
            global_cache: options.global_cache,
            read_only: options.read_only || options.writable == Some(false),
            should_suspend: options.suspend,
            active: Arc::new(AtomicBool::new(options.active)),
            session_registry: Arc::new(StdMutex::new(CorestoreSessionRegistry::default())),
            closed: Arc::new(AtomicBool::new(false)),
            root_session: true,
            child_registration_id: None,
        })
    }

    /// Return the current 32-byte namespace.
    pub fn namespace_key(&self) -> [u8; 32] {
        self.namespace
    }

    /// Manifest version used for newly created named cores.
    pub fn manifest_version(&self) -> u64 {
        self.manifest_version.load(Ordering::Acquire)
    }

    /// Update the manifest version used by subsequent named-core creation.
    pub fn set_manifest_version(&self, version: u64) {
        self.manifest_version.store(version, Ordering::Release);
    }

    /// Whether aggregate replication created by this Corestore session is active.
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Enable or disable aggregate replication attachment for this Corestore session.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// Corestore-level opaque cache inherited by newly opened underlying Hypercores.
    pub fn global_cache(&self) -> Option<GlobalCache> {
        self.global_cache.clone()
    }

    /// Whether this Corestore session defaults returned Hypercores to read-only.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Whether this Corestore session honors `suspend()`.
    pub fn should_suspend(&self) -> bool {
        self.should_suspend
    }

    /// Watch for newly opened underlying cores in this shared Corestore.
    ///
    /// Existing tracked cores are not replayed, and opening another session for an
    /// already-tracked core does not fire the callback, matching Corestore 7.12.2.
    pub fn watch(
        &self,
        callback: CorestoreWatchHook,
    ) -> Result<CorestoreWatchHandle, HypercoreError> {
        // Pinned Corestore does not call `_maybeClosed()` from watch(). A closed child
        // can therefore re-register with the shared CoreTracker and observe later root
        // openings until explicitly unwatched or the root itself closes.
        let mut watchers = self
            .inner
            .watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut registry = self
            .session_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Pinned Corestore stores callbacks in a per-session Set. Re-registering
        // the same function on one Corestore instance is therefore idempotent,
        // while registering it on a sibling session remains independent.
        if let Some(id) = registry.watch_ids.iter().copied().find(|id| {
            watchers
                .get(id)
                .is_some_and(|existing| existing.ptr_eq(&callback))
        }) {
            return Ok(CorestoreWatchHandle {
                inner: Arc::downgrade(&self.inner),
                session_registry: Arc::downgrade(&self.session_registry),
                id,
                active: true,
            });
        }

        let id = self.inner.next_watcher.fetch_add(1, Ordering::Relaxed);
        watchers.insert(id, callback);
        registry.watch_ids.insert(id);
        Ok(CorestoreWatchHandle {
            inner: Arc::downgrade(&self.inner),
            session_registry: Arc::downgrade(&self.session_registry),
            id,
            active: true,
        })
    }

    /// Explicitly remove a watcher returned by [`Corestore::watch`].
    pub fn unwatch(&self, handle: &mut CorestoreWatchHandle) {
        handle.unwatch();
    }

    /// Subscribe to store-wide group activity.
    ///
    /// This is the typed Rust equivalent of Corestore's `group-active` EventEmitter event.
    pub fn subscribe_group_active(&self) -> Result<CorestoreGroupActiveReceiver, HypercoreError> {
        // EventEmitter listener registration remains legal after ReadyResource close.
        // If this Corestore session still owns a shared underlying Core, later group
        // activity from sibling sessions must still route through that first opener.
        let (sender, live) = unbounded();
        self.session_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .group_active_subscribers
            .push(sender);
        Ok(CorestoreGroupActiveReceiver { live })
    }

    /// Watch authenticated head updates for one Corestore group topic.
    ///
    /// Group notifier registrations are shared by Corestore sessions, matching the root-shared
    /// `_groupNotifiers` map in Corestore 7.12.2.
    pub fn notify_group(&self, topic: [u8; 32]) -> CorestoreGroupNotifyHandle {
        let id = self
            .inner
            .next_group_notifier
            .fetch_add(1, Ordering::Relaxed);
        let (sender, live) = unbounded();
        self.inner
            .group_notifiers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(topic)
            .or_default()
            .insert(id, sender);
        CorestoreGroupNotifyHandle {
            inner: Arc::clone(&self.inner),
            topic,
            id,
            live,
            active: true,
        }
    }

    /// Create aggregate Hypercore Protomux state for one shared encrypted transport.
    ///
    /// This is the caller-owned-transport equivalent of Corestore 7.12.2 `replicate()`.
    pub fn create_protocol_mux(
        &self,
        is_initiator: bool,
        handshake_hash: [u8; 64],
    ) -> Result<CorestoreProtocolMux, HypercoreError> {
        self.ensure_open()?;
        let root_states = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .iter()
            .map(|(key, root)| {
                let (downloading_at_creation, observed_generation) =
                    root.corestore_downloading_snapshot();
                (
                    *key,
                    CorestoreMuxRootState {
                        runtime_id: root.corestore_runtime_id(),
                        downloading_at_creation,
                        observed_generation,
                        initial_pending: true,
                    },
                )
            })
            .collect();
        Ok(CorestoreProtocolMux {
            inner: Arc::clone(&self.inner),
            owner_registry: Arc::clone(&self.session_registry),
            owner_closed: Arc::clone(&self.closed),
            is_initiator,
            handshake_hash,
            remote_public_key: None,
            active: Arc::clone(&self.active),
            initial_active: self.active.load(Ordering::Acquire),
            next_channel_id: 1,
            channels: HashMap::new(),
            root_states,
            pending: Vec::new(),
            retired: HashSet::new(),
            closed: false,
        })
    }

    /// Create a new Corestore session using pinned `session()` defaults.
    pub fn session(&self) -> Result<Self, HypercoreError> {
        self.session_with_options(CorestoreSessionOptions::default())
    }

    /// Create a new Corestore session with explicit session constructor options.
    pub fn session_with_options(
        &self,
        options: CorestoreSessionOptions,
    ) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        let session_registry = Arc::new(StdMutex::new(CorestoreSessionRegistry::default()));
        let closed = Arc::new(AtomicBool::new(false));
        let child_registration_id = {
            // Pinned Corestore keeps every child store in one root-shared set so
            // root `_close()` can close child Hypercore sessions before cores/storage.
            // Hold this registry while rechecking root liveness so a concurrent
            // root close either drains this child or rejects its creation.
            let mut corestores = self
                .inner
                .corestores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.ensure_open()?;
            corestores.retain(|child| {
                child
                    .closed
                    .upgrade()
                    .is_some_and(|closed| !closed.load(Ordering::Acquire))
            });
            let id = self.inner.next_corestore.fetch_add(1, Ordering::Relaxed);
            corestores.push(CorestoreChildRegistration {
                id,
                closed: Arc::downgrade(&closed),
                session_registry: Arc::downgrade(&session_registry),
            });
            id
        };
        Ok(Self {
            inner: self.inner.clone(),
            namespace: options.namespace.unwrap_or(DEFAULT_NAMESPACE),
            manifest_version: AtomicU64::new(constructor_manifest_version(
                options.manifest_version.unwrap_or_else(|| self.manifest_version()),
            )),
            global_cache: self.global_cache.clone(),
            read_only: options.read_only || options.writable == Some(false),
            should_suspend: options
                .suspend
                .unwrap_or(!cfg!(target_os = "android")),
            active: Arc::new(AtomicBool::new(options.active.unwrap_or(true))),
            session_registry,
            closed,
            root_session: false,
            child_registration_id: Some(child_registration_id),
        })
    }

    /// Create a namespaced Corestore session using Corestore JS's Blake2b derivation.
    pub fn namespace(&self, name: impl AsRef<[u8]>) -> Result<Self, HypercoreError> {
        self.namespace_with_options(name, CorestoreSessionOptions::default())
    }

    /// Create a namespaced Corestore session with explicit session constructor options.
    ///
    /// This mirrors pinned Corestore 7.12.2 `namespace(name, opts)`: the options are
    /// forwarded to `session(opts)`, but the namespace derived from the current namespace
    /// and `name` always wins over any `opts.namespace` value.
    pub fn namespace_with_options(
        &self,
        name: impl AsRef<[u8]>,
        mut options: CorestoreSessionOptions,
    ) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        options.namespace = Some(derive_corestore_namespace(self.namespace, name)?);
        self.session_with_options(options)
    }

    /// Derive the deterministic named-core keypair for this namespace.
    pub fn create_key_pair(&self, name: impl AsRef<[u8]>) -> Result<PartialKeypair, HypercoreError> {
        self.create_key_pair_in_namespace(name, self.namespace)
    }

    /// Derive a deterministic keypair for an explicit Corestore namespace.
    ///
    /// This is the typed Rust equivalent of Corestore 7.12.2
    /// `createKeyPair(name, ns = this.ns)`: callers can override `ns` without
    /// creating a temporary namespace session.
    pub fn create_key_pair_in_namespace(
        &self,
        name: impl AsRef<[u8]>,
        namespace: [u8; 32],
    ) -> Result<PartialKeypair, HypercoreError> {
        CorestoreHandle::create_key_pair_from_primary(self.inner.primary_key, namespace, name)
    }

    /// Return the persistent Corestore primary key.
    ///
    /// Pinned Corestore keeps `primaryKey` as in-memory state after ReadyResource close.
    /// Rust therefore keeps it readable from both closed child and closed root sessions.
    pub fn primary_key(&self) -> Result<[u8; 32], HypercoreError> {
        Ok(self.inner.primary_key)
    }

    /// Read one stored core's authentication record without opening a Hypercore session.
    ///
    /// This is the typed Rust equivalent of Corestore 7.12.2 `getAuth(discoveryKey)`.
    pub fn get_auth(
        &self,
        discovery_key: [u8; 32],
    ) -> Result<Option<CorestoreAuth>, HypercoreError> {
        self.ensure_storage_live()?;
        self.inner.storage.get_auth(discovery_key)
    }

    /// Audit every migrated stored core using Corestore 7.12.2's public helper semantics.
    ///
    /// JavaScript exposes this as an async iterator. Rust returns the bounded typed result
    /// vector in Corestore key order; each row contains the discovery key, Hypercore key,
    /// and the underlying Hypercore audit counters (or `None` when destructive root repair
    /// deleted the stored core).
    pub async fn audit(
        &self,
        options: CorestoreAuditOptions,
    ) -> Result<Vec<CorestoreAuditEntry>, HypercoreError> {
        self.ensure_storage_live()?;
        let discovery_keys = self.inner.storage.discovery_keys()?;
        let mut results = Vec::with_capacity(discovery_keys.len());
        for discovery_key in discovery_keys {
            self.ensure_storage_live()?;
            let Some(info) = self.inner.storage.get_info(discovery_key)? else {
                continue;
            };
            if info.version < 1 {
                continue;
            }
            if info.auth.is_none() {
                continue;
            }
            let core = self
                .get(CorestoreGetOptions {
                    discovery_key: Some(discovery_key),
                    create_if_missing: false,
                    active: Some(false),
                    ..CorestoreGetOptions::default()
                })
                .await?;
            let key = core.key().await?;
            let audit = core
                .audit_corestore_data(CorestoreDataAuditOptions {
                    tree: options.tree,
                    blocks: options.blocks,
                    bitfield: options.bitfield,
                    dry_run: options.dry_run,
                })
                .await?;
            let _ = core.close().await;
            results.push(CorestoreAuditEntry {
                discovery_key,
                key,
                audit: audit.map(Into::into),
            });
        }
        Ok(results)
    }

    /// Create a static prologue-authenticated Corestore view over an existing core's data.
    ///
    /// This matches Corestore 7.12.2 `staticify(core, opts)`: no blocks or tree nodes are
    /// copied. The new key is a zero-quorum manifest whose prologue authenticates the
    /// source storage head, and the new Corestore record reuses the source state pointer pair.
    /// The head/auth read is taken from one locked logical Corestore view, so sparse blocks are
    /// never fetched merely to construct the prologue.
    pub async fn staticify(
        &self,
        core: &SharedCore,
        mut options: CorestoreGetOptions,
    ) -> Result<SharedCore, HypercoreError> {
        self.ensure_open()?;
        let (core_pointer, data_pointer, head) = core.corestore_staticify_source().await?;
        let Some((length, root_hash)) = head else {
            return Err(HypercoreError::InvalidOperation {
                context: "Core must have data".into(),
            });
        };
        if length == 0 {
            return Err(HypercoreError::InvalidOperation {
                context: "Core must have data".into(),
            });
        }
        let manifest = Manifest {
            version: 1,
            allow_patch: false,
            quorum: 0,
            signers: Vec::new(),
            prologue: Some(ManifestPrologue {
                hash: root_hash,
                length,
            }),
            linked: None,
            user_data: None,
        };
        let key = manifest.key(false)?;
        let static_discovery_key = self
            .inner
            .storage
            .create_static_core(core_pointer, data_pointer, manifest)?;
        debug_assert_eq!(static_discovery_key, discovery_key(&key));

        // JS forwards `{ ...opts, key }`: key is overwritten, every other selector stays.
        options.key = Some(key);
        self.get(options).await
    }

    /// List every core stored in the shared Corestore.
    ///
    /// This matches Corestore JS `store.list()` with no namespace argument.
    pub fn list(&self) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.ensure_storage_live()?;
        self.inner.storage.discovery_keys()
    }

    /// List named cores for an explicit Corestore namespace.
    pub fn list_namespace(&self, namespace: [u8; 32]) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.ensure_storage_live()?;
        self.inner.storage.list_namespace(namespace)
    }

    /// Rust convenience for `list_namespace(self.namespace_key())`.
    pub fn list_current_namespace(&self) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.list_namespace(self.namespace)
    }

    /// Open a named core using deterministic Corestore key derivation.
    pub async fn get_by_name(&self, name: impl Into<String>) -> Result<SharedCore, HypercoreError> {
        self.get(CorestoreGetOptions {
            name: Some(name.into()),
            ..CorestoreGetOptions::default()
        })
        .await
    }

    /// Open a core by its public Hypercore key.
    pub async fn get_by_key(&self, key: [u8; 32]) -> Result<SharedCore, HypercoreError> {
        self.get(CorestoreGetOptions {
            key: Some(key),
            ..CorestoreGetOptions::default()
        })
        .await
    }

    /// Reopen a core by its Corestore discovery key.
    pub async fn get_by_discovery_key(
        &self,
        discovery_key: [u8; 32],
    ) -> Result<SharedCore, HypercoreError> {
        self.get(CorestoreGetOptions {
            discovery_key: Some(discovery_key),
            create_if_missing: false,
            ..CorestoreGetOptions::default()
        })
        .await
    }

    /// Evict idle underlying cores whose Corestore GC grace period has elapsed.
    ///
    /// Corestore 7.12.2 keeps an idle core for roughly six seconds before closing it. Rust
    /// runs the same close-before-delete reclamation automatically from a lazy root-scoped
    /// worker; callers that need deterministic reclamation can also invoke this sweep explicitly.
    pub async fn collect_garbage(&self) -> Result<usize, HypercoreError> {
        self.ensure_open()?;
        let _opening = self.inner.opening.lock().await;
        self.ensure_open()?;
        Ok(collect_expired_roots_inner(&self.inner).await)
    }

    /// Suspend physical Corestore storage I/O shared by every session of this store.
    ///
    /// The call drains in-flight Rust Corestore database operations, pauses RocksDB
    /// background work, releases the DeviceFile lock, and blocks later database I/O
    /// until [`Corestore::resume`] completes.
    pub async fn suspend(&self) -> Result<(), HypercoreError> {
        self.ensure_storage_live()?;
        if !self.should_suspend {
            return Ok(());
        }
        self.inner.storage.suspend()
    }

    /// Resume shared physical Corestore storage after [`Corestore::suspend`].
    pub async fn resume(&self) -> Result<(), HypercoreError> {
        self.ensure_storage_live()?;
        self.inner.storage.resume()
    }

    /// Whether the shared Corestore database is suspended or transitioning suspension state.
    pub fn is_suspended(&self) -> bool {
        self.inner.storage.is_suspended()
    }

    /// Resolve fallible Corestore `get` option overrides before selecting/opening a Core.
    ///
    /// Corestore 7.12.2 awaits `opts.preload` before `_openCore`; a rejection therefore
    /// aborts without opening or creating the requested Hypercore. The transformer can
    /// replace every option represented by [`CorestoreGetOptions`].
    pub async fn get_with_preload<F, Fut>(
        &self,
        options: CorestoreGetOptions,
        preload: F,
    ) -> Result<SharedCore, HypercoreError>
    where
        F: FnOnce(CorestoreGetOptions) -> Fut,
        Fut: Future<Output = Result<CorestoreGetOptions, HypercoreError>>,
    {
        self.get(preload(options).await?).await
    }

    /// Open or create a Hypercore managed by this store.
    pub async fn get(&self, mut options: CorestoreGetOptions) -> Result<SharedCore, HypercoreError> {
        self.ensure_open()?;
        // Pinned Corestore branches on `if (opts.name)`, so an empty JS string is not
        // a named selector. Rust's typed String option needs the same normalization.
        if options.name.as_deref() == Some("") {
            options.name = None;
        }
        if options.writable.is_none() && self.read_only {
            options.writable = Some(false);
        }

        let _opening = self.inner.opening.lock().await;
        self.ensure_open()?;
        collect_expired_roots_inner(&self.inner).await;

        // Corestore's `_auth(discoveryKey, opts)` deliberately allows overlapping
        // selectors. A name-resolved alias wins first; otherwise `opts.discoveryKey`
        // wins over the key/manifest-derived discovery key. Keep the session's explicit
        // keyPair separate because named Core authentication always derives its own
        // deterministic keyPair while the returned Hypercore session still receives
        // `opts.keyPair` unchanged.
        let session_key_pair = options.key_pair.clone();
        let mut core_key_pair = options.key_pair.clone();
        let mut core_manifest = options.manifest.clone();
        let mut selected = None;
        let mut alias_exists = false;
        let discovery_only_preload = options.name.is_none()
            && options.discovery_key.is_some()
            && options.key.is_none()
            && options.manifest.is_none();

        if discovery_only_preload {
            let dkey = options.discovery_key.expect("checked above");
            // Pinned `_preloadCheckIfExists` consults physical HypercoreStorage before
            // `_openCore`, so a tracker-only family deleted by audit still fails here.
            if !self.inner.storage.has_core(dkey, false)? {
                return Err(HypercoreError::InvalidOperation {
                    context: "No Hypercore is stored here".into(),
                });
            }
        }

        if let Some(name) = options.name.as_deref() {
            selected = self.inner.storage.get_alias(self.namespace, name)?;
            alias_exists = selected.is_some();
            core_key_pair = Some(self.inner.storage.create_key_pair(self.namespace, name)?);
            if selected.is_none() && core_manifest.is_none() {
                let mut manifest = default_signer_manifest(
                    core_key_pair
                        .as_ref()
                        .expect("named Corestore auth always has a key pair")
                        .public
                        .to_bytes(),
                );
                manifest.version = self.manifest_version();
                core_manifest = Some(manifest);
            }
        } else if core_manifest.is_none()
            && let Some(key_pair) = core_key_pair.as_ref()
        {
            let mut manifest = default_signer_manifest(key_pair.public.to_bytes());
            manifest.version = self.manifest_version();
            core_manifest = Some(manifest);
        }

        let auth_key = match options.key {
            Some(key) => Some(key),
            None => core_manifest
                .as_ref()
                .map(|manifest| manifest.key(false))
                .transpose()?,
        };
        let desired_discovery_key = selected
            .or(options.discovery_key)
            .or_else(|| auth_key.as_ref().map(discovery_key))
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Could not derive discovery from input".into(),
            })?;

        let tracked = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .contains_key(&desired_discovery_key);
        let physically_stored = self.inner.storage.has_core(desired_discovery_key, false)?;
        if tracked || physically_stored {
            selected = Some(desired_discovery_key);
        } else {
            if !options.create_if_missing {
                return Err(HypercoreError::InvalidOperation {
                    context: "No Hypercore is stored here".into(),
                });
            }
            let Some(key) = auth_key else {
                return Err(HypercoreError::InvalidOperation {
                    context: "Could not derive discovery from input".into(),
                });
            };
            if discovery_key(&key) != desired_discovery_key {
                return Err(HypercoreError::BadArgument {
                    context: "Cannot create a Corestore core whose explicit discovery key does not match its key or manifest".into(),
                });
            }
            // An unbound Corestore runtime lets Hypercore create the new mapping from
            // the authenticated key. `ensure_binding` will allocate the pointer pair.
            selected = None;
        }

        let session_options = SessionOptions {
            key_pair: session_key_pair,
            writable: options.writable,
            wait: options.wait,
            timeout_ms: options.timeout_ms,
            active: options.active,
            push_only: options.push_only,
            manifest: options.manifest.clone(),
            onwait: options.onwait.clone(),
            value_encoding: options.value_encoding.clone(),
            encryption: options.encryption.clone(),
            encryption_key: options.encryption_key,
            is_block_key: options.is_block_key,
            ..SessionOptions::default()
        };

        if let Some(dkey) = selected
            && let Some(root) = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .get(&dkey)
                .cloned()
        {
            if let Some(group) = options.group {
                // Corestore 7.12.2 resumes a tracked Core with
                // `resumeGroup(core, group).catch(noop)`: an ungrouped Core may
                // acquire the requested group, but a conflicting request against
                // an already-grouped Core is intentionally ignored and must not
                // prevent the new Hypercore session from opening.
                if root.group().await?.is_none() {
                    let _ = root.set_group(group).await;
                }
            }
            let session = if options.exclusive {
                root.exclusive_session(session_options).await?
            } else {
                root.session(session_options).await?
            };
            self.install_core_session_tracker(dkey, &session);
            return Ok(session);
        }

        let storage = Storage::new_corestore(&self.inner.storage, selected).await?;
        let mut builder = HypercoreBuilder::new(storage);
        if let Some(key) = auth_key {
            builder = builder.key(key);
        }
        if let Some(key_pair) = core_key_pair {
            builder = builder.key_pair(key_pair);
        }
        if let Some(manifest) = core_manifest {
            builder = builder.manifest(manifest);
        }
        // Corestore JS tracks an underlying `Core` separately from the Hypercore
        // sessions returned by `get()`. The Core itself does not contribute to
        // `Replicator.updateActivity`; only returned sessions do. Keep this hidden
        // Rust ownership root strong for the GC grace window, but never active.
        builder = builder.active(false);
        if let Some(group) = options.group {
            builder = builder.group(group);
        }
        if let Some(milliseconds) = options.not_downloading_linger_ms {
            builder = builder.not_downloading_linger(milliseconds);
        }
        builder = builder
            .allow_fork(options.allow_fork)
            .allow_push(options.allow_push)
            .force(options.force)
            .overwrite(options.overwrite)
            .legacy(options.legacy);
        if let Some((min, max)) = options.inflight_range {
            builder = builder.inflight_range(min, max);
        }
        if let Some(global_cache) = options.global_cache.or_else(|| self.global_cache.clone()) {
            builder = builder.global_cache_value(global_cache);
        }
        if !options.create_if_missing {
            builder = builder.open(true);
        }

        let root = SharedCore::from_hypercore(builder.build().await?);
        let inner = Arc::downgrade(&self.inner);
        let owner_registry = Arc::clone(&self.session_registry);
        root.set_group_update_hook(Some(GroupUpdateHook::new(move |event| {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            publish_group_update(&inner, &owner_registry, event);
        })))
        .await;
        let dkey = root.discovery_key().await?;
        if let Some(name) = options.name
            && !alias_exists
            && !physically_stored
        {
            let aliased = self
                .inner
                .storage
                .set_alias(self.namespace, name, dkey, false)?;
            if aliased != dkey {
                root.close().await?;
                return Err(HypercoreError::InvalidOperation {
                    context: "Corestore alias was concurrently assigned to another core".into(),
                });
            }
        }
        {
            let mut registry = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.roots.insert(dkey, root.clone());
            registry
                .first_opener_active
                .insert(dkey, Arc::clone(&self.active));
        }
        self.notify_watchers(&root);
        let session = if options.exclusive {
            root.exclusive_session(session_options).await?
        } else {
            root.session(session_options).await?
        };
        self.install_core_session_tracker(dkey, &session);
        Ok(session)
    }

    /// Mark all currently and subsequently opened cores as waiting for peer discovery.
    ///
    /// The returned RAII guard mirrors Corestore JS `findingPeers()`: dropping or
    /// calling [`CorestoreFindingPeers::done`] releases every per-core guard, while
    /// cores opened during the interval are enrolled automatically.
    pub fn finding_peers(&self) -> Result<CorestoreFindingPeers, HypercoreError> {
        // Pinned Corestore does not call `_maybeClosed()` here. After ReadyResource
        // close there are no live sessions to enroll, but obtaining and completing
        // the callback remains valid and harmless.
        let mut registry = self
            .session_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.finding_count += 1;
        if registry.finding_count == 1 {
            registry.finding_guards = registry
                .handles
                .iter()
                .map(SharedCore::finding_peers)
                .collect();
        }
        Ok(CorestoreFindingPeers {
            registry: Arc::downgrade(&self.session_registry),
            active: true,
        })
    }

    /// Close all Hypercore sessions created from this Corestore session.
    /// Closing the root Corestore also closes its shared underlying cores.
    pub async fn close(&self) -> Result<(), HypercoreError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.root_session {
            // Reject new work from every store session before waiting for any
            // currently opening core to finish. The shared opening lock then
            // makes the root extraction below race-free.
            self.inner.closed.store(true, Ordering::Release);
        }
        let _opening = self.inner.opening.lock().await;
        self.clear_session_watchers();
        if self.root_session {
            self.inner
                .watchers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            self.inner
                .core_session_counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            self.inner
                .gc_candidates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
        }
        let mut handles = {
            let mut registry = self
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.finding_count = 0;
            registry.finding_guards.clear();
            std::mem::take(&mut registry.handles)
        };
        if self.root_session {
            // Corestore 7.12.2 awaits every child store close before closing the
            // shared Core tracker and root HypercoreStorage. Drain each child's
            // session-local handles here while the opening barrier excludes new cores.
            let children = {
                let mut corestores = self
                    .inner
                    .corestores
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut *corestores)
            };
            for child in children {
                if let Some(closed) = child.closed.upgrade() {
                    closed.store(true, Ordering::Release);
                }
                if let Some(registry) = child.session_registry.upgrade() {
                    let mut registry = registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    registry.finding_count = 0;
                    registry.finding_guards.clear();
                    registry.watch_ids.clear();
                    handles.extend(std::mem::take(&mut registry.handles));
                }
            }
        }
        let mut first_error = None;
        for handle in handles {
            if let Err(error) = handle.close().await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        if !self.root_session
            && let Some(id) = self.child_registration_id
        {
            self.inner
                .corestores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .retain(|child| child.id != id);
        }
        if self.root_session {
            let roots = {
                let mut registry = self
                    .inner
                    .registry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                registry.first_opener_active.clear();
                std::mem::take(&mut registry.roots)
            };
            for root in roots.into_values() {
                if let Err(error) = root.close().await
                    && first_error.is_none()
                {
                    first_error = Some(error);
                }
            }
            // Pinned Corestore closes tracked cores before closing its root
            // HypercoreStorage. Do the same even if a core close failed so the
            // RocksDB/DeviceFile lifetime is not left to unrelated stale Arcs.
            if let Err(error) = self.inner.storage.close()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn install_core_session_tracker(&self, discovery_key: [u8; 32], session: &SharedCore) {
        let inner_open = Arc::downgrade(&self.inner);
        let registry_open = Arc::downgrade(&self.session_registry);
        let inner_close = inner_open.clone();
        let registry_close = registry_open.clone();

        session.install_corestore_session_tracker(
            move |session| {
                if let Some(inner) = inner_open.upgrade() {
                    *inner
                        .core_session_counts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .entry(discovery_key)
                        .or_insert(0) += 1;
                    inner
                        .gc_candidates
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&discovery_key);
                }
                if let Some(registry) = registry_open.upgrade() {
                    let mut registry = registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if registry.finding_count > 0 {
                        registry.finding_guards.push(session.finding_peers());
                    }
                    registry.handles.push(session);
                }
            },
            move || {
                if let Some(registry) = registry_close.upgrade() {
                    registry
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .handles
                        .retain(|handle| !handle.closed());
                }
                let Some(inner) = inner_close.upgrade() else {
                    return;
                };
                let became_idle = {
                    let mut counts = inner
                        .core_session_counts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let Some(count) = counts.get_mut(&discovery_key) else {
                        return;
                    };
                    if *count > 1 {
                        *count -= 1;
                        false
                    } else {
                        counts.remove(&discovery_key);
                        true
                    }
                };
                if became_idle {
                    inner
                        .gc_candidates
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(discovery_key, CorestoreGcCandidate::first_strike());
                    start_core_gc_worker(&inner);
                }
            },
        );
    }


    fn notify_watchers(&self, core: &SharedCore) {
        notify_watchers_inner(&self.inner, core);
    }

    fn clear_session_watchers(&self) {
        let ids = {
            let mut registry = self
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut registry.watch_ids)
        };
        if ids.is_empty() {
            return;
        }
        let mut watchers = self
            .inner
            .watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in ids {
            watchers.remove(&id);
        }
    }

    fn ensure_storage_live(&self) -> Result<(), HypercoreError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Corestore root is closed".into(),
            });
        }
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed.load(Ordering::Acquire) || self.inner.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Corestore is closed".into(),
            });
        }
        Ok(())
    }
}

async fn collect_expired_roots_inner(inner: &Arc<CorestoreInner>) -> usize {
    let now = Instant::now();
    let expired = inner
        .gc_candidates
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter_map(|(key, candidate)| {
            (now.saturating_duration_since(candidate.since) >= CORE_GC_GRACE).then_some(*key)
        })
        .collect::<Vec<_>>();
    collect_gc_roots(inner, expired).await
}

async fn collect_gc_roots(inner: &Arc<CorestoreInner>, candidates: Vec<[u8; 32]>) -> usize {
    let mut removed = 0;
    for discovery_key in candidates {
        if inner
            .core_session_counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&discovery_key)
        {
            inner
                .gc_candidates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&discovery_key);
            continue;
        }
        let root = inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .get(&discovery_key)
            .cloned();
        let Some(root) = root else {
            inner
                .gc_candidates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&discovery_key);
            continue;
        };
        if !root.idle_for_corestore_gc() {
            inner
                .gc_candidates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(discovery_key, CorestoreGcCandidate::first_strike());
            continue;
        }

        // CoreTracker closes the underlying Core before removing it from the
        // tracker, and removes it even if close rejects. Explicitly close the
        // hidden Rust root as well so weak sessions are passively retired and
        // pending storage state is flushed before the registry entry disappears.
        let _ = root.close().await;
        {
            let mut registry = inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.roots.remove(&discovery_key);
            registry.first_opener_active.remove(&discovery_key);
        }
        inner
            .gc_candidates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&discovery_key);
        removed += 1;
    }
    removed
}

fn advance_core_gc_strikes(
    candidates: &mut HashMap<[u8; 32], CorestoreGcCandidate>,
) -> Vec<[u8; 32]> {
    candidates
        .iter_mut()
        .filter_map(|(key, candidate)| {
            candidate.strikes = candidate.strikes.saturating_add(1);
            (candidate.strikes >= CORE_GC_EVICT_STRIKE).then_some(*key)
        })
        .collect()
}

fn start_core_gc_worker(inner: &Arc<CorestoreInner>) {
    if inner.closed.load(Ordering::Acquire) {
        return;
    }
    if inner
        .gc_worker_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let weak = Arc::downgrade(inner);
    if std::thread::Builder::new()
        .name("hypercore-corestore-gc".into())
        .spawn(move || corestore_gc_worker(weak))
        .is_err()
    {
        inner.gc_worker_running.store(false, Ordering::Release);
    }
}

fn corestore_gc_worker(weak: Weak<CorestoreInner>) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        if inner.closed.load(Ordering::Acquire) {
            inner.gc_worker_running.store(false, Ordering::Release);
            return;
        }

        let has_candidates = !inner
            .gc_candidates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty();
        if !has_candidates {
            // Publish the stopped state before the final candidate check. If an
            // idle transition races this handoff it either starts a replacement
            // worker or this worker reacquires ownership and keeps running.
            inner.gc_worker_running.store(false, Ordering::Release);
            if inner.closed.load(Ordering::Acquire) {
                return;
            }
            let has_candidates = !inner
                .gc_candidates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty();
            if !has_candidates {
                return;
            }
            if inner
                .gc_worker_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            continue;
        }

        // Pinned CoreTracker uses one shared two-second interval. Each newly idle
        // core starts at strike 1 and every shared tick advances all candidates;
        // strike 4 closes it. Consequently the first candidate waits ~6 seconds,
        // while candidates joining an already-running interval can wait ~4-6.
        std::thread::sleep(CORE_GC_INTERVAL);
        if inner.closed.load(Ordering::Acquire) {
            inner.gc_worker_running.store(false, Ordering::Release);
            return;
        }

        block_on_corestore_gc(async {
            let _opening = inner.opening.lock().await;
            if inner.closed.load(Ordering::Acquire) {
                return;
            }
            let ready = {
                let mut candidates = inner
                    .gc_candidates
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                advance_core_gc_strikes(&mut candidates)
            };
            collect_gc_roots(&inner, ready).await;
        });
    }
}

struct CorestoreGcThreadWaker(std::thread::Thread);

impl std::task::Wake for CorestoreGcThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on_corestore_gc<F: Future>(future: F) -> F::Output {
    let waker = std::task::Waker::from(Arc::new(CorestoreGcThreadWaker(std::thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => return output,
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

async fn open_replication_root(
    inner: &Arc<CorestoreInner>,
    owner_registry: &Arc<StdMutex<CorestoreSessionRegistry>>,
    owner_active: &Arc<AtomicBool>,
    discovery_key: [u8; 32],
) -> Result<Option<SharedCore>, HypercoreError> {
    if inner.closed.load(Ordering::Acquire) {
        return Err(HypercoreError::SessionClosed {
            context: "Corestore is closed".into(),
        });
    }
    let _opening = inner.opening.lock().await;
    if inner.closed.load(Ordering::Acquire) {
        return Err(HypercoreError::SessionClosed {
            context: "Corestore is closed".into(),
        });
    }
    if let Some(root) = inner
        .registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .roots
        .get(&discovery_key)
        .cloned()
    {
        return Ok(Some(root));
    }
    if !inner.storage.has_core(discovery_key, false)? {
        return Ok(None);
    }

    let storage = Storage::new_corestore(&inner.storage, Some(discovery_key)).await?;
    let root = SharedCore::from_hypercore(
        HypercoreBuilder::new(storage)
            .active(false)
            .open(true)
            .build()
            .await?,
    );
    let weak_inner = Arc::downgrade(inner);
    let owner_registry = Arc::clone(owner_registry);
    root.set_group_update_hook(Some(GroupUpdateHook::new(move |event| {
        let Some(inner) = weak_inner.upgrade() else {
            return;
        };
        publish_group_update(&inner, &owner_registry, event);
    })))
    .await;
    {
        let mut registry = inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.roots.insert(discovery_key, root.clone());
        registry
            .first_opener_active
            .insert(discovery_key, Arc::clone(owner_active));
    }
    notify_watchers_inner(inner, &root);
    Ok(Some(root))
}

fn notify_watchers_inner(inner: &CorestoreInner, core: &SharedCore) {
    let callbacks = inner
        .watchers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for callback in callbacks {
        callback.call(core.clone());
    }
}

fn publish_group_update(
    inner: &CorestoreInner,
    owner_registry: &Arc<StdMutex<CorestoreSessionRegistry>>,
    event: crate::replication::events::GroupUpdate,
) {
    let update = CorestoreGroupUpdate {
        key: event.head.key,
        length: event.head.length,
        fork: event.head.fork,
    };
    let active = CorestoreGroupActive {
        topic: event.group,
        update,
    };
    owner_registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .group_active_subscribers
        .retain(|sender| sender.unbounded_send(active).is_ok());

    let mut groups = inner
        .group_notifiers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut remove_group = false;
    if let Some(handles) = groups.get_mut(&event.group) {
        handles.retain(|_, sender| sender.unbounded_send(update).is_ok());
        remove_group = handles.is_empty();
    }
    if remove_group {
        groups.remove(&event.group);
    }
}

/// RAII guard for a Corestore-wide peer-discovery interval.
#[derive(Debug)]
pub struct CorestoreFindingPeers {
    registry: Weak<StdMutex<CorestoreSessionRegistry>>,
    active: bool,
}

impl CorestoreFindingPeers {
    /// End the discovery interval. Repeated calls are harmless.
    pub fn done(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        let mut registry = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if registry.finding_count == 0 {
            return;
        }
        registry.finding_count -= 1;
        if registry.finding_count == 0 {
            registry.finding_guards.clear();
        }
    }
}

impl Drop for CorestoreFindingPeers {
    fn drop(&mut self) {
        self.done();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct PrefixEncoding;

    impl ValueEncoding for PrefixEncoding {
        fn encode(&self, value: &[u8]) -> Result<Vec<u8>, HypercoreError> {
            let mut encoded = Vec::with_capacity(value.len() + 1);
            encoded.push(0x7f);
            encoded.extend_from_slice(value);
            Ok(encoded)
        }

        fn decode(&self, value: &[u8]) -> Result<Vec<u8>, HypercoreError> {
            match value.split_first() {
                Some((&0x7f, rest)) => Ok(rest.to_vec()),
                _ => Err(HypercoreError::InvalidOperation {
                    context: "missing Corestore forwarded valueEncoding prefix".into(),
                }),
            }
        }
    }

    async fn wait_for_root_eviction(store: &Corestore, discovery_key: [u8; 32]) {
        for _ in 0..40 {
            if !store
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .contains_key(&discovery_key)
            {
                return;
            }
            futures_timer::Delay::new(Duration::from_millis(5)).await;
        }
        panic!("Corestore GC worker did not evict idle core within test deadline");
    }

    #[test]
    fn resource_gc_shared_interval_advances_all_candidates_by_strike() {
        let first = [0x71; 32];
        let second = [0x72; 32];
        let mut candidates = HashMap::new();
        candidates.insert(first, CorestoreGcCandidate::first_strike());

        assert!(advance_core_gc_strikes(&mut candidates).is_empty());
        assert_eq!(candidates[&first].strikes, 2);

        candidates.insert(second, CorestoreGcCandidate::first_strike());
        assert!(advance_core_gc_strikes(&mut candidates).is_empty());
        assert_eq!(candidates[&first].strikes, 3);
        assert_eq!(candidates[&second].strikes, 2);

        assert_eq!(advance_core_gc_strikes(&mut candidates), vec![first]);
        assert_eq!(candidates[&first].strikes, 4);
        assert_eq!(candidates[&second].strikes, 3);
        let mut ready = advance_core_gc_strikes(&mut candidates);
        ready.sort();
        assert_eq!(ready, vec![first, second]);
    }

    #[tokio::test]
    async fn corestore_writable_false_is_session_policy_not_physical_storage_mode() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                writable: Some(false),
                ..CorestoreOptions::default()
            },
        )
        .unwrap();
        assert!(store.read_only());

        let readonly = store.get_by_name("logical-readonly").await.unwrap();
        assert!(!readonly.writable());
        assert!(readonly.append(b"blocked").await.is_err());

        let writable = store
            .get(CorestoreGetOptions {
                name: Some("logical-readonly".into()),
                writable: Some(true),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert!(writable.writable());
        writable.append(b"allowed").await.unwrap();
        assert_eq!(writable.length().await.unwrap(), 1);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_get_accepts_discovery_key_with_key_and_manifest_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let secret = crate::generate_signing_key();
        let manifest = default_signer_manifest(secret.verifying_key().to_bytes());
        let key = manifest.key(false).unwrap();
        let dkey = discovery_key(&key);

        let missing = store
            .get(CorestoreGetOptions {
                discovery_key: Some(dkey),
                ..CorestoreGetOptions::default()
            })
            .await;
        assert!(missing.is_err());

        let created = store
            .get(CorestoreGetOptions {
                key: Some(key),
                discovery_key: Some(dkey),
                manifest: Some(manifest.clone()),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(created.key().await.unwrap(), key);
        assert_eq!(created.discovery_key().await.unwrap(), dkey);
        assert_eq!(created.manifest().await.unwrap(), Some(manifest));

        let reopened = store
            .get(CorestoreGetOptions {
                discovery_key: Some(dkey),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(reopened.key().await.unwrap(), key);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_named_auth_derives_core_keypair_but_preserves_session_keypair() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let explicit_secret = crate::generate_signing_key();
        let explicit = PartialKeypair {
            public: explicit_secret.verifying_key(),
            secret: Some(explicit_secret),
        };
        let derived = store.create_key_pair("named-auth").unwrap();
        assert_ne!(explicit.public.to_bytes(), derived.public.to_bytes());

        let core = store
            .get(CorestoreGetOptions {
                name: Some("named-auth".into()),
                key_pair: Some(explicit.clone()),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let mut expected_manifest = default_signer_manifest(derived.public.to_bytes());
        expected_manifest.version = store.manifest_version();
        assert_eq!(core.key().await.unwrap(), expected_manifest.key(false).unwrap());
        assert_eq!(
            core.key_pair().unwrap().public.to_bytes(),
            explicit.public.to_bytes()
        );

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_get_without_identity_rejects_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let error = store.get(CorestoreGetOptions::default()).await.unwrap_err();
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_tree_cache_is_store_wide_and_configurable() {
        let default_directory = tempfile::tempdir().unwrap();
        let default_store = Corestore::open(default_directory.path()).unwrap();
        assert_eq!(default_store.inner.storage.test_tree_cache_max_size(), 8192);
        assert_eq!(default_store.inner.storage.test_tree_cache_max_age_ms(), 0);
        default_store.close().await.unwrap();

        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                tree_cache: CorestoreTreeCacheOptions {
                    max_size: 1,
                    max_age_ms: 1337,
                },
                ..CorestoreOptions::default()
            },
        )
        .unwrap();
        assert_eq!(store.inner.storage.test_tree_cache_max_size(), 1);
        assert_eq!(store.inner.storage.test_tree_cache_max_age_ms(), 1337);

        let first = store.get_by_name("tree-cache-first").await.unwrap();
        first.append(b"first").await.unwrap();
        let first_key = first.discovery_key().await.unwrap();
        assert!(store
            .inner
            .storage
            .test_read_tree_node_into_shared_cache(first_key, 0)
            .unwrap());
        assert_eq!(store.inner.storage.test_tree_cache_len(), 1);

        let second = store.get_by_name("tree-cache-second").await.unwrap();
        second.append(b"second").await.unwrap();
        let second_key = second.discovery_key().await.unwrap();
        assert!(store
            .inner
            .storage
            .test_read_tree_node_into_shared_cache(second_key, 0)
            .unwrap());
        assert_eq!(store.inner.storage.test_tree_cache_len(), 1);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_physical_read_only_can_coexist_with_writable_root_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let writable = Corestore::open(directory.path()).unwrap();

        let readonly = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                read_only: true,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();
        assert!(!writable.inner.storage.is_closed());
        assert!(!readonly.inner.storage.is_closed());
        assert!(readonly.read_only());
        assert_ne!(
            writable.inner.storage.test_allocation_identity(),
            readonly.inner.storage.test_allocation_identity()
        );
        assert_eq!(writable.inner.storage.path(), readonly.inner.storage.path());
        let secondary_path = readonly
            .inner
            .storage
            .test_secondary_path()
            .expect("concurrent read-only root should use RocksDB secondary mode");
        assert!(!secondary_path.starts_with(directory.path()));

        readonly.suspend().await.unwrap();
        readonly.resume().await.unwrap();
        assert!(!writable.inner.storage.is_closed());

        readonly.close().await.unwrap();
        assert!(!secondary_path.exists());
        assert!(!writable.inner.storage.is_closed());
        writable.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_physical_read_only_reopens_existing_storage_without_device_lock() {
        let directory = tempfile::tempdir().unwrap();
        {
            let store = Corestore::open(directory.path()).unwrap();
            let core = store.get_by_name("physical-readonly").await.unwrap();
            core.append(b"persisted").await.unwrap();
            store.close().await.unwrap();
        }

        let readonly = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                read_only: true,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();
        assert!(readonly.read_only());
        assert!(readonly.inner.storage.test_secondary_path().is_none());
        let core = readonly.get_by_name("physical-readonly").await.unwrap();
        assert!(!core.writable());
        assert_eq!(core.get(0).await.unwrap(), Some(b"persisted".to_vec()));
        assert!(core.append(b"blocked").await.is_err());
        readonly.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_session_read_only_policy_is_local_and_defaults_independently() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store
            .session_with_options(CorestoreSessionOptions {
                read_only: true,
                ..CorestoreSessionOptions::default()
            })
            .unwrap();
        assert!(!store.read_only());
        assert!(child.read_only());

        let child_core = child.get_by_name("session-policy").await.unwrap();
        assert!(!child_core.writable());
        let root_core = store.get_by_name("session-policy").await.unwrap();
        assert!(root_core.writable());
        root_core.append(b"root-write").await.unwrap();

        child.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn constructor_options_control_primary_key_manifest_cache_and_replication_activity() {
        let rejected = tempfile::tempdir().unwrap();
        assert!(matches!(
            Corestore::open_with_options(
                rejected.path(),
                CorestoreOptions {
                    primary_key: Some([0x41; 32]),
                    ..CorestoreOptions::default()
                },
            ),
            Err(HypercoreError::InvalidOperation { .. })
        ));

        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                primary_key: Some([0x42; 32]),
                unsafe_primary_key: true,
                id: Some("constructor-options".into()),
                namespace: [0x43; 32],
                manifest_version: 2,
                global_cache: Some(GlobalCache::new(String::from("root-cache"))),
                suspend: false,
                active: false,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();

        assert_eq!(store.primary_key().unwrap(), [0x42; 32]);
        assert_eq!(store.namespace_key(), [0x43; 32]);
        assert_eq!(store.manifest_version(), 2);
        assert!(!store.active());
        assert!(!store.should_suspend());
        assert_eq!(
            store
                .global_cache()
                .as_ref()
                .and_then(|cache| cache.downcast_ref::<String>())
                .map(String::as_str),
            Some("root-cache")
        );

        let named = store.get_by_name("manifest-v2").await.unwrap();
        assert_eq!(named.manifest().await.unwrap().unwrap().version, 2);
        assert_eq!(
            named
                .global_cache()
                .as_ref()
                .and_then(|cache| cache.downcast_ref::<String>())
                .map(String::as_str),
            Some("root-cache")
        );

        let secret = crate::generate_signing_key();
        let key_pair = PartialKeypair {
            public: secret.verifying_key(),
            secret: Some(secret),
        };
        let by_key_pair = store
            .get(CorestoreGetOptions {
                key_pair: Some(key_pair),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(by_key_pair.manifest().await.unwrap().unwrap().version, 2);

        let mut inactive_mux = store.create_protocol_mux(true, [0x31; 64]).unwrap();
        assert!(inactive_mux.drain().await.unwrap().is_empty());
        assert_eq!(inactive_mux.channel_count(), 0);
        inactive_mux.close().await.unwrap();

        store.set_active(true);
        let mut active_mux = store.create_protocol_mux(true, [0x32; 64]).unwrap();
        assert!(!active_mux.drain().await.unwrap().is_empty());
        assert!(active_mux.channel_count() >= 1);

        store.suspend().await.unwrap();
        assert!(!store.is_suspended());

        active_mux.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn create_key_pair_accepts_explicit_namespace_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let name = b"explicit-namespace";

        let current = store.create_key_pair(name).unwrap();
        let explicit_current = store
            .create_key_pair_in_namespace(name, store.namespace_key())
            .unwrap();
        assert_eq!(current.public, explicit_current.public);
        assert_eq!(current.secret, explicit_current.secret);

        let child = store.namespace("app").unwrap();
        let child_pair = child.create_key_pair(name).unwrap();
        let explicit_child = store
            .create_key_pair_in_namespace(name, child.namespace_key())
            .unwrap();
        assert_eq!(child_pair.public, explicit_child.public);
        assert_eq!(child_pair.secret, explicit_child.secret);
        assert_ne!(current.public, child_pair.public);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_session_defaults_and_overrides_match_pinned_constructor() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                namespace: [0x51; 32],
                manifest_version: 2,
                active: false,
                suspend: false,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();

        let child = store.session().unwrap();
        assert_eq!(child.namespace_key(), DEFAULT_NAMESPACE);
        assert_eq!(child.manifest_version(), 2);
        assert!(child.active());
        assert_eq!(child.should_suspend(), !cfg!(target_os = "android"));

        let override_namespace = [0x52; 32];
        let overridden = store
            .session_with_options(CorestoreSessionOptions {
                namespace: Some(override_namespace),
                manifest_version: Some(7),
                active: Some(false),
                suspend: Some(false),
                ..CorestoreSessionOptions::default()
            })
            .unwrap();
        assert_eq!(overridden.namespace_key(), override_namespace);
        assert_eq!(overridden.manifest_version(), 7);
        assert!(!overridden.active());
        assert!(!overridden.should_suspend());

        let namespaced = store.namespace("child-space").unwrap();
        assert_eq!(
            namespaced.namespace_key(),
            derive_corestore_namespace([0x51; 32], b"child-space").unwrap()
        );
        assert_eq!(namespaced.manifest_version(), 2);
        assert!(namespaced.active());

        let namespaced_with_options = store
            .namespace_with_options(
                "option-space",
                CorestoreSessionOptions {
                    // Pinned namespace(name, opts) overwrites this field with the
                    // namespace derived from the current session and `name`.
                    namespace: Some([0xff; 32]),
                    manifest_version: Some(9),
                    read_only: true,
                    writable: None,
                    active: Some(false),
                    suspend: Some(false),
                },
            )
            .unwrap();
        assert_eq!(
            namespaced_with_options.namespace_key(),
            derive_corestore_namespace([0x51; 32], b"option-space").unwrap()
        );
        assert_eq!(namespaced_with_options.manifest_version(), 9);
        assert!(namespaced_with_options.read_only());
        assert!(!namespaced_with_options.active());
        assert!(!namespaced_with_options.should_suspend());

        overridden.close().await.unwrap();
        namespaced_with_options.close().await.unwrap();
        namespaced.close().await.unwrap();
        child.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn zero_manifest_version_is_constructor_falsy_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                manifest_version: 0,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();

        // Pinned Corestore uses `opts.manifestVersion || 1` in its constructor.
        assert_eq!(store.manifest_version(), 1);

        // Direct property mutation in JS can still set zero, but constructing a child
        // session routes the value through the constructor and normalizes it again.
        store.set_manifest_version(0);
        assert_eq!(store.manifest_version(), 0);
        let inherited = store.session().unwrap();
        assert_eq!(inherited.manifest_version(), 1);

        let explicit = store
            .session_with_options(CorestoreSessionOptions {
                manifest_version: Some(0),
                ..CorestoreSessionOptions::default()
            })
            .unwrap();
        assert_eq!(explicit.manifest_version(), 1);

        explicit.close().await.unwrap();
        inherited.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn closed_child_and_namespace_sessions_are_removed_from_root_registry_immediately() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let before = store
            .inner
            .corestores
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();

        let mut sessions = Vec::new();
        for _ in 0..10 {
            sessions.push(store.session().unwrap());
        }
        assert_eq!(
            store
                .inner
                .corestores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            before + sessions.len()
        );
        for session in &sessions {
            session.close().await.unwrap();
        }
        assert_eq!(
            store
                .inner
                .corestores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            before,
            "closed Corestore sessions must leave the root-shared child registry immediately"
        );

        let mut namespaces = Vec::new();
        for index in 0..10 {
            namespaces.push(store.namespace(format!("ns-{index}")).unwrap());
        }
        assert_eq!(
            store
                .inner
                .corestores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            before + namespaces.len()
        );
        for namespace in &namespaces {
            namespace.close().await.unwrap();
        }
        assert_eq!(
            store
                .inner
                .corestores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            before,
            "closed namespace sessions must leave the root-shared child registry immediately"
        );

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn reopening_named_core_does_not_regenerate_manifest_from_new_default_version() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                manifest_version: 1,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();
        let first = store.get_by_name("stable-manifest").await.unwrap();
        let key = first.key().await.unwrap();
        let discovery = first.discovery_key().await.unwrap();
        assert_eq!(first.manifest().await.unwrap().unwrap().version, 1);
        first.close().await.unwrap();

        wait_for_root_eviction(&store, discovery).await;
        store.set_manifest_version(2);

        let reopened = store.get_by_name("stable-manifest").await.unwrap();
        assert_eq!(reopened.key().await.unwrap(), key);
        assert_eq!(reopened.manifest().await.unwrap().unwrap().version, 1);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_staticify_reuses_data_with_prologue_manifest_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let source = store.get_by_name("static-source").await.unwrap();
        source.append(b"one").await.unwrap();
        source.append(b"two").await.unwrap();
        let source_key = source.key().await.unwrap();
        let source_discovery_key = source.discovery_key().await.unwrap();
        let source_info = store
            .inner
            .storage
            .get_info(source_discovery_key)
            .unwrap()
            .unwrap();
        let expected_hash = source.tree_hash(2).await.unwrap();

        let static_core = store
            .staticify(&source, CorestoreGetOptions::default())
            .await
            .unwrap();
        let static_key = static_core.key().await.unwrap();
        let static_discovery_key = static_core.discovery_key().await.unwrap();
        assert_ne!(static_key, source_key);
        let static_info = store
            .inner
            .storage
            .get_info(static_discovery_key)
            .unwrap()
            .unwrap();
        let source_info_after = store
            .inner
            .storage
            .get_info(source_discovery_key)
            .unwrap()
            .unwrap();
        assert_eq!(static_info.core_pointer, source_info.core_pointer);
        assert_eq!(static_info.data_pointer, source_info.data_pointer);
        assert_eq!(source_info_after.core_pointer, source_info.core_pointer);
        assert_eq!(source_info_after.data_pointer, source_info.data_pointer);
        assert_eq!(source_info_after.auth, static_info.auth);
        assert_eq!(
            source_info_after.auth.as_ref().unwrap().discovery_key,
            static_discovery_key
        );
        let manifest = static_core.manifest().await.unwrap().unwrap();
        assert_eq!(manifest.version, 1);
        assert_eq!(manifest.quorum, 0);
        assert!(manifest.signers.is_empty());
        assert_eq!(
            manifest.prologue,
            Some(ManifestPrologue {
                hash: expected_hash,
                length: 2,
            })
        );
        assert_eq!(static_core.get(0).await.unwrap().as_deref(), Some(&b"one"[..]));
        assert_eq!(static_core.get(1).await.unwrap().as_deref(), Some(&b"two"[..]));
        // The already-open source family remains usable even though the durable auth slot
        // at its shared core pointer now contains the static manifest.
        assert_eq!(source.get(1).await.unwrap().as_deref(), Some(&b"two"[..]));

        static_core.close().await.unwrap();
        source.close().await.unwrap();
        let reopened = store
            .get(CorestoreGetOptions {
                key: Some(static_key),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(reopened.get(1).await.unwrap().as_deref(), Some(&b"two"[..]));
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_staticify_reads_sparse_storage_head_without_fetching_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let source = store.get_by_name("sparse-static-source").await.unwrap();
        source.append(b"one").await.unwrap();
        source.append(b"two").await.unwrap();
        let source_info = store
            .inner
            .storage
            .get_info(source.discovery_key().await.unwrap())
            .unwrap()
            .unwrap();
        let head = source_info.head.expect("persisted source head");

        source.clear(1, 2).await.unwrap();
        assert!(!source.has(1).await.unwrap());
        assert_eq!(source.waits(), 0);

        let static_core = store
            .staticify(&source, CorestoreGetOptions::default())
            .await
            .unwrap();
        assert_eq!(source.waits(), 0);
        let manifest = static_core.manifest().await.unwrap().unwrap();
        assert_eq!(
            manifest.prologue,
            Some(ManifestPrologue {
                hash: head.root_hash,
                length: head.length,
            })
        );

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_staticify_rejects_empty_core_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let source = store.get_by_name("empty-static-source").await.unwrap();
        let error = store
            .staticify(&source, CorestoreGetOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_audit_reports_healthy_default_cores_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let a = store.get_by_name("audit-a").await.unwrap();
        let b = store.get_by_name("audit-b").await.unwrap();
        a.append(b"a0").await.unwrap();
        a.append(b"a1").await.unwrap();
        b.append(b"b0").await.unwrap();

        let rows = store.audit(CorestoreAuditOptions::default()).await.unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            let stats = row.audit.expect("healthy core audit");
            assert!(!stats.corrupt);
            assert_eq!(stats.dropped_tree_nodes, 0);
            assert_eq!(stats.dropped_blocks, 0);
            assert_eq!(stats.dropped_bits, 0);
            assert!(stats.tree_nodes > 0);
            assert!(stats.blocks > 0);
            assert_eq!(stats.bits, stats.blocks);
        }

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_audit_dry_run_is_non_destructive() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store.get_by_name("audit-dry-run").await.unwrap();
        core.append(b"value").await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();

        let before = store.get_auth(discovery_key).unwrap();
        let rows = store
            .audit(CorestoreAuditOptions {
                dry_run: true,
                ..CorestoreAuditOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].audit.is_some());
        assert_eq!(store.get_auth(discovery_key).unwrap(), before);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_audit_refreshes_live_bitfield_after_destructive_repair() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store.get_by_name("audit-live-bitfield").await.unwrap();
        core.append(b"value").await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();
        assert!(core.has(0).await.unwrap());

        store
            .inner
            .storage
            .test_delete_block(discovery_key, 0)
            .unwrap();
        let rows = store
            .audit(CorestoreAuditOptions {
                tree: false,
                blocks: false,
                bitfield: true,
                dry_run: false,
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].audit.as_ref().unwrap().dropped_bits, 1);
        assert!(!core.has(0).await.unwrap());

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_audit_invalidates_live_tree_caches_for_pruned_ranges() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store.get_by_name("audit-live-tree").await.unwrap();
        core.append(b"left").await.unwrap();
        core.append(b"right").await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();

        // Prime both the Hypercore node cache and the store-wide physical tree cache.
        core.tree_hash_from_storage(Some(1)).await.unwrap();
        assert!(store
            .inner
            .storage
            .test_read_tree_node_into_shared_cache(discovery_key, 2)
            .unwrap());
        assert!(store.inner.storage.test_tree_cache_len() > 0);
        store
            .inner
            .storage
            .test_delete_tree_node(discovery_key, 2)
            .unwrap();
        assert_eq!(store.inner.storage.test_tree_cache_len(), 0);

        let rows = store
            .audit(CorestoreAuditOptions {
                tree: true,
                blocks: false,
                bitfield: false,
                dry_run: false,
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].audit.as_ref().unwrap().dropped_tree_nodes, 1);
        assert!(core.tree_hash_from_storage(Some(1)).await.is_err());

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_audit_keeps_deleted_core_family_tracked_until_normal_gc() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store.get_by_name("audit-deleted-root").await.unwrap();
        core.append(b"value").await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();
        let key = core.key().await.unwrap();

        store
            .inner
            .storage
            .test_delete_tree_node(discovery_key, 0)
            .unwrap();
        let rows = store
            .audit(CorestoreAuditOptions {
                tree: true,
                blocks: false,
                bitfield: false,
                dry_run: false,
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].audit.is_none());
        assert!(!store.inner.storage.has_core(discovery_key, false).unwrap());

        // Pinned Corestore's `_openCore` resumes a keyed live CoreTracker entry
        // before consulting storage, even after audit physically deleted it.
        let keyed = store
            .get(CorestoreGetOptions {
                key: Some(key),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(keyed.discovery_key().await.unwrap(), discovery_key);

        // Discovery-key gets are different in Corestore 7.12.2: their preload
        // path checks HypercoreStorage.hasCore() before `_openCore`, so deletion
        // remains observable through that selector while the live keyed family exists.
        assert!(
            store
                .get(CorestoreGetOptions {
                    discovery_key: Some(discovery_key),
                    create_if_missing: false,
                    ..CorestoreGetOptions::default()
                })
                .await
                .is_err()
        );

        keyed.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn suspend_resume_is_shared_across_corestore_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store.session().unwrap();

        child.suspend().await.unwrap();
        assert!(child.is_suspended());
        assert!(store.is_suspended());

        store.resume().await.unwrap();
        assert!(!child.is_suspended());
        assert!(!store.is_suspended());

        child.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn closed_child_retains_storage_surface_while_root_is_live() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store.session().unwrap();
        let core = store.get_by_name("retained-storage").await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();
        let primary_key = store.primary_key().unwrap();
        let expected_pair = store.create_key_pair("retained-storage").unwrap();

        child.close().await.unwrap();

        assert_eq!(child.primary_key().unwrap(), primary_key);
        assert!(child.list().unwrap().contains(&discovery_key));
        assert!(child.get_auth(discovery_key).unwrap().is_some());
        assert_eq!(
            child
                .create_key_pair("retained-storage")
                .unwrap()
                .public,
            expected_pair.public
        );

        child.suspend().await.unwrap();
        assert!(store.is_suspended());
        child.resume().await.unwrap();
        assert!(!store.is_suspended());

        store.close().await.unwrap();
        assert!(matches!(
            child.list(),
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert_eq!(child.primary_key().unwrap(), primary_key);
        assert_eq!(store.primary_key().unwrap(), primary_key);
        assert_eq!(
            child
                .create_key_pair("retained-storage")
                .unwrap()
                .public,
            expected_pair.public
        );
        assert_eq!(
            store
                .create_key_pair("retained-storage")
                .unwrap()
                .public,
            expected_pair.public
        );
    }

    #[tokio::test]
    async fn closed_child_audit_and_staticify_still_require_open_store() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store.session().unwrap();
        let source = store.get_by_name("closed-helper-source").await.unwrap();
        source.append(b"one").await.unwrap();

        child.close().await.unwrap();

        // Corestore 7.12.2 does not call `_maybeClosed()` directly from audit(),
        // but auditStore() opens each migrated core through store.get(), so a
        // closed child still rejects the operation. staticify() likewise reaches
        // the store-open path before creating its static core. This intentionally
        // differs from the raw storage helpers covered above.
        assert!(matches!(
            child.audit(CorestoreAuditOptions::default()).await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert!(matches!(
            child
                .staticify(&source, CorestoreGetOptions::default())
                .await,
            Err(HypercoreError::SessionClosed { .. })
        ));

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn corestore_session_close_closes_hypercore_descendants_even_with_ongc_override() {
        let directory = tempfile::tempdir().unwrap();
        let root = Corestore::open(directory.path()).unwrap();
        let child = root.session().unwrap();
        let core = child.get_by_name("tracked-descendants").await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();

        assert_eq!(
            root.inner
                .core_session_counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&discovery_key)
                .copied(),
            Some(1)
        );

        let ongc_calls = Arc::new(AtomicU64::new(0));
        let ongc_calls_for_hook = Arc::clone(&ongc_calls);
        let descendant = core
            .session(SessionOptions {
                ongc: Some(crate::replication::SessionGcHook::new(move || {
                    ongc_calls_for_hook.fetch_add(1, Ordering::AcqRel);
                })),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        // Corestore JS shares its internal `sessions` array with Hypercore
        // descendants. The descendant therefore contributes independently to
        // the family lifetime even though it overrides the inherited `ongc`.
        assert_eq!(
            root.inner
                .core_session_counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&discovery_key)
                .copied(),
            Some(2)
        );
        assert_eq!(
            child
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .handles
                .len(),
            2
        );

        child.close().await.unwrap();

        assert!(core.closed());
        assert!(descendant.closed());
        assert_eq!(ongc_calls.load(Ordering::Acquire), 1);
        assert!(
            !root
                .inner
                .core_session_counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&discovery_key)
        );
        assert!(
            child
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .handles
                .is_empty()
        );

        // Closing the child store must not close the shared physical root.
        let reopened = root.get_by_name("tracked-descendants").await.unwrap();
        assert!(!reopened.closed());
        reopened.close().await.unwrap();
        root.close().await.unwrap();
    }

    #[tokio::test]
    async fn closing_descendant_does_not_mark_live_parent_idle() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let parent = store.get_by_name("descendant-count").await.unwrap();
        let discovery_key = parent.discovery_key().await.unwrap();
        let descendant = parent.session(SessionOptions::default()).await.unwrap();

        assert_eq!(
            store
                .inner
                .core_session_counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&discovery_key)
                .copied(),
            Some(2)
        );
        descendant.close().await.unwrap();
        assert_eq!(
            store
                .inner
                .core_session_counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&discovery_key)
                .copied(),
            Some(1)
        );
        assert!(
            !store
                .inner
                .gc_candidates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&discovery_key)
        );
        assert!(!parent.closed());

        parent.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn watch_only_observes_new_underlying_cores_and_unwatch_stops_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let seen = Arc::new(StdMutex::new(Vec::<SharedCore>::new()));
        let seen_for_hook = Arc::clone(&seen);
        let mut watcher = store
            .watch(CorestoreWatchHook::new(move |core| {
                seen_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(core);
            }))
            .unwrap();

        let first = store.get_by_name("first").await.unwrap();
        let _same = store.get_by_name("first").await.unwrap();
        assert_eq!(
            seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1
        );
        let watched_first = seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())[0]
            .clone();
        assert_eq!(
            watched_first.discovery_key().await.unwrap(),
            first.discovery_key().await.unwrap()
        );

        let _second = store.get_by_name("second").await.unwrap();
        assert_eq!(
            seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            2
        );

        store.unwatch(&mut watcher);
        let _third = store.get_by_name("third").await.unwrap();
        assert_eq!(
            seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            2
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_watch_callback_is_idempotent_per_corestore_session() {
        let directory = tempfile::tempdir().unwrap();
        let root = Corestore::open(directory.path()).unwrap();
        let child = root.session().unwrap();
        let seen = Arc::new(StdMutex::new(0usize));
        let seen_for_hook = Arc::clone(&seen);
        let hook = CorestoreWatchHook::new(move |_| {
            *seen_for_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        });

        let first = root.watch(hook.clone()).unwrap();
        let duplicate = root.watch(hook.clone()).unwrap();
        let child_watch = child.watch(hook).unwrap();

        let _core = root.get_by_name("watch-set-dedup").await.unwrap();
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            2,
            "one callback per Corestore session, not per duplicate registration"
        );

        // Dropping either duplicate handle is equivalent to JS unwatch(fn): the
        // single Set entry for this Corestore instance disappears.
        drop(duplicate);
        let _next = root.get_by_name("watch-set-after-unwatch").await.unwrap();
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            3,
            "only the child Corestore registration should remain"
        );

        drop(first);
        drop(child_watch);
        child.close().await.unwrap();
        root.close().await.unwrap();
    }

    #[tokio::test]
    async fn closing_corestore_session_removes_its_watchers() {
        let directory = tempfile::tempdir().unwrap();
        let root = Corestore::open(directory.path()).unwrap();
        let child = root.session().unwrap();
        let seen = Arc::new(StdMutex::new(0usize));
        let seen_for_hook = Arc::clone(&seen);
        let _watcher = child
            .watch(CorestoreWatchHook::new(move |_| {
                *seen_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
            }))
            .unwrap();

        let _first = root.get_by_name("first").await.unwrap();
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1
        );
        child.close().await.unwrap();
        let _second = root.get_by_name("second").await.unwrap();
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1
        );
        root.close().await.unwrap();
    }

    #[tokio::test]
    async fn closed_child_can_register_watch_again_and_observe_root_opens() {
        let directory = tempfile::tempdir().unwrap();
        let root = Corestore::open(directory.path()).unwrap();
        let child = root.session().unwrap();
        child.close().await.unwrap();

        let seen = Arc::new(StdMutex::new(0usize));
        let seen_for_hook = Arc::clone(&seen);
        let mut watcher = child
            .watch(CorestoreWatchHook::new(move |_| {
                *seen_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
            }))
            .unwrap();

        let _core = root.get_by_name("post-close-watch").await.unwrap();
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1
        );

        child.unwatch(&mut watcher);
        let _next = root.get_by_name("post-close-watch-unwatched").await.unwrap();
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1
        );
        root.close().await.unwrap();
    }

    #[tokio::test]
    async fn hidden_corestore_root_does_not_count_as_replication_activity() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();

        let first = store.get_by_name("activity").await.unwrap();
        assert!(first.active());
        assert_eq!(first.active_sessions(), 1);

        let inactive = store
            .get(CorestoreGetOptions {
                name: Some("inactive".into()),
                active: Some(false),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert!(!inactive.active());
        assert_eq!(inactive.active_sessions(), 0);

        let explicit_active = store
            .get(CorestoreGetOptions {
                name: Some("explicit-active".into()),
                active: Some(true),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert!(explicit_active.active());
        assert_eq!(explicit_active.active_sessions(), 1);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_opens_only_downloading_cores() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let active = store.get_by_name("mux-active").await.unwrap();
        let second_active = store.get_by_name("mux-active-two").await.unwrap();
        let inactive = store
            .get(CorestoreGetOptions {
                name: Some("mux-inactive".into()),
                active: Some(false),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let active_discovery = active.discovery_key().await.unwrap();
        let second_active_discovery = second_active.discovery_key().await.unwrap();
        let inactive_discovery = inactive.discovery_key().await.unwrap();

        let mut mux = store.create_protocol_mux(true, [0x71; 64]).unwrap();
        let packets = mux.drain().await.unwrap();
        let opens = packets
            .iter()
            .flat_map(|packet| Frame::decode(packet).unwrap())
            .filter_map(|frame| match frame {
                Frame::Open { channel_id, id, .. } => Some((channel_id, id.unwrap())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(opens.len(), 2);
        let ids = opens.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
        assert_eq!(ids, HashSet::from([1, 2]));
        let discoveries = opens
            .iter()
            .map(|(_, id)| <[u8; 32]>::try_from(id.as_slice()).unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(
            discoveries,
            HashSet::from([active_discovery, second_active_discovery])
        );
        assert!(!discoveries.contains(&inactive_discovery));
        assert_eq!(mux.channel_count(), 2);

        mux.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_initial_scan_snapshots_stream_owner_activity_at_creation() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let _active_core = store.get_by_name("mux-initial-active-snapshot").await.unwrap();

        let mut enabled_at_creation = store
            .create_protocol_mux(true, [0x77; 64])
            .unwrap();
        store.set_active(false);
        assert!(enabled_at_creation
            .drain()
            .await
            .unwrap()
            .iter()
            .flat_map(|packet| Frame::decode(packet).unwrap())
            .any(|frame| matches!(frame, Frame::Open { .. })));

        let mut disabled_at_creation = store
            .create_protocol_mux(true, [0x78; 64])
            .unwrap();
        store.set_active(true);
        assert!(
            disabled_at_creation.drain().await.unwrap().is_empty(),
            "changing Corestore.active after replicate() construction must not rerun the pinned initial scan"
        );

        enabled_at_creation.close().await.unwrap();
        disabled_at_creation.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_late_attachment_uses_first_corestore_opener_activity() {
        let directory = tempfile::tempdir().unwrap();
        let first_opener = Corestore::open_with_options(
            directory.path(),
            CorestoreOptions {
                active: false,
                ..CorestoreOptions::default()
            },
        )
        .unwrap();
        let inactive = first_opener
            .get(CorestoreGetOptions {
                name: Some("first-opener-inactive".into()),
                active: Some(false),
                not_downloading_linger_ms: Some(0),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let active_stream_owner = first_opener.session().unwrap();
        let mut mux = active_stream_owner
            .create_protocol_mux(true, [0x75; 64])
            .unwrap();
        assert!(mux.drain().await.unwrap().is_empty());

        let later_active = active_stream_owner
            .get(CorestoreGetOptions {
                name: Some("first-opener-inactive".into()),
                active: Some(true),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert!(later_active.replication_stats().await.downloading);
        assert!(
            mux.drain().await.unwrap().is_empty(),
            "pinned Corestore binds Core.ondownloading to the inactive first opener, not the active stream owner"
        );
        assert_eq!(mux.channel_count(), 0);

        later_active.close().await.unwrap();
        inactive.close().await.unwrap();
        mux.close().await.unwrap();
        first_opener.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_late_attachment_reaches_inactive_stream_from_active_first_opener() {
        let directory = tempfile::tempdir().unwrap();
        let first_opener = Corestore::open(directory.path()).unwrap();
        let inactive = first_opener
            .get(CorestoreGetOptions {
                name: Some("first-opener-active".into()),
                active: Some(false),
                not_downloading_linger_ms: Some(0),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let inactive_stream_owner = first_opener
            .session_with_options(CorestoreSessionOptions {
                active: Some(false),
                ..CorestoreSessionOptions::default()
            })
            .unwrap();
        let mut mux = inactive_stream_owner
            .create_protocol_mux(true, [0x76; 64])
            .unwrap();
        assert!(mux.drain().await.unwrap().is_empty());

        let later_active = first_opener
            .get(CorestoreGetOptions {
                name: Some("first-opener-active".into()),
                active: Some(true),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        // JS attaches synchronously when downloading turns on. Turning it back off
        // before the caller drains transport packets must not undo that attachment.
        later_active.close().await.unwrap();
        let packets = mux.drain().await.unwrap();
        assert!(packets.iter().flat_map(|packet| Frame::decode(packet).unwrap()).any(
            |frame| matches!(frame, Frame::Open { .. })
        ));
        assert_eq!(mux.channel_count(), 1);

        inactive.close().await.unwrap();
        mux.close().await.unwrap();
        first_opener.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_rejects_unknown_discovery_keys() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let mut mux = store.create_protocol_mux(true, [0x72; 64]).unwrap();
        let handshake = crate::messages::WireHandshake {
            seeks: true,
            capability: [0; 32],
        };
        let remote_open = Frame::open(41, "hypercore/alpha", Some(&[0x99; 32]), &handshake)
            .unwrap();

        assert!(mux.receive(&remote_open).await.unwrap().is_empty());
        let packets = mux.drain().await.unwrap();
        assert!(packets.iter().flat_map(|packet| Frame::decode(packet).unwrap()).any(
            |frame| matches!(frame, Frame::Reject { channel_id: 41 })
        ));
        assert_eq!(mux.channel_count(), 0);

        mux.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_owned_by_closed_child_ignores_new_remote_discovery_opens() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store
            .get(CorestoreGetOptions {
                name: Some("mux-child-close".into()),
                active: Some(false),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let key = core.key().await.unwrap();
        let discovery = core.discovery_key().await.unwrap();
        core.close().await.unwrap();
        wait_for_root_eviction(&store, discovery).await;

        let child = store.session().unwrap();
        let handshake_hash = [0x74; 64];
        let mut mux = child.create_protocol_mux(true, handshake_hash).unwrap();
        child.close().await.unwrap();

        let remote_handshake = crate::messages::WireHandshake {
            seeks: true,
            capability: crate::replicate_capability(false, &key, &handshake_hash),
        };
        let remote_open = Frame::open(23, "hypercore/alpha", Some(&discovery), &remote_handshake)
            .unwrap();

        assert!(mux.receive(&remote_open).await.unwrap().is_empty());
        assert_eq!(mux.channel_count(), 0);
        assert!(mux.drain().await.unwrap().is_empty());
        assert!(
            !store
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .contains_key(&discovery)
        );

        mux.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn aggregate_mux_remote_open_reopens_stored_core_without_session_activity() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store
            .get(CorestoreGetOptions {
                name: Some("mux-reopen".into()),
                active: Some(false),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let key = core.key().await.unwrap();
        let discovery = core.discovery_key().await.unwrap();
        core.close().await.unwrap();
        wait_for_root_eviction(&store, discovery).await;
        assert!(
            !store
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .contains_key(&discovery)
        );

        let handshake_hash = [0x73; 64];
        let remote_handshake = crate::messages::WireHandshake {
            seeks: true,
            capability: crate::replicate_capability(false, &key, &handshake_hash),
        };
        let remote_open = Frame::open(19, "hypercore/alpha", Some(&discovery), &remote_handshake)
            .unwrap();
        let mut mux = store.create_protocol_mux(true, handshake_hash).unwrap();

        assert!(mux.receive(&remote_open).await.unwrap().is_empty());
        assert_eq!(mux.channel_count(), 1);
        let packets = mux.drain().await.unwrap();
        assert!(packets.iter().flat_map(|packet| Frame::decode(packet).unwrap()).any(
            |frame| matches!(
                frame,
                Frame::Open { channel_id: 1, id: Some(id), .. } if id.as_slice() == discovery.as_slice()
            )
        ));
        let reopened = store
            .inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .get(&discovery)
            .cloned()
            .unwrap();
        assert_eq!(reopened.active_sessions(), 0);

        mux.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn resource_gc_reuses_core_inside_grace_window() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let seen = Arc::new(StdMutex::new(0usize));
        let seen_for_hook = Arc::clone(&seen);
        let _watcher = store
            .watch(CorestoreWatchHook::new(move |_| {
                *seen_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
            }))
            .unwrap();

        let first = store.get_by_name("gc-reuse").await.unwrap();
        let first_discovery = first.discovery_key().await.unwrap();
        first.close().await.unwrap();

        let reopened = store.get_by_name("gc-reuse").await.unwrap();
        assert_eq!(reopened.discovery_key().await.unwrap(), first_discovery);
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1
        );
        assert_eq!(store.collect_garbage().await.unwrap(), 0);
        futures_timer::Delay::new(Duration::from_millis(35)).await;
        assert!(!reopened.closed(), "reopening inside the grace window must cancel GC");
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1
        );
        reopened.close().await.unwrap();
        wait_for_root_eviction(&store, first_discovery).await;
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn resource_gc_evicts_idle_core_automatically_after_grace_window() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let seen = Arc::new(StdMutex::new(0usize));
        let seen_for_hook = Arc::clone(&seen);
        let _watcher = store
            .watch(CorestoreWatchHook::new(move |_| {
                *seen_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
            }))
            .unwrap();

        let first = store.get_by_name("gc-evict").await.unwrap();
        let discovery = first.discovery_key().await.unwrap();
        first.close().await.unwrap();
        wait_for_root_eviction(&store, discovery).await;

        assert!(
            !store
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .contains_key(&discovery)
        );

        let reopened = store.get_by_name("gc-evict").await.unwrap();
        assert_eq!(reopened.discovery_key().await.unwrap(), discovery);
        assert_eq!(
            *seen.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            2
        );
        reopened.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn resource_gc_closes_weak_sessions_created_from_watched_core() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let watched = Arc::new(StdMutex::new(None::<SharedCore>));
        let watched_for_hook = Arc::clone(&watched);
        let _watcher = store
            .watch(CorestoreWatchHook::new(move |core| {
                *watched_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(core);
            }))
            .unwrap();

        let direct = store.get_by_name("gc-weak-watch").await.unwrap();
        let watched_root = watched
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap();
        let weak = watched_root
            .session(SessionOptions {
                weak: Some(true),
                active: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(weak.weak());
        assert!(!weak.closed());
        let discovery = direct.discovery_key().await.unwrap();

        direct.close().await.unwrap();
        wait_for_root_eviction(&store, discovery).await;
        assert!(watched_root.closed());
        assert!(weak.closed(), "weak watcher session must close with CoreTracker GC");

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn resource_gc_respects_strong_sessions_created_from_watched_core() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let watched = Arc::new(StdMutex::new(None::<SharedCore>));
        let watched_for_hook = Arc::clone(&watched);
        let _watcher = store
            .watch(CorestoreWatchHook::new(move |core| {
                *watched_for_hook
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(core);
            }))
            .unwrap();

        let direct = store.get_by_name("gc-strong-watch").await.unwrap();
        let watched_root = watched
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap();
        let external = watched_root
            .session(SessionOptions {
                weak: Some(false),
                active: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let discovery = direct.discovery_key().await.unwrap();

        direct.close().await.unwrap();
        futures_timer::Delay::new(Duration::from_millis(35)).await;
        assert_eq!(store.collect_garbage().await.unwrap(), 0);
        assert!(!external.closed());
        assert!(!watched_root.closed());

        external.close().await.unwrap();
        wait_for_root_eviction(&store, discovery).await;
        assert!(watched_root.closed());

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn notify_group_and_group_active_receive_authenticated_head_updates() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let group = [0x61; 32];
        let mut grouped = store.notify_group(group);
        let mut active = store.subscribe_group_active().unwrap();
        let core = store
            .get(CorestoreGetOptions {
                name: Some("grouped".into()),
                group: Some(group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let key = core.key().await.unwrap();

        core.append(b"hello").await.unwrap();
        let update = grouped.recv().await.unwrap();
        assert_eq!(
            update,
            CorestoreGroupUpdate {
                key,
                length: 1,
                fork: 0,
            }
        );
        assert_eq!(
            active.recv().await.unwrap(),
            CorestoreGroupActive {
                topic: group,
                update,
            }
        );

        grouped.close();
        assert!(
            !store
                .inner
                .group_notifiers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&group)
        );
        store.close().await.unwrap();
        drop(active);
    }

    #[tokio::test]
    async fn notify_group_handle_is_not_destroyed_by_corestore_close() {
        use futures::FutureExt;

        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let mut handle = store.notify_group([0x72; 32]);

        store.close().await.unwrap();
        assert!(handle.recv().now_or_never().is_none());

        handle.close();
        assert_eq!(handle.recv().await, None);
    }

    #[tokio::test]
    async fn notify_group_handle_keeps_store_storage_alive() {
        let directory = tempfile::tempdir().unwrap();
        let group = [0x76; 32];
        let (handle, key) = {
            let store = Corestore::open(directory.path()).unwrap();
            let core = store
                .get(CorestoreGetOptions {
                    name: Some("notify-retains-store".into()),
                    group: Some(group),
                    ..CorestoreGetOptions::default()
                })
                .await
                .unwrap();
            core.append(b"retained").await.unwrap();
            let key = core.key().await.unwrap();
            drop(core);
            (store.notify_group(group), key)
        };

        assert_eq!(handle.updates().unwrap(), vec![key]);
    }

    #[tokio::test]
    async fn group_active_is_owned_by_first_corestore_opener_while_notify_handles_are_shared() {
        use futures::FutureExt;

        let directory = tempfile::tempdir().unwrap();
        let root_store = Corestore::open(directory.path()).unwrap();
        let child_store = root_store.session().unwrap();
        let root_group = [0x73; 32];
        let child_group = [0x74; 32];

        let mut root_active = root_store.subscribe_group_active().unwrap();
        let mut child_active = child_store.subscribe_group_active().unwrap();
        let mut child_notify_root_group = child_store.notify_group(root_group);

        // The root Corestore instance is the first opener of this underlying Core,
        // so only its generic group-active listeners receive the head update.
        let root_core = root_store
            .get(CorestoreGetOptions {
                name: Some("group-owner-root".into()),
                group: Some(root_group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        root_core.append(b"root").await.unwrap();
        assert_eq!(root_active.recv().await.unwrap().topic, root_group);
        assert!(child_active.recv().now_or_never().is_none());
        assert_eq!(child_notify_root_group.recv().await.unwrap().key, root_core.key().await.unwrap());

        let mut root_notify_child_group = root_store.notify_group(child_group);
        let child_core = child_store
            .get(CorestoreGetOptions {
                name: Some("group-owner-child".into()),
                group: Some(child_group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        child_core.append(b"child").await.unwrap();
        assert_eq!(child_active.recv().await.unwrap().topic, child_group);
        assert!(root_active.recv().now_or_never().is_none());
        assert_eq!(root_notify_child_group.recv().await.unwrap().key, child_core.key().await.unwrap());

        root_store.close().await.unwrap();
    }

    #[tokio::test]
    async fn closed_first_opener_can_subscribe_to_later_group_active_events() {
        let directory = tempfile::tempdir().unwrap();
        let root = Corestore::open(directory.path()).unwrap();
        let child = root.session().unwrap();
        let group = [0x75; 32];

        let child_core = child
            .get(CorestoreGetOptions {
                name: Some("closed-group-owner".into()),
                group: Some(group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let root_core = root.get_by_name("closed-group-owner").await.unwrap();
        let key = root_core.key().await.unwrap();
        let mut before_close = child.subscribe_group_active().unwrap();
        child.close().await.unwrap();
        assert!(child_core.closed());

        let mut after_close = child.subscribe_group_active().unwrap();
        root_core.append(b"after-child-close").await.unwrap();
        let expected = CorestoreGroupActive {
            topic: group,
            update: CorestoreGroupUpdate {
                key,
                length: 1,
                fork: 0,
            },
        };
        assert_eq!(before_close.recv().await.unwrap(), expected);
        assert_eq!(after_close.recv().await.unwrap(), expected);

        root.close().await.unwrap();
    }

    #[tokio::test]
    async fn group_updates_advance_only_with_authenticated_tree_heads() {
        let directory = tempfile::tempdir().unwrap();
        let group = [0x63; 32];
        let store = Corestore::open(directory.path()).unwrap();
        let a = store.get_by_name("group-tree-only-a").await.unwrap();
        let a_key = a.key().await.unwrap();
        let a_discovery = a.discovery_key().await.unwrap();

        a.append(b"before-group").await.unwrap();
        let before_group = store
            .inner
            .storage
            .get_info(a_discovery)
            .unwrap()
            .unwrap()
            .head
            .unwrap()
            .timestamp;
        assert_ne!(before_group, 0);

        let mut live = store.notify_group(group);
        let mut active = store.subscribe_group_active().unwrap();
        a.set_group(group).await.unwrap();
        assert!(live.updates().unwrap().is_empty());
        assert_eq!(
            store
                .inner
                .storage
                .get_info(a_discovery)
                .unwrap()
                .unwrap()
                .head
                .unwrap()
                .timestamp,
            before_group,
            "setGroup persists membership without advancing the authenticated tree timestamp"
        );

        a.append(b"after-group").await.unwrap();
        let update = live.recv().await.unwrap();
        assert_eq!(update.key, a_key);
        assert_eq!(update.length, 2);
        assert_eq!(update.fork, 0);
        assert_eq!(active.recv().await.unwrap().update, update);
        assert_eq!(live.updates().unwrap(), vec![a_key]);

        futures_timer::Delay::new(Duration::from_millis(3)).await;
        let b = store
            .get(CorestoreGetOptions {
                name: Some("group-tree-only-b".into()),
                group: Some(group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let b_key = b.key().await.unwrap();
        b.append(b"b0").await.unwrap();
        assert_eq!(live.updates().unwrap(), vec![b_key, a_key]);

        let before_metadata = store
            .inner
            .storage
            .get_info(a_discovery)
            .unwrap()
            .unwrap()
            .head
            .unwrap()
            .timestamp;
        futures_timer::Delay::new(Duration::from_millis(3)).await;
        a.set_user_data("metadata-only", Some(vec![1, 2, 3]))
            .await
            .unwrap();
        assert_eq!(
            store
                .inner
                .storage
                .get_info(a_discovery)
                .unwrap()
                .unwrap()
                .head
                .unwrap()
                .timestamp,
            before_metadata,
            "user-data persistence must not advance the authenticated tree timestamp"
        );
        assert_eq!(
            live.updates().unwrap(),
            vec![b_key, a_key],
            "metadata-only writes must not reorder persistent group head history"
        );

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn notify_group_updates_enumerates_persisted_latest_members() {
        let directory = tempfile::tempdir().unwrap();
        let group = [0x62; 32];
        let store = Corestore::open(directory.path()).unwrap();

        let a = store
            .get(CorestoreGetOptions {
                name: Some("group-history-a".into()),
                group: Some(group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let a_key = a.key().await.unwrap();
        a.append(b"a0").await.unwrap();
        futures_timer::Delay::new(Duration::from_millis(3)).await;

        let b = store
            .get(CorestoreGetOptions {
                name: Some("group-history-b".into()),
                group: Some(group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        let b_key = b.key().await.unwrap();
        b.append(b"b0").await.unwrap();

        let handle = store.notify_group(group);
        assert_eq!(handle.updates().unwrap(), vec![b_key, a_key]);
        assert_eq!(
            handle
                .updates_with_options(CorestoreGroupUpdatesOptions {
                    since: 0,
                    reverse: false,
                })
                .unwrap(),
            vec![a_key, b_key]
        );
        assert!(
            handle
                .updates_with_options(CorestoreGroupUpdatesOptions {
                    since: u64::MAX,
                    reverse: true,
                })
                .unwrap()
                .is_empty()
        );

        // The durable group index stores one latest row per core. Updating A
        // replaces its old timestamped row and moves it to the front of the
        // default reverse-ordered view.
        futures_timer::Delay::new(Duration::from_millis(3)).await;
        a.append(b"a1").await.unwrap();
        assert_eq!(handle.updates().unwrap(), vec![a_key, b_key]);

        store.close().await.unwrap();

        let reopened = Corestore::open(directory.path()).unwrap();
        let persisted = reopened.notify_group(group);
        assert_eq!(persisted.updates().unwrap(), vec![a_key, b_key]);
        assert!(
            reopened
                .notify_group([0x99; 32])
                .updates()
                .unwrap()
                .is_empty()
        );
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn tracked_core_group_resume_ignores_conflicts_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let first_group = [0x71; 32];
        let conflicting_group = [0x72; 32];

        // A group supplied after the underlying Core is already tracked should
        // attach when the Core has no group yet.
        let ungrouped = store.get_by_name("group-resume").await.unwrap();
        assert_eq!(ungrouped.group().await.unwrap(), None);
        let grouped = store
            .get(CorestoreGetOptions {
                name: Some("group-resume".into()),
                group: Some(first_group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(grouped.group().await.unwrap(), Some(first_group));

        // Pinned CoreTracker.resume() runs resumeGroup(...).catch(noop). A
        // conflicting later request therefore keeps the existing membership
        // and still returns a usable Hypercore session.
        let conflicting = store
            .get(CorestoreGetOptions {
                name: Some("group-resume".into()),
                group: Some(conflicting_group),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(conflicting.group().await.unwrap(), Some(first_group));
        conflicting.append(b"still-open").await.unwrap();
        assert_eq!(ungrouped.group().await.unwrap(), Some(first_group));

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn empty_string_name_is_falsy_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();

        let error = store
            .get(CorestoreGetOptions {
                name: Some(String::new()),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));

        let secret = crate::generate_signing_key();
        let key_pair = PartialKeypair {
            public: secret.verifying_key(),
            secret: Some(secret),
        };
        let expected_key = default_signer_manifest(key_pair.public.to_bytes())
            .key(false)
            .unwrap();
        let core = store
            .get(CorestoreGetOptions {
                name: Some(String::new()),
                key_pair: Some(key_pair),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(core.key().await.unwrap(), expected_key);

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn get_forwards_pinned_corestore_session_and_core_options() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let group = [0x31; 32];
        let core = store
            .get(CorestoreGetOptions {
                name: Some("forwarded".into()),
                encryption_key: Some([0x42; 32]),
                value_encoding: Some(Arc::new(PrefixEncoding)),
                writable: Some(true),
                wait: Some(false),
                timeout_ms: Some(17),
                active: Some(false),
                group: Some(group),
                not_downloading_linger_ms: Some(0),
                allow_fork: false,
                allow_push: true,
                inflight_range: Some((3, 9)),
                global_cache: Some(GlobalCache::new(String::from("shared-cache"))),
                ..CorestoreGetOptions::default()
            })
            .await
            .unwrap();

        assert!(!core.wait());
        assert_eq!(core.timeout(), 17);
        assert!(!core.active());
        assert_eq!(core.group().await.unwrap(), Some(group));
        assert_eq!(
            core.padding().await.unwrap(),
            crate::crypto::DefaultEncryption::PADDING as u64
        );
        assert_eq!(
            core.global_cache()
                .as_ref()
                .and_then(|cache| cache.downcast_ref::<String>())
                .map(String::as_str),
            Some("shared-cache")
        );

        core.append(b"hello").await.unwrap();
        assert_eq!(core.get(0).await.unwrap(), Some(b"hello".to_vec()));

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn get_preload_rejection_aborts_before_named_core_creation() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let error = store
            .get_with_preload(
                CorestoreGetOptions {
                    name: Some("must-not-exist".into()),
                    ..CorestoreGetOptions::default()
                },
                |_| async {
                    Err::<CorestoreGetOptions, HypercoreError>(HypercoreError::InvalidOperation {
                        context: "corestore preload rejected".into(),
                    })
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            HypercoreError::InvalidOperation { ref context }
                if context == "corestore preload rejected"
        ));
        assert!(store.list().unwrap().is_empty());
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn get_preload_can_replace_selector_before_open() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let core = store
            .get_with_preload(
                CorestoreGetOptions {
                    name: Some("before".into()),
                    ..CorestoreGetOptions::default()
                },
                |mut options| async move {
                    options.name = Some("after".into());
                    Ok(options)
                },
            )
            .await
            .unwrap();

        let expected = store.create_key_pair("after").unwrap();
        let mut expected_manifest = default_signer_manifest(expected.public.to_bytes());
        expected_manifest.version = store.manifest_version();
        assert_eq!(core.key().await.unwrap(), expected_manifest.key(false).unwrap());
        assert_eq!(store.list().unwrap().len(), 1);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn named_cores_are_stable_and_shared_across_store_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let first = store.get_by_name("main").await.unwrap();
        let first_key = first.key().await.unwrap();
        first.append(b"one").await.unwrap();

        let sibling_store = store.session().unwrap();
        let second = sibling_store.get_by_name("main").await.unwrap();
        assert_eq!(second.key().await.unwrap(), first_key);
        assert_eq!(second.length().await.unwrap(), 1);
        assert_eq!(second.get(0).await.unwrap(), Some(b"one".to_vec()));

        sibling_store.close().await.unwrap();
        assert_eq!(first.length().await.unwrap(), 1);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn namespaces_derive_distinct_named_cores_and_list_like_js() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let app = store.namespace("app").unwrap();
        let nested = app.namespace("nested").unwrap();

        let root_core = store.get_by_name("main").await.unwrap();
        let app_core = app.get_by_name("main").await.unwrap();
        let nested_core = nested.get_by_name("main").await.unwrap();
        let root_key = root_core.key().await.unwrap();
        let app_key = app_core.key().await.unwrap();
        let nested_key = nested_core.key().await.unwrap();
        assert_ne!(root_key, app_key);
        assert_ne!(app_key, nested_key);
        assert_ne!(root_key, nested_key);

        let all = store.list().unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.contains(&root_core.discovery_key().await.unwrap()));
        assert!(all.contains(&app_core.discovery_key().await.unwrap()));
        assert!(all.contains(&nested_core.discovery_key().await.unwrap()));
        assert_eq!(
            app.list_current_namespace().unwrap(),
            vec![app_core.discovery_key().await.unwrap()]
        );

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn finding_peers_remains_noop_safe_after_corestore_close() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store.session().unwrap();

        child.close().await.unwrap();
        let mut child_done = child.finding_peers().unwrap();
        assert_eq!(
            child
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding_count,
            1
        );
        child_done.done();

        store.close().await.unwrap();
        let mut root_done = store.finding_peers().unwrap();
        assert_eq!(
            store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding_count,
            1
        );
        root_done.done();
    }

    #[tokio::test]
    async fn finding_peers_is_session_scoped_and_nested_calls_share_guards() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let _root_core = store.get_by_name("root").await.unwrap();

        let mut first = store.finding_peers().unwrap();
        {
            let registry = store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(registry.finding_count, 1);
            assert_eq!(registry.finding_guards.len(), 1);
        }

        let mut second = store.finding_peers().unwrap();
        {
            let registry = store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(registry.finding_count, 2);
            assert_eq!(
                registry.finding_guards.len(),
                1,
                "nested Corestore findingPeers calls share one underlying guard per session"
            );
        }

        let _late_root_core = store.get_by_name("late-root").await.unwrap();
        {
            let registry = store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(registry.finding_count, 2);
            assert_eq!(registry.finding_guards.len(), 2);
        }

        let sibling = store.session().unwrap();
        let _sibling_core = sibling.get_by_name("sibling").await.unwrap();
        assert_eq!(
            store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding_guards
                .len(),
            2,
            "Corestore JS findingPeers is scoped to one Corestore session"
        );

        first.done();
        {
            let registry = store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(registry.finding_count, 1);
            assert_eq!(registry.finding_guards.len(), 2);
        }
        second.done();
        {
            let registry = store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(registry.finding_count, 0);
            assert!(registry.finding_guards.is_empty());
        }
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn require_existing_rejects_missing_named_and_keyed_cores() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();

        let named = store
            .get(CorestoreGetOptions {
                name: Some("missing".into()),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await;
        assert!(matches!(named, Err(HypercoreError::InvalidOperation { .. })));

        let keyed = store
            .get(CorestoreGetOptions {
                key: Some([7; 32]),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await;
        assert!(matches!(keyed, Err(HypercoreError::InvalidOperation { .. })));

        let discovery = store.get_by_discovery_key([8; 32]).await;
        assert!(matches!(
            discovery,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn root_close_invalidates_store_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store.session().unwrap();
        let core = child.get_by_name("main").await.unwrap();
        store.close().await.unwrap();

        assert!(child.closed.load(Ordering::Acquire));
        {
            let registry = child
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(registry.handles.is_empty());
            assert_eq!(registry.finding_count, 0);
            assert!(registry.finding_guards.is_empty());
        }
        assert!(matches!(
            child.get_by_name("other").await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert!(core.closed());
        assert_eq!(core.length().await.unwrap(), 0);
        assert!(matches!(
            core.append(b"closed").await,
            Err(HypercoreError::SessionClosed { .. })
        ));
    }
}
