//! Shared Hypercore sessions with Hypercore 11-style branch, snapshot, and commit semantics.

use crate::messages::{
    Proof, RequestBlock, RequestSeek, RequestUpgrade, WireData, WireHandshake, WireRequest,
};
use crate::{
    AppendOptions, AppendOutcome, GlobalCache, Hypercore, HypercoreError, Info, PartialKeypair,
    TruncateOptions, VerifiedTree,
};
use async_broadcast::{InactiveReceiver, Receiver, Sender, broadcast};
use async_lock::{Mutex, MutexGuardArc};
use async_trait::async_trait;
use compact_encoding::CompactEncoding;
use futures::{
    FutureExt, StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    future::{Either, select},
};
use futures_timer::Delay;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex as StdMutex, Weak,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use super::replicator::{RangeRef, RangeRegistry, RequestCancel, RequestRef};
use super::{
    CoreInfo, CoreMethods, CoreMethodsError, Event, PeerId, ReplicationMethods,
    ReplicationMethodsError, Replicator, ReplicatorStats,
};
use super::{peer::PeerEvent, protomux::Frame, wire::WireMessage};

#[cfg(not(target_arch = "wasm32"))]
fn read_session_u64_metadata(path: &std::path::Path) -> Option<u64> {
    use std::io::Read;

    let mut file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() != 8 {
        return None;
    }
    let mut bytes = [0u8; 8];
    file.read_exact(&mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[cfg(not(test))]
const RECOVERY_RETRY_DELAY: Duration = Duration::from_secs(5);
#[cfg(test)]
const RECOVERY_RETRY_DELAY: Duration = Duration::from_millis(1);
#[cfg(not(test))]
const RECOVERY_STABILITY_DELAY: Duration = Duration::from_millis(250);
#[cfg(test)]
const RECOVERY_STABILITY_DELAY: Duration = Duration::from_millis(1);
#[cfg(not(test))]
const RECOVERY_STABILITY_CHECKS: usize = 32;
#[cfg(test)]
const RECOVERY_STABILITY_CHECKS: usize = 2;

// Hypercore 11.35.4 stores `SessionState.RECOVERY_PEERS` process-wide. Entries
// are Noise remote public keys, not Hypercore-local peer identifiers.
static RECOVERY_PEER_PUBLIC_KEYS: StdMutex<Option<BTreeSet<[u8; 32]>>> = StdMutex::new(None);

/// Set the process-global recovery peer allow-list used by [`SharedCore::recover`].
///
/// This is the Rust equivalent of Hypercore JS `Hypercore.setRecoveryPeers(peers)`:
/// each entry is a remote Noise public key and only attached peers with a matching
/// authenticated transport key participate in the recovery stability barrier.
pub fn set_recovery_peers(peers: impl IntoIterator<Item = [u8; 32]>) {
    *RECOVERY_PEER_PUBLIC_KEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(peers.into_iter().collect());
}

/// Clear the process-global recovery peer allow-list.
pub fn clear_recovery_peers() {
    *RECOVERY_PEER_PUBLIC_KEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Compute a session tree hash directly from its current storage view.
///
/// This mirrors Hypercore JS `Hypercore.treeHashFromStorage(session, length)`.
pub async fn tree_hash_from_storage(
    session: &SharedCore,
    length: Option<u64>,
) -> Result<[u8; 32], HypercoreError> {
    session.tree_hash_from_storage(length).await
}

fn recovery_peer_public_keys() -> Option<BTreeSet<[u8; 32]>> {
    RECOVERY_PEER_PUBLIC_KEYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[cfg(all(test, feature = "corestore", not(target_arch = "wasm32")))]
static CORESTORE_ATOM_TEST_PAUSE: AtomicBool = AtomicBool::new(false);
#[cfg(all(test, feature = "corestore", not(target_arch = "wasm32")))]
static CORESTORE_ATOM_TEST_STAGED: AtomicBool = AtomicBool::new(false);

/// Options used to create a Hypercore session.
#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    /// Session-local signing key pair. It does not mutate the underlying core key pair.
    pub key_pair: Option<PartialKeypair>,
    /// Persistent group to install on the shared Core while opening this session.
    /// Hypercore 11.35.4 applies this before resolving the session key pair and
    /// ignores it when the Core is already grouped.
    pub group: Option<[u8; 32]>,
    /// Explicit writable policy. `None` inherits the parent session policy.
    pub writable: Option<bool>,
    /// Missing-data wait policy. `None` inherits the parent session policy.
    pub wait: Option<bool>,
    /// Missing-data timeout in milliseconds. `None` inherits the parent session timeout.
    pub timeout_ms: Option<u64>,
    /// Weak sessions do not keep the shared core alive.
    pub weak: Option<bool>,
    /// Replication activity state. By default strong sessions are active and
    /// weak sessions are inactive, matching Hypercore JS session creation.
    pub active: Option<bool>,
    /// Put the shared replicator into push-only mode. Like Hypercore JS, this
    /// is a core-wide one-way session side effect: one session that opts in
    /// suppresses normal outbound request selection for every session.
    pub push_only: bool,
    /// Freeze this handle's public snapshot head. Without `name`/`atom` this
    /// selects an isolated storage snapshot; named/atomic snapshots keep their
    /// underlying SessionState live like Hypercore JS.
    pub snapshot: bool,
    /// Create or reopen a persistent named branch.
    pub name: Option<String>,
    /// Replace an existing named branch with a fresh copy of the parent state.
    pub overwrite: bool,
    /// Create an isolated atomic branch. Kept for backwards compatibility;
    /// use [`SessionOptions::atom`] when the branch should participate in a reusable transaction.
    pub atomic: bool,
    /// Shared transaction whose writes become visible when [`SharedAtom::flush`] is called.
    pub atom: Option<SharedAtom>,
    /// Local user-data entries to write while opening this session, matching
    /// Hypercore JS `session({ userData })`.
    pub user_data: Vec<(String, Vec<u8>)>,
    /// Authentication manifest to install on the shared Core while opening this
    /// session, matching Hypercore JS `session({ manifest })`. The manifest is
    /// ignored when shared authentication is already present.
    pub manifest: Option<crate::Manifest>,
    /// Checkout length for a named or atomic branch.
    pub checkout: Option<u64>,
    /// Callback invoked when this session is removed, matching inherited JS `ongc`.
    /// `None` inherits the parent callback.
    pub ongc: Option<SessionGcHook>,
    /// Callback invoked once when a block read starts, before storage lookup.
    pub onseq: Option<SessionHook>,
    /// Callback invoked immediately before a missing block is attached to the
    /// Replicator scheduler.
    pub onwait: Option<SessionHook>,
    /// Session-local value codec. This is the Rust byte-oriented equivalent of
    /// Hypercore JS's `valueEncoding`: appends encode before encryption/hash,
    /// reads decode after authentication/decryption/padding removal.
    pub value_encoding: Option<Arc<dyn ValueEncoding>>,
    /// Optional whole-batch encoder. When present this takes precedence over
    /// `value_encoding` for append batches, matching JS `encodeBatch`.
    pub encode_batch: Option<Arc<dyn BatchEncoding>>,
    /// Session-constructor custom encryption provider, matching `opts.encryption`.
    /// Pinned Hypercore gives an already-encrypted parent precedence over this option.
    pub encryption: Option<Arc<dyn EncryptionProvider>>,
    /// Legacy session-constructor encryption key, matching `opts.encryptionKey`.
    /// When both this and `encryption` are supplied, the legacy key wins like JS.
    pub encryption_key: Option<[u8; 32]>,
    /// Interpret `encryption_key` as an already-derived block key, matching
    /// Hypercore's legacy `isBlockKey` option.
    pub is_block_key: bool,
}

/// Group of active remote request leases owned by one caller/session operation.
#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    requests: Arc<StdMutex<Vec<RequestCancel>>>,
    destroyed: Arc<AtomicBool>,
}

impl RequestContext {
    /// Create an empty request context.
    pub fn new() -> Self {
        Self::default()
    }

    fn track(&self, request: &RequestRef) -> Result<(), HypercoreError> {
        self.track_cancel(request.canceller())
    }

    fn track_range(&self, range: &RangeRef) -> Result<(), HypercoreError> {
        self.track_cancel(range.canceller())
    }

    fn track_cancel(&self, request: RequestCancel) -> Result<(), HypercoreError> {
        if self.destroyed.load(Ordering::Acquire) {
            request.cancel();
            return Err(HypercoreError::RequestCancelled);
        }
        let mut requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        requests.retain(RequestCancel::active);
        requests.push(request);
        Ok(())
    }

    /// Detach every active waiter created with this context.
    pub fn clear(&self) {
        let mut requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for request in requests.iter() {
            request.cancel();
        }
        requests.clear();
    }

    /// Permanently cancel this request context. Hypercore JS represents a
    /// destroyed active-request array with a sentinel and rejects later use.
    pub fn destroy(&self) {
        self.destroyed.store(true, Ordering::Release);
        self.clear();
    }

    /// Whether this context was permanently destroyed.
    pub fn destroyed(&self) -> bool {
        self.destroyed.load(Ordering::Acquire)
    }

    /// Whether no live waiter remains in this context.
    pub fn is_empty(&self) -> bool {
        let mut requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        requests.retain(RequestCancel::active);
        requests.is_empty()
    }
}

/// Per-read wait and timeout overrides.
#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    /// Override the session's missing-data wait policy.
    pub wait: Option<bool>,
    /// Override the session timeout in milliseconds. Zero disables the timeout.
    pub timeout_ms: Option<u64>,
    /// Return the exact authenticated stored block, including encryption padding.
    pub raw: bool,
    /// Override decryption. `Some(false)` returns the encoded payload after removing
    /// encryption padding, matching Hypercore JS `{ decrypt: false, raw: false }`.
    pub decrypt: Option<bool>,
    /// Request missing data even when the Replicator is configured push-only.
    pub force: bool,
    /// Optional active-request context for this read/seek.
    pub context: Option<RequestContext>,
    /// Per-read wait callback. Hypercore JS invokes this before the inherited
    /// session wait hook.
    pub onwait: Option<SessionHook>,
    /// Per-read value decoder override. `None` uses the session codec.
    pub value_encoding: Option<Arc<dyn ValueEncoding>>,
}

/// Session-local value codec.
///
/// Hypercore JS accepts any compact-encoding-compatible value. Rust's public
/// core API is byte-oriented, so the dynamic compatibility boundary is a byte
/// transform: callers can layer typed codecs on top without changing storage
/// or request semantics.
pub trait ValueEncoding: std::fmt::Debug + Send + Sync + 'static {
    /// Encode one application value before encryption and Merkle hashing.
    fn encode(&self, value: &[u8]) -> Result<Vec<u8>, HypercoreError>;
    /// Decode one authenticated/decrypted application value.
    fn decode(&self, value: &[u8]) -> Result<Vec<u8>, HypercoreError>;
}

/// Whole-batch encoder equivalent to Hypercore JS's `encodeBatch` hook.
pub trait BatchEncoding: std::fmt::Debug + Send + Sync + 'static {
    /// Encode the complete append input in one call.
    fn encode_batch(&self, values: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, HypercoreError>;
}

/// Session read/wait callback.
#[derive(Clone)]
pub struct SessionHook(Arc<dyn Fn(u64) + Send + Sync + 'static>);

impl std::fmt::Debug for SessionHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHook").finish_non_exhaustive()
    }
}

impl SessionHook {
    /// Wrap a synchronous session callback.
    pub fn new(callback: impl Fn(u64) + Send + Sync + 'static) -> Self {
        Self(Arc::new(callback))
    }

    fn call(&self, index: u64) {
        (self.0)(index);
    }
}

/// Inherited callback invoked when a session is removed from its Core family.
///
/// Hypercore JS passes the dynamic session object to `ongc`. Rust keeps the same
/// lifecycle signal as a typed zero-argument closure so callers can capture only
/// the state they actually need.
#[derive(Clone)]
pub struct SessionGcHook(Arc<dyn Fn() + Send + Sync + 'static>);

impl std::fmt::Debug for SessionGcHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionGcHook").finish_non_exhaustive()
    }
}

impl SessionGcHook {
    /// Wrap a synchronous session-removal callback.
    pub fn new(callback: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(callback))
    }

    pub(crate) fn call(&self) {
        (self.0)();
    }
}

/// Private Corestore session-registry lifecycle hooks.
///
/// Corestore JS shares one `sessions` array with Hypercore descendants. That
/// membership is independent of Hypercore's public/inherited `ongc` callback:
/// `_removeSession()` removes the session from the shared array first and only
/// then invokes `ongc`. Keep the Rust bookkeeping separate for the same reason,
/// so a descendant overriding `ongc` cannot escape its owning Corestore session
/// registry or corrupt Corestore's live-session count.
#[derive(Clone)]
struct CorestoreSessionTracker {
    on_open: Arc<dyn Fn(SharedCore) + Send + Sync + 'static>,
    on_close: Arc<dyn Fn() + Send + Sync + 'static>,
}

impl std::fmt::Debug for CorestoreSessionTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CorestoreSessionTracker")
            .finish_non_exhaustive()
    }
}

impl CorestoreSessionTracker {
    fn opened(&self, session: SharedCore) {
        (self.on_open)(session);
    }

    fn closed(&self) {
        (self.on_close)();
    }
}

type PostAppendFuture = Pin<Box<dyn Future<Output = Result<(), HypercoreError>> + Send + 'static>>;

/// Async callback run after append storage/state publication but before the
/// session's public append event, matching Hypercore JS `append({ postappend })`.
#[derive(Clone)]
pub struct PostAppendHook(Arc<dyn Fn(Vec<Vec<u8>>) -> PostAppendFuture + Send + Sync + 'static>);

impl std::fmt::Debug for PostAppendHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostAppendHook").finish_non_exhaustive()
    }
}

impl PostAppendHook {
    /// Wrap an async callback. Values are the exact encoded/encrypted block
    /// bytes passed to the storage append, copied after publication so callback
    /// mutation cannot rewrite already committed storage.
    pub fn new<F, Fut>(callback: F) -> Self
    where
        F: Fn(Vec<Vec<u8>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), HypercoreError>> + Send + 'static,
    {
        Self(Arc::new(move |values| Box::pin(callback(values))))
    }

    async fn call(&self, values: Vec<Vec<u8>>) -> Result<(), HypercoreError> {
        (self.0)(values).await
    }
}

/// Stable metadata exposed to a session-local encryption provider.
#[derive(Debug, Clone, Copy)]
pub struct EncryptionContext {
    /// Hypercore public key.
    pub key: [u8; 32],
    /// Whether the core uses compat signer-key identity.
    pub compat: bool,
}

/// Rust equivalent of Hypercore's session-local encryption provider contract.
/// Padding is synchronous; encryption/decryption may perform asynchronous work.
#[async_trait]
pub trait EncryptionProvider: std::fmt::Debug + Send + Sync + 'static {
    /// Number of stored prefix bytes reserved for this block.
    fn padding(&self, context: EncryptionContext, index: u64) -> usize;
    /// Encrypt an already padded application block in place before Merkle hashing.
    async fn encrypt(
        &self,
        index: u64,
        block: &mut [u8],
        fork: u64,
        context: EncryptionContext,
    ) -> Result<(), HypercoreError>;
    /// Decrypt an authenticated stored block in place.
    async fn decrypt(
        &self,
        index: u64,
        block: &mut [u8],
        context: EncryptionContext,
    ) -> Result<(), HypercoreError>;
}

#[derive(Clone)]
enum SessionEncryption {
    Inherit,
    Disabled,
    Builtin(Arc<StdMutex<crate::crypto::DefaultEncryption>>),
    Custom(Arc<dyn EncryptionProvider>),
}

impl std::fmt::Debug for SessionEncryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inherit => f.write_str("SessionEncryption::Inherit"),
            Self::Disabled => f.write_str("SessionEncryption::Disabled"),
            Self::Builtin(_) => f.write_str("SessionEncryption::Builtin(..)"),
            Self::Custom(_) => f.write_str("SessionEncryption::Custom(..)"),
        }
    }
}

/// Options for [`SharedCore::update`].
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    /// Allow a writable session to request a remote head update.
    pub force: bool,
    /// Override whether to wait for peers. By default this follows active `finding_peers` guards.
    pub wait: Option<bool>,
    /// Override the session timeout in milliseconds. Zero disables the timeout.
    pub timeout_ms: Option<u64>,
    /// Optional active-request context for the upgrade request.
    pub context: Option<RequestContext>,
}

/// Options for committing a named/atomic session into its default parent.
#[derive(Debug, Clone, Default)]
pub struct CommitOptions {
    /// Encoded Hypercore signature over the committed tree.
    pub signature: Option<Vec<u8>>,
    /// Signing key override used when `signature` is not supplied.
    pub key_pair: Option<PartialKeypair>,
    /// Commit only this logical prefix. Defaults to the source length.
    pub length: Option<u64>,
    /// First private tree/block index copied from the source. Defaults to the
    /// named dependency boundary, matching SessionState.flushedLength().
    pub tree_length: Option<u64>,
}

/// Options for mark-and-sweep GC.
#[derive(Debug, Clone, Copy)]
pub struct SweepOptions {
    /// Maximum clear ranges grouped by the JS facade before awaiting them.
    /// The storage engine serializes mutations, but retaining this value keeps
    /// the public option and validation surface compatible.
    pub batch_size: usize,
}

impl Default for SweepOptions {
    fn default() -> Self {
        Self { batch_size: 1000 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Default,
    Named,
    Atomic,
    Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingAtomicTreeEvent {
    truncated: bool,
    start: u64,
    appends: u64,
}

#[derive(Debug)]
struct BranchState {
    core: Arc<Mutex<Hypercore>>,
    /// True when the branch is represented by a real HypercoreStorage data
    /// pointer in the shared Corestore database rather than a seven-file copy.
    native_corestore: bool,
    /// Number of live named-session handles sharing this SessionState. Atomic
    /// branches are owned by their atom/session and leave this at zero.
    open_handles: AtomicUsize,
    /// Whether this atomized branch descends from the default SessionState.
    /// Hypercore JS treats such states as default for `signedLength()`.
    atomic_default: bool,
    base_length: AtomicU64,
    base_fork: AtomicU64,
    parent_generation: AtomicU64,
    dependency_parent: Option<Weak<Mutex<Hypercore>>>,
    pending_user_data: StdMutex<HashSet<String>>,
    pending_tree_event: StdMutex<Option<PendingAtomicTreeEvent>>,
    cleared_ranges: StdMutex<Vec<(u64, u64)>>,
    #[cfg(not(target_arch = "wasm32"))]
    metadata_path: Option<std::path::PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    fork_metadata_path: Option<std::path::PathBuf>,
}

impl BranchState {
    fn base_length(&self) -> u64 {
        self.base_length.load(Ordering::Acquire)
    }

    fn base_fork(&self) -> u64 {
        self.base_fork.load(Ordering::Acquire)
    }

    fn set_base_length(&self, length: u64) -> Result<(), HypercoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = self.metadata_path.as_ref() {
            std::fs::write(path, length.to_le_bytes())?;
        }
        self.base_length.store(length, Ordering::Release);
        Ok(())
    }

    fn set_base_fork(&self, fork: u64) -> Result<(), HypercoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = self.fork_metadata_path.as_ref() {
            std::fs::write(path, fork.to_le_bytes())?;
        }
        self.base_fork.store(fork, Ordering::Release);
        Ok(())
    }

    /// Record a dependency boundary after the destination has already committed.
    ///
    /// At this point returning an I/O error would falsely report that the commit failed
    /// even though the parent state has changed. Keep the live branch coherent and treat
    /// a failed sidecar write as a conservative persistence miss: reopening with the older
    /// boundary merely performs more authenticated overlap checks before the next commit.
    fn record_committed_base(&self, length: u64) {
        self.base_length.store(length, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = self.metadata_path.as_ref()
            && let Err(error) = std::fs::write(path, length.to_le_bytes())
        {
            tracing::warn!(
                ?error,
                ?path,
                length,
                "Could not persist committed named-session dependency"
            );
        }
    }

    fn record_committed_head(&self, length: u64, fork: u64) {
        self.record_committed_base(length);
        self.base_fork.store(fork, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = self.fork_metadata_path.as_ref()
            && let Err(error) = std::fs::write(path, fork.to_le_bytes())
        {
            tracing::warn!(
                ?error,
                ?path,
                fork,
                "Could not persist committed named-session dependency fork"
            );
        }
    }

    fn is_cleared(&self, index: u64) -> bool {
        let ranges = self
            .cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pos = ranges.partition_point(|&(start, _)| start <= index);
        pos != 0 && index < ranges[pos - 1].1
    }

    fn overlaps_clear(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return false;
        }
        let ranges = self
            .cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pos = ranges.partition_point(|&(_, range_end)| range_end <= start);
        pos < ranges.len() && ranges[pos].0 < end
    }

    fn record_clear(&self, start: u64, end: u64) -> Result<(), HypercoreError> {
        if start >= end {
            return Ok(());
        }
        let mut ranges = self
            .cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut insert = ranges.partition_point(|&(range_start, _)| range_start < start);
        let mut merged_start = start;
        let mut merged_end = end;
        if insert != 0 && ranges[insert - 1].1 >= start {
            insert -= 1;
            merged_start = merged_start.min(ranges[insert].0);
            merged_end = merged_end.max(ranges[insert].1);
        }
        let mut remove_end = insert;
        while remove_end < ranges.len() && ranges[remove_end].0 <= merged_end {
            merged_start = merged_start.min(ranges[remove_end].0);
            merged_end = merged_end.max(ranges[remove_end].1);
            remove_end += 1;
        }
        ranges.splice(insert..remove_end, [(merged_start, merged_end)]);
        Ok(())
    }

    fn record_available(&self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut ranges = self
            .cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let first = ranges.partition_point(|&(_, range_end)| range_end <= start);
        let mut last = first;
        let mut replacement = Vec::with_capacity(2);
        while last < ranges.len() && ranges[last].0 < end {
            let (range_start, range_end) = ranges[last];
            if range_start < start {
                replacement.push((range_start, start));
            }
            if range_end > end {
                replacement.push((end, range_end));
            }
            last += 1;
        }
        if first != last {
            ranges.splice(first..last, replacement);
        }
    }

    fn cleared_ranges_snapshot(&self) -> Vec<(u64, u64)> {
        self.cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record_atomic_append(&self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let appends = end - start;
        let mut pending = self
            .pending_tree_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match pending.as_mut() {
            None => {
                *pending = Some(PendingAtomicTreeEvent {
                    truncated: false,
                    start,
                    appends,
                });
            }
            Some(event) if start == event.start.saturating_add(event.appends) => {
                event.appends = event.appends.saturating_add(appends);
            }
            Some(event) => {
                tracing::warn!(
                    pending_start = event.start,
                    pending_appends = event.appends,
                    append_start = start,
                    append_end = end,
                    "Atomic session event journal became non-contiguous"
                );
                let merged_start = event.start.min(start);
                event.truncated = true;
                event.start = merged_start;
                event.appends = end.saturating_sub(merged_start);
            }
        }
    }

    fn record_atomic_truncate(&self, start: u64, previous_end: u64) {
        let mut pending = self
            .pending_tree_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(event) = pending.as_ref() {
            let expected_end = event.start.saturating_add(event.appends);
            if previous_end != expected_end {
                tracing::warn!(
                    pending_start = event.start,
                    pending_appends = event.appends,
                    previous_end,
                    truncate_start = start,
                    "Atomic session truncate did not match pending event tail"
                );
            }
        }

        match pending.as_mut() {
            None => {
                *pending = Some(PendingAtomicTreeEvent {
                    truncated: true,
                    start,
                    appends: 0,
                });
            }
            Some(event) if start < event.start => {
                *event = PendingAtomicTreeEvent {
                    truncated: true,
                    start,
                    appends: 0,
                };
            }
            Some(event) => {
                event.appends = start.saturating_sub(event.start);
                if event.appends == 0 && !event.truncated {
                    *pending = None;
                }
            }
        }
    }

    fn pending_atomic_tree_event(&self) -> Option<PendingAtomicTreeEvent> {
        *self
            .pending_tree_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn finish_atomic_epoch(&self, length: u64, fork: u64, parent_generation: u64) {
        self.record_committed_head(length, fork);
        self.parent_generation
            .store(parent_generation, Ordering::Release);
        self.pending_user_data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        *self
            .pending_tree_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.core.lock().await.storage.replace_journal(Vec::new());
    }

    fn finish_named_commit(&self, length: u64, parent_generation: u64) {
        let mut clears = self
            .cleared_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for range in clears.iter_mut() {
            range.0 = range.0.max(length);
        }
        clears.retain(|(start, end)| start < end);
        drop(clears);

        self.record_committed_base(length);
        self.parent_generation
            .store(parent_generation, Ordering::Release);
    }
}

async fn materialize_dependency_view(
    mut rebased: Hypercore,
    branch: &Arc<BranchState>,
    journal: bool,
) -> Result<Hypercore, HypercoreError> {
    let base_length = branch.base_length();
    let base_fork = branch.base_fork();
    if journal {
        rebased.storage.start_journal();
    }

    let mut source = branch.core.lock().await;
    if rebased.length() > base_length
        || (rebased.length() == base_length && rebased.fork() != base_fork)
    {
        rebased
            .stage_dependency_checkout(base_length, base_fork)
            .await?;
    } else if rebased.length() < base_length {
        rebased
            .stage_sparse_dependency_from(&mut source, base_length, base_fork)
            .await?;
    }
    if source.length() > base_length {
        rebased
            .stage_sparse_suffix_from(&mut source, base_length)
            .await?;
    }
    drop(source);
    Ok(rebased)
}

async fn materialize_atomic_view(
    rebased: Hypercore,
    branch: &Arc<BranchState>,
    journal: bool,
) -> Result<Hypercore, HypercoreError> {
    let mut rebased = materialize_dependency_view(rebased, branch, journal).await?;

    // Branch-owned clears shadow the private suffix. Dependency clears are
    // applied against the live parent during publication where packed Data
    // offsets are authoritative.
    let boundary = branch.base_length();
    let mut cleared_suffix = false;
    for (start, end) in branch.cleared_ranges_snapshot() {
        let start = start.max(boundary);
        if start < end {
            rebased.clear(start, end).await?;
            cleared_suffix = true;
        }
    }
    if cleared_suffix {
        rebased.flush().await?;
    }
    Ok(rebased)
}

async fn materialize_named_view(
    rebased: Hypercore,
    branch: &Arc<BranchState>,
    journal: bool,
) -> Result<Hypercore, HypercoreError> {
    let mut rebased = materialize_dependency_view(rebased, branch, journal).await?;
    // Named SessionState heads are local/unsigned. Persist the combined
    // parent-prefix + private suffix authentication state without a key.
    rebased.persist_staged_head(None).await?;
    Ok(rebased)
}

async fn rebase_atomic_branch(
    target: &Arc<Mutex<Hypercore>>,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
) -> Result<(), HypercoreError> {
    let mut parent = target.lock().await;
    if parent.storage.generation() == branch.parent_generation.load(Ordering::Acquire) {
        return Ok(());
    }
    rebase_atomic_branch_locked(&mut parent, branch, key_pair).await
}

async fn rebase_atomic_branch_locked(
    parent: &mut Hypercore,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
) -> Result<(), HypercoreError> {
    let parent_generation = parent.storage.generation();
    // Publication must materialize the atom over the parent's current complete
    // availability page even when the parent generation is unchanged. The
    // live atom view deliberately keeps dependency bits sparse; writing that
    // sparse page directly would clear untouched parent blocks.
    let rebased = parent.branch_copy(None).await?;
    let mut rebased = materialize_atomic_view(rebased, branch, true).await?;

    // `branch_copy()` clones the parent's durable storage image. Authentication
    // learned by an atom is intentionally only live on the parent until the atom
    // publishes, so an unrelated parent header write can leave that cloned image
    // manifestless. The atomized SessionState owns the pending auth write. Carry
    // its manifest into the rebased state before writing the final authenticated
    // head, otherwise publication makes the tree durable while dropping auth.
    {
        let mut source = branch.core.lock().await;
        rebased.stage_manifest_from_parent(&source)?;

        // `branch_copy()` starts from the parent's current metadata. Replay only
        // keys explicitly touched by the atom so those writes/deletions survive
        // the rebase while untouched keys continue to follow the live parent.
        let touched = branch
            .pending_user_data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for key in touched {
            let value = source.get_user_data(&key).await?;
            rebased.set_user_data(key, value).await?;
        }
    }

    // The private sparse suffix is the atom's final authenticated state. Once
    // its dependency prefix is grafted from the current parent, persist that
    // one final head rather than replaying every historical append/truncate.
    rebased.persist_staged_head(key_pair).await?;
    rebased.flush().await?;
    *branch.core.lock().await = rebased;
    branch
        .parent_generation
        .store(parent_generation, Ordering::Release);
    Ok(())
}

#[derive(Debug)]
struct SessionLocal {
    key_pair: StdMutex<Option<PartialKeypair>>,
    writable: AtomicBool,
    active: AtomicBool,
    finding_peers: AtomicUsize,
    waits: AtomicU64,
    exclusive: AtomicBool,
    snapshot_length: Option<u64>,
    marking: AtomicBool,
    closed: AtomicBool,
    counts_as_js_session: AtomicBool,
    active_requests: RequestContext,
    close_signal: Sender<()>,
    _close_guard: InactiveReceiver<()>,
    event_state: Weak<Mutex<Hypercore>>,
    event_subscribers: StdMutex<Vec<UnboundedSender<HypercoreEvent>>>,
    atom_registry: StdMutex<Option<Weak<StdMutex<Vec<AtomEntry>>>>>,
    corestore_tracker: StdMutex<Option<CorestoreSessionTracker>>,
    corestore_tracker_closed: AtomicBool,
    ongc: StdMutex<Option<SessionGcHook>>,
    ongc_fired: AtomicBool,
    onseq: StdMutex<Option<SessionHook>>,
    onwait: StdMutex<Option<SessionHook>>,
    value_encoding: StdMutex<Option<Arc<dyn ValueEncoding>>>,
    encode_batch: StdMutex<Option<Arc<dyn BatchEncoding>>>,
    encryption: StdMutex<SessionEncryption>,
    extensions: StdMutex<HashMap<String, SessionExtensionState>>,
    next_extension_id: AtomicU64,
    exclusive_guard: StdMutex<Option<MutexGuardArc<()>>>,
}

impl SessionLocal {
    fn fire_corestore_tracker_close(&self) {
        if self.corestore_tracker_closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let tracker = self
            .corestore_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(tracker) = tracker {
            tracker.closed();
        }
    }

    fn fire_ongc(&self) {
        if self.ongc_fired.swap(true, Ordering::AcqRel) {
            return;
        }
        let ongc = self
            .ongc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(ongc) = ongc {
            ongc.call();
        }
    }

    fn close_event_streams(&self) {
        let mut subscribers = self
            .event_subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscribers.retain(|sender| sender.unbounded_send(HypercoreEvent::Close).is_ok());
        subscribers.clear();
    }
}

/// Raw Hypercore extension message callback.
#[derive(Clone)]
pub struct ExtensionHandler(Arc<dyn Fn(Vec<u8>, PeerId) + Send + Sync + 'static>);

impl std::fmt::Debug for ExtensionHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionHandler").finish_non_exhaustive()
    }
}

impl ExtensionHandler {
    /// Wrap a raw extension callback.
    pub fn new(callback: impl Fn(Vec<u8>, PeerId) + Send + Sync + 'static) -> Self {
        Self(Arc::new(callback))
    }

    fn call(&self, message: Vec<u8>, peer: PeerId) {
        (self.0)(message, peer);
    }
}

#[derive(Debug, Clone)]
struct ExtensionBinding {
    family: Weak<SessionFamily>,
    local: Weak<SessionLocal>,
}

#[derive(Clone)]
struct SessionExtensionState {
    id: u64,
    on_message: Option<ExtensionHandler>,
    binding: Arc<StdMutex<ExtensionBinding>>,
}

impl std::fmt::Debug for SessionExtensionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionExtensionState")
            .field("id", &self.id)
            .field("on_message", &self.on_message.as_ref().map(|_| "callback"))
            .finish()
    }
}

#[derive(Debug, Clone)]
struct ExtensionRoute {
    local: Weak<SessionLocal>,
    id: u64,
}

/// Session-owned Hypercore extension registration.
#[derive(Debug, Clone)]
pub struct Extension {
    binding: Arc<StdMutex<ExtensionBinding>>,
    name: String,
    id: u64,
}

impl Extension {
    fn live(&self) -> Result<(Arc<SessionFamily>, Arc<SessionLocal>), HypercoreError> {
        let binding = self
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let family = binding
            .family
            .upgrade()
            .ok_or_else(|| HypercoreError::SessionClosed {
                context: "Hypercore extension session is closed".into(),
            })?;
        let local = binding
            .local
            .upgrade()
            .ok_or_else(|| HypercoreError::SessionClosed {
                context: "Hypercore extension session is closed".into(),
            })?;
        if local.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore extension session is closed".into(),
            });
        }
        let current = local
            .extensions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&self.name)
            .cloned();
        if current.as_ref().is_none_or(|state| state.id != self.id) {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Extension '{}' was destroyed", self.name),
            });
        }
        Ok((family, local))
    }

    /// Send one raw extension payload to an attached peer.
    pub async fn send(&self, message: Vec<u8>, peer: PeerId) -> Result<(), HypercoreError> {
        let (family, _local) = self.live()?;
        let wire = family
            .replicator
            .lock()
            .await
            .extension(peer, &self.name, message)?;
        family
            .replication_outgoing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back((peer, wire));
        Ok(())
    }

    /// Broadcast one raw extension payload to every attached peer.
    pub async fn broadcast(&self, message: Vec<u8>) -> Result<(), HypercoreError> {
        let (family, _local) = self.live()?;
        let mut replicator = family.replicator.lock().await;
        let peers = replicator.peer_ids();
        let mut outgoing = Vec::with_capacity(peers.len());
        for peer in peers {
            outgoing.push((
                peer,
                replicator.extension(peer, &self.name, message.clone())?,
            ));
        }
        drop(replicator);
        family
            .replication_outgoing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(outgoing);
        Ok(())
    }

    /// Remove this registration. A newer registration with the same name is
    /// left intact.
    pub fn destroy(&self) {
        let binding = self
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(local) = binding.local.upgrade() else {
            return;
        };
        let removed = {
            let mut extensions = local
                .extensions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if extensions
                .get(&self.name)
                .is_some_and(|state| state.id == self.id)
            {
                extensions.remove(&self.name);
                true
            } else {
                false
            }
        };
        if removed && let Some(family) = binding.family.upgrade() {
            family.remove_extension_route(&local, &self.name, self.id);
        }
    }
}

#[derive(Debug)]
struct SnapshotRegistration {
    source: Weak<Mutex<Hypercore>>,
    compat_length: Weak<AtomicU64>,
}

#[derive(Debug)]
struct SessionFamily {
    root: Arc<Mutex<Hypercore>>,
    replicator: Mutex<Replicator>,
    ranges: Arc<StdMutex<RangeRegistry>>,
    replication_outgoing: StdMutex<VecDeque<(PeerId, WireMessage)>>,
    transfer_uploaded_blocks: AtomicU64,
    transfer_uploaded_bytes: AtomicU64,
    transfer_downloaded_blocks: AtomicU64,
    transfer_downloaded_bytes: AtomicU64,
    transfer_monitors: StdMutex<Vec<Weak<TransferMonitorCounters>>>,
    core_id: String,
    discovery_id: String,
    global_cache: Option<GlobalCache>,
    /// Core-header keyPair is shared across sessions and has precedence over a
    /// parent session-local override during child construction. Cache it outside
    /// the async root lock so lifecycle admission cannot race purge/close.
    header_key_pair: StdMutex<Option<PartialKeypair>>,
    lifecycle: StdMutex<()>,
    closing: AtomicBool,
    named_creation: [Mutex<()>; 16],
    named: StdMutex<HashMap<String, Weak<BranchState>>>,
    branches: StdMutex<Vec<Weak<BranchState>>>,
    snapshots: StdMutex<Vec<SnapshotRegistration>>,
    handles: StdMutex<Vec<Weak<SessionLocal>>>,
    extension_monitors: StdMutex<Vec<Weak<SessionLocal>>>,
    extension_routes: StdMutex<HashMap<PeerId, HashMap<String, ExtensionRoute>>>,
    shutdown: Sender<()>,
    _shutdown_guard: InactiveReceiver<()>,
    finding_peers_changed: Sender<()>,
    _finding_peers_changed_guard: InactiveReceiver<()>,
    strong_sessions: AtomicUsize,
    /// JavaScript `Core.activeSessions`: live non-weak Hypercore sessions.
    /// Implementation-only Corestore owner roots are explicitly excluded.
    js_active_sessions: AtomicUsize,
    /// Sessions currently contributing to Replicator.updateActivity.
    replication_active_sessions: AtomicUsize,
    // Packed Corestore-observable downloading state: bit 0 is the current state
    // and the upper bits count false -> true transitions. One atomic snapshot keeps
    // replicate()-creation races deterministic without adding a Corestore dependency.
    downloading_state: AtomicU64,
    finding_peers: AtomicUsize,
    recovery_peers: StdMutex<Option<BTreeSet<PeerId>>>,
    /// Whether repair-mode `peer-add` should still trigger automatic request-0 probes.
    /// JS removes that listener after the first successful `repaired` event while
    /// keeping Core._repairMode itself enabled as a write-safety guard.
    auto_repair_probes: AtomicBool,
    exclusive_sessions: Arc<Mutex<()>>,
}

/// JS-visible Hypercore session/core event.
///
/// Append/truncate events are scoped to sessions sharing the changed SessionState, while
/// peer and transfer events are emitted to every live session backed by the same core.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "core events stay inline so common replication notifications do not allocate"
)]
pub enum HypercoreEvent {
    /// The session state gained a newer authenticated head.
    Append,
    /// The session state changed fork through a truncation/reorg.
    Truncate {
        /// Common-ancestor / new logical truncation point.
        ancestors: u64,
        /// New fork identifier.
        fork: u64,
    },
    /// A replication peer completed the Hypercore channel handshake.
    PeerAdd {
        /// Stable attached-peer identifier.
        peer: PeerId,
    },
    /// An opened replication peer detached.
    PeerRemove {
        /// Stable attached-peer identifier.
        peer: PeerId,
    },
    /// One block payload was handed to the transport for this peer.
    Upload {
        /// Block index.
        index: u64,
        /// Session-visible block byte length after subtracting this handle's padding.
        byte_length: u64,
        /// Destination peer.
        peer: PeerId,
    },
    /// One authenticated block payload was accepted from this peer.
    Download {
        /// Block index.
        index: u64,
        /// Session-visible block byte length after subtracting this handle's padding.
        byte_length: u64,
        /// Source peer.
        peer: PeerId,
    },
    /// Maximum contiguous length advertised by a same-fork remote increased.
    RemoteContiguousLength {
        /// New maximum contiguous remote length.
        length: u64,
    },
    /// The core learned its authentication manifest.
    Manifest,
    /// A remotely authenticated proof is being used to reconstruct missing local Merkle nodes.
    Repairing {
        /// The same proof object is retained for the matching `Repaired` event.
        proof: Arc<Proof>,
    },
    /// Missing local Merkle nodes were reconstructed and durably committed.
    Repaired {
        /// The proof that reconstructed the missing nodes.
        proof: Arc<Proof>,
    },
    /// An authenticated repair proof could not reconstruct a valid local tree.
    RepairFailed,
    /// Two authenticated histories on the same fork disagree. Hypercore 11
    /// publishes this before closing every session in the family.
    Conflict {
        /// Conflicting authenticated length.
        length: u64,
        /// Fork on which the conflict was detected.
        fork: u64,
        /// The authenticated remote proof that established the conflict.
        proof: Arc<Proof>,
    },
    /// Remote proof data failed protocol/authentication verification.
    VerificationError {
        /// Verification error description.
        error: String,
        /// Wire request identifier associated with the response.
        request: u64,
        /// Raw response that failed verification.
        response: WireData,
        /// Source peer.
        peer: PeerId,
    },
    /// Remote sent a malformed or unsupported request.
    InvalidRequest {
        /// Validation error description.
        error: String,
        /// Offending request after push-range normalization.
        request: WireRequest,
        /// Source peer.
        peer: PeerId,
    },
    /// This session was transferred to another shared Hypercore family.
    ///
    /// Hypercore JS emits `migrate` on the same session object after swapping
    /// its underlying Core. Rust returns a new ownership-safe handle instead,
    /// so event subscribers are transferred to that handle before this event
    /// is emitted.
    Migrate {
        /// Public key of the destination core.
        key: [u8; 32],
    },
    /// This session handle closed.
    Close,
}

/// Receiver for JS-visible [`HypercoreEvent`] notifications.
#[derive(Debug)]
pub struct HypercoreEventReceiver {
    live: UnboundedReceiver<HypercoreEvent>,
}

impl HypercoreEventReceiver {
    /// Receive the next event, or `None` after the session closes and its final
    /// [`HypercoreEvent::Close`] event has been drained.
    pub async fn recv(&mut self) -> Option<HypercoreEvent> {
        self.live.next().await
    }
}

/// Monotonic payload transfer counters for one shared Hypercore family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplicationTransferStats {
    /// Number of payload blocks uploaded to peers.
    pub uploaded_blocks: u64,
    /// Number of payload bytes uploaded to peers.
    pub uploaded_bytes: u64,
    /// Number of payload blocks downloaded from peers.
    pub downloaded_blocks: u64,
    /// Number of payload bytes downloaded from peers.
    pub downloaded_bytes: u64,
}

#[derive(Debug)]
struct TransferMonitorCounters {
    start: u64,
    end: u64,
    uploaded_blocks: AtomicU64,
    uploaded_bytes: AtomicU64,
    downloaded_blocks: AtomicU64,
    downloaded_bytes: AtomicU64,
}

/// Active block-range transfer monitor. It only retains counters for the
/// requested range and therefore does not grow with the core's history.
#[derive(Debug, Clone)]
pub struct ReplicationTransferMonitor {
    counters: Arc<TransferMonitorCounters>,
}

impl ReplicationTransferMonitor {
    /// Snapshot counters accumulated since this monitor was created.
    pub fn stats(&self) -> ReplicationTransferStats {
        ReplicationTransferStats {
            uploaded_blocks: self.counters.uploaded_blocks.load(Ordering::Acquire),
            uploaded_bytes: self.counters.uploaded_bytes.load(Ordering::Acquire),
            downloaded_blocks: self.counters.downloaded_blocks.load(Ordering::Acquire),
            downloaded_bytes: self.counters.downloaded_bytes.load(Ordering::Acquire),
        }
    }
}

impl SessionFamily {
    fn ensure_extension_monitor(&self, local: &Arc<SessionLocal>) {
        if local.closed.load(Ordering::Acquire) {
            return;
        }
        let mut monitors = self
            .extension_monitors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        monitors.retain(|weak| {
            weak.upgrade()
                .is_some_and(|candidate| !candidate.closed.load(Ordering::Acquire))
        });
        if monitors.iter().any(|weak| {
            weak.upgrade()
                .is_some_and(|candidate| Arc::ptr_eq(&candidate, local))
        }) {
            return;
        }
        monitors.push(Arc::downgrade(local));
    }

    fn configure_extension_peer(&self, peer: PeerId) {
        let monitors = self
            .extension_monitors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut peer_routes = HashMap::new();
        // JS `_onpeerupdate(true, peer)` walks monitors newest-to-oldest and
        // repeatedly assigns `peer.extensions.set(name, ext)`. The oldest
        // monitor that owns a name therefore wins for a newly opened peer.
        for weak in monitors.iter().rev() {
            let Some(local) = weak.upgrade() else {
                continue;
            };
            if local.closed.load(Ordering::Acquire) {
                continue;
            }
            let extensions = local
                .extensions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (name, state) in extensions.iter() {
                peer_routes.insert(
                    name.clone(),
                    ExtensionRoute {
                        local: Arc::downgrade(&local),
                        id: state.id,
                    },
                );
            }
        }
        self.extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(peer, peer_routes);
    }

    fn update_extension_route(&self, local: &Arc<SessionLocal>, name: &str, id: u64) {
        self.ensure_extension_monitor(local);
        let route = ExtensionRoute {
            local: Arc::downgrade(local),
            id,
        };
        for peer in self
            .extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values_mut()
        {
            peer.insert(name.to_owned(), route.clone());
        }
    }

    fn remove_extension_route(&self, local: &Arc<SessionLocal>, name: &str, id: u64) {
        let mut routes = self
            .extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for peer in routes.values_mut() {
            let remove = peer.get(name).is_some_and(|route| {
                route.id == id
                    && route
                        .local
                        .upgrade()
                        .is_some_and(|owner| Arc::ptr_eq(&owner, local))
            });
            if remove {
                peer.remove(name);
            }
        }
    }

    fn retire_extension_local(&self, local: &Arc<SessionLocal>) {
        let mut routes = self
            .extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for peer in routes.values_mut() {
            peer.retain(|_, route| {
                route
                    .local
                    .upgrade()
                    .is_some_and(|owner| !Arc::ptr_eq(&owner, local))
            });
        }
    }

    fn remove_extension_peer(&self, peer: PeerId) {
        self.extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&peer);
    }

    fn extension_callback(&self, peer: PeerId, name: &str) -> Option<ExtensionHandler> {
        let route = self
            .extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&peer)
            .and_then(|routes| routes.get(name))
            .cloned()?;
        let local = route.local.upgrade()?;
        if local.closed.load(Ordering::Acquire) {
            return None;
        }

        local
            .extensions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .filter(|state| state.id == route.id)
            .and_then(|state| state.on_message.clone())
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers construct temporary events and the value itself has no heap allocation"
    )]
    fn broadcast_all(&self, event: HypercoreEvent) {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        handles.retain(|weak| {
            let Some(local) = weak.upgrade() else {
                return false;
            };
            if local.closed.load(Ordering::Acquire) {
                return false;
            }
            let mut subscribers = local
                .event_subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            subscribers.retain(|sender| sender.unbounded_send(event.clone()).is_ok());
            true
        });
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers construct temporary events and the value itself has no heap allocation"
    )]
    fn broadcast_state(&self, state: &Arc<Mutex<Hypercore>>, event: HypercoreEvent) {
        let state = Arc::downgrade(state);
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        handles.retain(|weak| {
            let Some(local) = weak.upgrade() else {
                return false;
            };
            if local.closed.load(Ordering::Acquire) {
                return false;
            }
            if Weak::ptr_eq(&local.event_state, &state) {
                let mut subscribers = local
                    .event_subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                subscribers.retain(|sender| sender.unbounded_send(event.clone()).is_ok());
            }
            true
        });
    }

    fn broadcast_atomic_publication(
        &self,
        state: &Arc<Mutex<Hypercore>>,
        pending: Option<PendingAtomicTreeEvent>,
        previous_length: u64,
        fork: u64,
    ) {
        if let Some(event) = pending
            && event.truncated
            && event.start < previous_length
        {
            self.broadcast_state(
                state,
                HypercoreEvent::Truncate {
                    ancestors: event.start,
                    fork,
                },
            );
            if event.appends == 0 {
                return;
            }
        }
        // Hypercore's SessionState._oncommit emits append after every successful
        // atomic publication unless a pure truncation returned above. The append
        // notification is therefore meaningful even when the resulting length did
        // not grow (for example, an atom overwriting a concurrently appended tail).
        self.broadcast_state(state, HypercoreEvent::Append);
    }

    async fn close_after_conflict(&self) {
        {
            let _lifecycle = self
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.closing.store(true, Ordering::Release);
            self.finding_peers.store(0, Ordering::Release);
            self.strong_sessions.store(0, Ordering::Release);
            self.js_active_sessions.store(0, Ordering::Release);
            self.replication_active_sessions.store(0, Ordering::Release);
        }

        {
            let mut replicator = self.replicator.lock().await;
            for peer in replicator.peer_ids() {
                replicator.remove_peer(peer);
            }
        }
        let branches: Vec<Arc<BranchState>> = self
            .branches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for branch in branches {
            let _ = branch.core.lock().await.close().await;
        }
        self.named
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.branches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();

        {
            let mut handles = self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for handle in handles.iter() {
                if let Some(local) = handle.upgrade() {
                    local.closed.store(true, Ordering::Release);
                    local.counts_as_js_session.store(false, Ordering::Release);
                    local
                        .exclusive_guard
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take();
                    local.active.store(false, Ordering::Release);
                    local.finding_peers.store(0, Ordering::Release);
                    local.active_requests.clear();
                    local.fire_corestore_tracker_close();
                    local.fire_ongc();
                    // Conflict has already been published. Closing the streams here
                    // preserves JS event order: `conflict` then `close`.
                    local.close_event_streams();
                    let _ = local.close_signal.try_broadcast(());
                }
            }
            handles.clear();
        }
        self.extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();

        let _ = self.shutdown.try_broadcast(());
        let _ = self.root.lock().await.close().await;
    }

    async fn broadcast_transfer(
        &self,
        uploaded: bool,
        index: u64,
        encoded_bytes: u64,
        peer: PeerId,
    ) {
        let handles = {
            let mut handles = self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut live = Vec::with_capacity(handles.len());
            handles.retain(|weak| {
                let Some(local) = weak.upgrade() else {
                    return false;
                };
                if local.closed.load(Ordering::Acquire) {
                    return false;
                }
                live.push(local);
                true
            });
            live
        };
        if handles.is_empty() {
            return;
        }

        let (key, compat, has_manifest) = {
            let root = self.root.lock().await;
            (*root.key(), root.compat(), root.manifest().is_some())
        };
        let context = EncryptionContext { key, compat };

        for local in handles {
            let encryption = local
                .encryption
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let padding = match encryption {
                SessionEncryption::Disabled => 0,
                SessionEncryption::Builtin(_) => {
                    if has_manifest {
                        crate::crypto::DefaultEncryption::PADDING as u64
                    } else {
                        0
                    }
                }
                SessionEncryption::Inherit => {
                    let encrypted = local.event_state.upgrade().map(|state| async move {
                        state.lock().await.encryption_configuration().is_some()
                    });
                    let encrypted = match encrypted {
                        Some(encrypted) => encrypted.await,
                        None => false,
                    };
                    if encrypted && has_manifest {
                        crate::crypto::DefaultEncryption::PADDING as u64
                    } else {
                        0
                    }
                }
                SessionEncryption::Custom(provider) => {
                    if !has_manifest {
                        0
                    } else {
                        let length = match local.snapshot_length {
                            Some(length) => length,
                            None => match local.event_state.upgrade() {
                                Some(state) => state.lock().await.length(),
                                None => 0,
                            },
                        };
                        provider.padding(context, length) as u64
                    }
                }
            };
            let event = if uploaded {
                HypercoreEvent::Upload {
                    index,
                    byte_length: encoded_bytes.saturating_sub(padding),
                    peer,
                }
            } else {
                HypercoreEvent::Download {
                    index,
                    byte_length: encoded_bytes.saturating_sub(padding),
                    peer,
                }
            };
            let mut subscribers = local
                .event_subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            subscribers.retain(|sender| sender.unbounded_send(event.clone()).is_ok());
        }
    }

    fn record_transfer(&self, uploaded: bool, index: u64, bytes: u64) {
        let (blocks, total_bytes) = if uploaded {
            (
                &self.transfer_uploaded_blocks,
                &self.transfer_uploaded_bytes,
            )
        } else {
            (
                &self.transfer_downloaded_blocks,
                &self.transfer_downloaded_bytes,
            )
        };
        blocks.fetch_add(1, Ordering::Relaxed);
        total_bytes.fetch_add(bytes, Ordering::Relaxed);

        let mut monitors = self
            .transfer_monitors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        monitors.retain(|weak| {
            let Some(monitor) = weak.upgrade() else {
                return false;
            };
            if index < monitor.start || index >= monitor.end {
                return true;
            }
            let (blocks, total_bytes) = if uploaded {
                (&monitor.uploaded_blocks, &monitor.uploaded_bytes)
            } else {
                (&monitor.downloaded_blocks, &monitor.downloaded_bytes)
            };
            blocks.fetch_add(1, Ordering::Relaxed);
            total_bytes.fetch_add(bytes, Ordering::Relaxed);
            true
        });
    }
}

fn register_branch(family: &SessionFamily, branch: &Arc<BranchState>) {
    let mut registry = family
        .branches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut present = false;
    registry.retain(|weak| {
        let Some(existing) = weak.upgrade() else {
            return false;
        };
        if Arc::ptr_eq(&existing, branch) {
            present = true;
        }
        true
    });
    if !present {
        registry.push(Arc::downgrade(branch));
    }
}

fn named_creation_shard(name: &str) -> usize {
    // Small deterministic FNV-1a shard selector. Session creation only needs
    // to serialize the same/nearby names, not every unrelated named session.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as usize) & 15
}

fn increment_nonzero(counter: &AtomicUsize) -> bool {
    #[allow(deprecated, reason = "try_update requires Rust 1.95")]
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            if current == 0 {
                None
            } else {
                current.checked_add(1)
            }
        })
        .is_ok()
}

#[derive(Debug)]
struct NamedBranchReservation {
    family: Arc<SessionFamily>,
    name: String,
    branch: Arc<BranchState>,
    active: bool,
}

impl NamedBranchReservation {
    fn new(family: Arc<SessionFamily>, name: &str, branch: Arc<BranchState>) -> Self {
        Self {
            family,
            name: name.to_owned(),
            branch,
            active: true,
        }
    }

    fn commit(mut self) {
        self.active = false;
    }
}

impl Drop for NamedBranchReservation {
    fn drop(&mut self) {
        if !self.active || decrement_nonzero(&self.branch.open_handles) != Some(0) {
            return;
        }
        let mut named = self
            .family
            .named
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if named
            .get(&self.name)
            .and_then(Weak::upgrade)
            .is_some_and(|candidate| Arc::ptr_eq(&candidate, &self.branch))
        {
            named.remove(&self.name);
        }
    }
}

fn decrement_nonzero(counter: &AtomicUsize) -> Option<usize> {
    #[allow(deprecated, reason = "try_update requires Rust 1.95")]
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_sub(1)
        })
        .ok()
        .map(|previous| previous - 1)
}

fn subtract_saturating(counter: &AtomicUsize, amount: usize) {
    if amount == 0 {
        return;
    }
    #[allow(deprecated, reason = "try_update requires Rust 1.95")]
    let _ = counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        Some(current.saturating_sub(amount))
    });
}

/// RAII guard returned by [`SharedCore::finding_peers`].
#[derive(Debug)]
pub struct FindingPeers {
    family: Weak<SessionFamily>,
    local: Weak<SessionLocal>,
    active: bool,
}

impl FindingPeers {
    /// End this peer-discovery interval early. Calling this more than once is harmless.
    pub fn done(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let (Some(family), Some(local)) = (self.family.upgrade(), self.local.upgrade()) else {
            return;
        };
        let _lifecycle = family
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if local.closed.load(Ordering::Acquire) || family.closing.load(Ordering::Acquire) {
            return;
        }
        let _ = decrement_nonzero(&local.finding_peers);
        if decrement_nonzero(&family.finding_peers) == Some(0) {
            // Hypercore JS queueUpdateAll()s when the final findingPeers guard
            // completes so an outstanding UpgradeRequest can resolve false.
            let _ = family.finding_peers_changed.try_broadcast(());
        }
    }
}

impl Drop for FindingPeers {
    fn drop(&mut self) {
        self.done();
    }
}

#[derive(Debug, Clone)]
struct AtomEntry {
    target: Arc<Mutex<Hypercore>>,
    branch: Arc<BranchState>,
    local: Weak<SessionLocal>,
    family: Weak<SessionFamily>,
}

/// A reusable Hypercore-style storage atom.
///
/// Sessions created with the same atom remain isolated from their parent cores until
/// [`SharedAtom::flush`] publishes every registered branch. The atom can be flushed
/// repeatedly; each successful flush starts a new dependency epoch for later edits.
#[derive(Debug, Clone)]
pub struct SharedAtom {
    entries: Arc<StdMutex<Vec<AtomEntry>>>,
    flush_lock: Arc<Mutex<()>>,
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    corestore_atoms: Arc<StdMutex<HashMap<usize, crate::storage::CorestoreAtom>>>,
}

impl Default for SharedAtom {
    fn default() -> Self {
        Self {
            entries: Arc::new(StdMutex::new(Vec::new())),
            flush_lock: Arc::new(Mutex::new(())),
            #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
            corestore_atoms: Arc::new(StdMutex::new(HashMap::new())),
        }
    }
}

impl SharedAtom {
    /// Create an empty transaction.
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&self, entry: AtomEntry) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries
            .iter()
            .any(|existing| Arc::ptr_eq(&existing.branch, &entry.branch))
        {
            return;
        }
        entries.push(entry);
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    fn corestore_atom_for(
        &self,
        storage: &crate::Storage,
    ) -> Result<crate::storage::CorestoreAtom, HypercoreError> {
        let identity =
            storage
                .corestore_db_identity()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Corestore atom requested for non-Corestore storage".into(),
                })?;
        let mut atoms = self
            .corestore_atoms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(atom) = atoms.get(&identity) {
            return Ok(atom.clone());
        }
        let atom = storage.create_corestore_atom()?;
        atoms.insert(identity, atom.clone());
        Ok(atom)
    }

    /// Publish every atomic session registered with this transaction.
    pub async fn flush(&self) -> Result<(), HypercoreError> {
        // Keep the public future small. The publication state machine holds
        // several transaction/undo variants and otherwise exceeds Rust's
        // standard 2 MiB test-thread stack before it is first polled.
        Box::pin(self.flush_inner()).await
    }

    async fn flush_inner(&self) -> Result<(), HypercoreError> {
        let _flush = self.flush_lock.lock().await;
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut live = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(local) = entry.local.upgrade() else {
                continue;
            };
            if local.closed.load(Ordering::Acquire) {
                return Err(HypercoreError::SessionClosed {
                    context: "Cannot flush a closed atomized session".into(),
                });
            }
            let key_pair = local
                .key_pair
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            live.push((entry, key_pair));
        }

        // A legacy RandomAccess core and a Corestore core cannot share one
        // crash-atomic storage transaction. Likewise, two separate Corestore
        // databases need two RocksDB writes. Reject those shapes before any
        // parent state is touched instead of silently weakening SharedAtom's
        // all-or-nothing contract.
        let mut corestore_db = None;
        let mut saw_legacy = false;
        for (entry, _) in &live {
            let target = entry.target.lock().await;
            if let Some(identity) = target.storage.corestore_db_identity() {
                if let Some(existing) = corestore_db
                    && existing != identity
                {
                    return Err(HypercoreError::InvalidOperation {
                        context: "A SharedAtom cannot span multiple Corestore databases".into(),
                    });
                }
                corestore_db = Some(identity);
            } else {
                saw_legacy = true;
            }
        }
        if corestore_db.is_some() && saw_legacy {
            return Err(HypercoreError::InvalidOperation {
                context: "A SharedAtom cannot mix Corestore and legacy RandomAccess storage".into(),
            });
        }

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if corestore_db.is_some() {
            if live.iter().any(|(entry, _)| !entry.branch.native_corestore) {
                return Err(HypercoreError::InvalidOperation {
                    context: "Corestore SharedAtom contains a non-native atomic branch".into(),
                });
            }

            // Lock each distinct root once. Participant publication order below
            // remains registration/staging order, matching HypercoreStorage View.
            // This is the same order used by the single-session publication
            // path and prevents an ordinary root mutation from racing the one
            // RocksDB publication boundary.
            let mut root_targets = Vec::<Arc<Mutex<Hypercore>>>::new();
            for (entry, _) in &live {
                if !root_targets
                    .iter()
                    .any(|target| Arc::ptr_eq(target, &entry.target))
                {
                    root_targets.push(entry.target.clone());
                }
            }
            root_targets.sort_by_key(|target| Arc::as_ptr(target) as usize);
            let mut roots = Vec::with_capacity(root_targets.len());
            for target in &root_targets {
                roots.push(target.clone().lock_arc().await);
            }
            let previous_lengths = root_targets
                .iter()
                .zip(roots.iter())
                .map(|(target, root)| (Arc::as_ptr(target) as usize, root.length()))
                .collect::<HashMap<_, _>>();

            // The atomized Corestore Storage already has a transaction open.
            // Flushing it only seals native logical record operations into the
            // shared atom overlay. It does not write RocksDB yet.
            let mut branches = Vec::with_capacity(live.len());
            for (entry, _) in &live {
                let mut core = entry.branch.core.clone().lock_arc().await;
                core.flush().await?;
                let published_length = core.length();
                let published_fork = core.fork();
                branches.push((
                    core,
                    entry.branch.clone(),
                    entry.target.clone(),
                    entry.family.clone(),
                    entry.branch.pending_atomic_tree_event(),
                    published_length,
                    published_fork,
                ));
            }

            #[cfg(all(test, feature = "corestore", not(target_arch = "wasm32")))]
            {
                CORESTORE_ATOM_TEST_STAGED.store(true, Ordering::Release);
                while CORESTORE_ATOM_TEST_PAUSE.load(Ordering::Acquire) {
                    async_std::task::yield_now().await;
                }
            }

            if branches
                .iter()
                .any(|(core, _, _, _, _, _, _)| !core.storage.has_prepared_corestore_transaction())
            {
                return Err(HypercoreError::InvalidOperation {
                    context: "Corestore atom participant has no staged transaction".into(),
                });
            }
            let mut prepared = Vec::with_capacity(branches.len());
            for (core, _, _, _, _, _, _) in &branches {
                let transaction =
                    core.storage
                        .prepared_corestore_transaction()
                        .ok_or_else(|| HypercoreError::InvalidOperation {
                            context: "Corestore atom participant lost its staged transaction"
                                .into(),
                        })?;
                prepared.push(transaction);
            }
            if let Err(error) = crate::storage::commit_prepared_corestore(&prepared) {
                for (core, _, _, _, _, _, _) in &mut branches {
                    if core.storage.transaction_active() {
                        let _ = core.storage.rollback_transaction().await;
                        let _ = core.storage.begin_transaction();
                    }
                }
                return Err(error);
            }

            // The RocksDB batch is durable now. Promote each branch's staged
            // state and immediately open a fresh private transaction so the
            // same atomized session can continue to accumulate another epoch.
            let mut published = Vec::with_capacity(branches.len());
            for (mut core, branch, target, family, pending, published_length, published_fork) in
                branches
            {
                core.storage
                    .finalize_corestore_transaction_after_external_commit()?;
                core.storage.begin_transaction()?;
                published.push((
                    branch,
                    target,
                    family,
                    pending,
                    published_length,
                    published_fork,
                ));
            }

            // Root Hypercore objects are ordinary live readers of the same DB.
            // Reload them only after the single shared batch has committed so
            // no observer can see a partially published multi-core atom.
            let mut parent_generations = HashMap::<usize, u64>::new();
            for (target, root) in root_targets.iter().zip(roots.iter_mut()) {
                root.reload_from_storage().await?;
                parent_generations.insert(Arc::as_ptr(target) as usize, root.storage.generation());
            }
            drop(roots);

            let mut publications = Vec::with_capacity(published.len());
            for (branch, target, family, pending, published_length, published_fork) in published {
                let target_id = Arc::as_ptr(&target) as usize;
                let parent_generation =
                    parent_generations.get(&target_id).copied().ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Missing parent generation after Corestore atom publication"
                                .into(),
                        }
                    })?;
                let previous_length =
                    previous_lengths.get(&target_id).copied().ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Missing parent length after Corestore atom publication"
                                .into(),
                        }
                    })?;
                branch
                    .finish_atomic_epoch(published_length, published_fork, parent_generation)
                    .await;
                publications.push((family, target, pending, previous_length, published_fork));
            }
            for (family, target, pending, previous_length, published_fork) in publications {
                if let Some(family) = family.upgrade() {
                    family.broadcast_atomic_publication(
                        &target,
                        pending,
                        previous_length,
                        published_fork,
                    );
                }
            }
            return Ok(());
        }

        // Keep every undo log until all participating cores have published. If a
        // later core fails, restore earlier cores in reverse order so `flush()`
        // has true all-or-nothing semantics across the shared atom.
        let mut applied: Vec<AppliedAtomicPublication> = Vec::with_capacity(live.len());
        for (entry, key_pair) in live {
            let previous_length = entry.target.lock().await.length();
            let pending = entry.branch.pending_atomic_tree_event();
            match apply_atomic_storage_state(&entry.target, &entry.branch, key_pair.as_ref()).await
            {
                Ok(state) => applied.push((
                    entry.target.clone(),
                    entry.branch.clone(),
                    state,
                    entry.family.clone(),
                    pending,
                    previous_length,
                )),
                Err(error) => {
                    let mut rollback_error = None;
                    for (target, branch, state, _, _, _) in applied.drain(..).rev() {
                        if let Err(err) =
                            rollback_atomic_storage_state(&target, &branch, state).await
                            && rollback_error.is_none()
                        {
                            rollback_error = Some(err);
                        }
                    }
                    if let Some(rollback_error) = rollback_error {
                        return Err(HypercoreError::InvalidOperation {
                            context: format!(
                                "Shared atom failed ({error}) and rollback also failed ({rollback_error})"
                            ),
                        });
                    }
                    return Err(error);
                }
            }
        }
        let mut publications = Vec::with_capacity(applied.len());
        for (target, branch, state, family, pending, previous_length) in applied {
            let published_fork = state.published_fork;
            branch
                .finish_atomic_epoch(
                    state.published_length,
                    published_fork,
                    state.parent_generation,
                )
                .await;
            publications.push((family, target, pending, previous_length, published_fork));
        }
        for (family, target, pending, previous_length, published_fork) in publications {
            if let Some(family) = family.upgrade() {
                family.broadcast_atomic_publication(
                    &target,
                    pending,
                    previous_length,
                    published_fork,
                );
            }
        }
        Ok(())
    }
}

/// Owned Hypercore Protomux channel state. The application supplies the outer
/// encrypted/framed duplex transport; this object owns Hypercore channel open,
/// handshake authentication, wire decode/dispatch, per-peer output and detach.
#[derive(Debug)]
pub struct ProtocolChannel {
    core: SharedCore,
    peer: PeerId,
    channel_id: u64,
    remote_channel_id: AtomicU64,
    discovery_key: [u8; 32],
    closed: AtomicBool,
}

impl ProtocolChannel {
    /// Hypercore family attached to this channel.
    pub fn core(&self) -> &SharedCore {
        &self.core
    }

    /// Whether this channel has been rejected, remotely closed, or locally closed.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Scheduler peer id associated with this channel.
    pub const fn peer(&self) -> PeerId {
        self.peer
    }

    /// Protomux channel id used by this owner.
    pub const fn channel_id(&self) -> u64 {
        self.channel_id
    }

    /// Remote Protomux channel id paired with this local channel, once opened.
    pub fn remote_channel_id(&self) -> Option<u64> {
        match self.remote_channel_id.load(Ordering::Acquire) {
            0 => None,
            id => Some(id),
        }
    }

    /// Validate and accept the remote `hypercore/alpha` open frame.
    pub async fn accept_open(&self, frame: &Frame) -> Result<(), HypercoreError> {
        let Frame::Open {
            channel_id,
            protocol,
            id,
            handshake,
        } = frame
        else {
            return Err(HypercoreError::BadArgument {
                context: "Expected a Protomux channel-open frame".into(),
            });
        };
        if protocol != "hypercore/alpha" {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Unexpected Protomux protocol {protocol}"),
            });
        }
        if id.as_deref() != Some(self.discovery_key.as_slice()) {
            return Err(HypercoreError::InvalidChecksum {
                context: "Hypercore Protomux discovery key does not match".into(),
            });
        }
        if *channel_id == 0 {
            return Err(HypercoreError::BadArgument {
                context: "Remote Protomux channel id zero is reserved".into(),
            });
        }
        match self.remote_channel_id.compare_exchange(
            0,
            *channel_id,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(existing) if existing == *channel_id => {}
            Err(_) => {
                return Err(HypercoreError::InvalidOperation {
                    context: "Hypercore Protomux channel is already paired to another remote id"
                        .into(),
                });
            }
        }
        let (handshake, _) = WireHandshake::decode(handshake)?;
        self.core
            .accept_replication_handshake(self.peer, &handshake)
            .await
    }

    /// Feed one complete Protomux packet. Control open/close and Hypercore
    /// messages are handled here; unrelated channels are ignored.
    pub async fn receive(&self, packet: &[u8]) -> Result<Vec<PeerEvent>, HypercoreError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Replication channel is closed".into(),
            });
        }
        let frames = Frame::decode(packet)?;
        let mut events = Vec::new();
        for frame in frames {
            match &frame {
                Frame::Open { protocol, id, .. }
                    if protocol == "hypercore/alpha"
                        && id.as_deref() == Some(self.discovery_key.as_slice()) =>
                {
                    self.accept_open(&frame).await?;
                }
                Frame::Reject { channel_id } if *channel_id == self.channel_id => {
                    self.closed.store(true, Ordering::Release);
                    self.core.remove_replication_peer(self.peer).await?;
                }
                Frame::Close { channel_id } if self.remote_channel_id() == Some(*channel_id) => {
                    self.closed.store(true, Ordering::Release);
                    self.core.remove_replication_peer(self.peer).await?;
                }
                Frame::Message { channel_id, .. }
                    if self.remote_channel_id() == Some(*channel_id) =>
                {
                    if let Some((_, message)) = WireMessage::decode_frame(&frame)? {
                        events.extend(self.core.replication_message(self.peer, message).await?);
                    }
                }
                _ => {}
            }
        }
        Ok(events)
    }

    /// Drain this peer's queued Hypercore messages as complete Protomux frames.
    pub fn drain(&self) -> Result<Vec<Vec<u8>>, HypercoreError> {
        self.core
            .replication_outgoing_for(self.peer)
            .into_iter()
            .map(|message| {
                message
                    .encode_frame(self.channel_id)
                    .map_err(HypercoreError::from)
            })
            .collect()
    }

    /// Detach the scheduler peer and return the Protomux close frame.
    pub async fn close(&self) -> Result<Vec<u8>, HypercoreError> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.core.remove_replication_peer(self.peer).await?;
        }
        Ok(Frame::close(self.channel_id)?)
    }
}

/// A Hypercore session handle.
///
/// Ordinary sessions share one mutable state. Named and atomic sessions own branch states;
/// snapshots own an isolated read-only state. A single reference-counted state object is used
/// per shared state, rather than reference-counting individual stores or tree nodes.
#[derive(Debug, Clone)]
pub struct SharedCore {
    state: Arc<Mutex<Hypercore>>,
    family: Arc<SessionFamily>,
    kind: SessionKind,
    name: Option<String>,
    branch: Option<Arc<BranchState>>,
    snapshot_compat_length: Option<Arc<AtomicU64>>,
    snapshot_reorg_limit: Option<Arc<AtomicU64>>,
    snapshot_length: Option<u64>,
    snapshot_byte_length: Option<i64>,
    readonly: bool,
    wait: bool,
    timeout_ms: u64,
    weak: bool,
    local: Arc<SessionLocal>,
}

impl From<Hypercore> for SharedCore {
    fn from(mut core: Hypercore) -> Self {
        let key_pair = core.key_pair().cloned();
        let header_key_pair = core.header_key_pair().cloned();
        let writable = core.writable();
        let readonly = core.readonly();
        let wait = core.wait();
        let timeout_ms = core.timeout();
        let active = core.active();
        let weak = core.weak();
        let core_id = crate::encode_id(core.key());
        let discovery_id = crate::encode_id(&core.discovery_key());
        let global_cache = core.global_cache().cloned();
        let ongc = core.take_ongc();
        let mut replicator_options = core.replicator_options();
        let small_wants = core.small_wants();
        let auto_repair_probes = core.repair_mode();
        // Core open enters repair mode when the authenticated head exists but
        // its roots are missing. Hypercore JS immediately makes the shared
        // replicator push-only in that state.
        if core.repair_mode() {
            replicator_options.push_only = true;
        }
        let state = Arc::new(Mutex::new(core));
        let (mut close_signal, close_receiver) = broadcast(1);
        close_signal.set_await_active(false);
        let close_guard = close_receiver.deactivate();
        let local = Arc::new(SessionLocal {
            key_pair: StdMutex::new(key_pair),
            writable: AtomicBool::new(writable),
            active: AtomicBool::new(active),
            finding_peers: AtomicUsize::new(0),
            waits: AtomicU64::new(0),
            exclusive: AtomicBool::new(false),
            snapshot_length: None,
            marking: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            counts_as_js_session: AtomicBool::new(!weak),
            active_requests: RequestContext::new(),
            close_signal,
            _close_guard: close_guard,
            event_state: Arc::downgrade(&state),
            event_subscribers: StdMutex::new(Vec::new()),
            atom_registry: StdMutex::new(None),
            corestore_tracker: StdMutex::new(None),
            corestore_tracker_closed: AtomicBool::new(false),
            ongc: StdMutex::new(ongc),
            ongc_fired: AtomicBool::new(false),
            onseq: StdMutex::new(None),
            onwait: StdMutex::new(None),
            value_encoding: StdMutex::new(None),
            encode_batch: StdMutex::new(None),
            encryption: StdMutex::new(SessionEncryption::Inherit),
            extensions: StdMutex::new(HashMap::new()),
            next_extension_id: AtomicU64::new(1),
            exclusive_guard: StdMutex::new(None),
        });
        let (mut shutdown, shutdown_receiver) = broadcast(1);
        shutdown.set_await_active(false);
        let shutdown_guard = shutdown_receiver.deactivate();
        let (mut finding_peers_changed, finding_peers_changed_receiver) = broadcast(1);
        finding_peers_changed.set_await_active(false);
        let finding_peers_changed_guard = finding_peers_changed_receiver.deactivate();
        let mut replicator = Replicator::with_options(replicator_options);
        replicator.set_initial_small_wants(small_wants);
        replicator.set_initial_activity(usize::from(active));
        let ranges = replicator.range_registry();
        let family = Arc::new(SessionFamily {
            root: state.clone(),
            replicator: Mutex::new(replicator),
            ranges,
            replication_outgoing: StdMutex::new(VecDeque::new()),
            transfer_uploaded_blocks: AtomicU64::new(0),
            transfer_uploaded_bytes: AtomicU64::new(0),
            transfer_downloaded_blocks: AtomicU64::new(0),
            transfer_downloaded_bytes: AtomicU64::new(0),
            transfer_monitors: StdMutex::new(Vec::new()),
            core_id,
            discovery_id,
            global_cache,
            header_key_pair: StdMutex::new(header_key_pair),
            lifecycle: StdMutex::new(()),
            closing: AtomicBool::new(false),
            named_creation: std::array::from_fn(|_| Mutex::new(())),
            named: StdMutex::new(HashMap::new()),
            branches: StdMutex::new(Vec::new()),
            snapshots: StdMutex::new(Vec::new()),
            handles: StdMutex::new(vec![Arc::downgrade(&local)]),
            extension_monitors: StdMutex::new(Vec::new()),
            extension_routes: StdMutex::new(HashMap::new()),
            shutdown,
            _shutdown_guard: shutdown_guard,
            finding_peers_changed,
            _finding_peers_changed_guard: finding_peers_changed_guard,
            strong_sessions: AtomicUsize::new(usize::from(!weak)),
            js_active_sessions: AtomicUsize::new(usize::from(!weak)),
            replication_active_sessions: AtomicUsize::new(usize::from(active)),
            downloading_state: AtomicU64::new(if active { 3 } else { 0 }),
            finding_peers: AtomicUsize::new(0),
            recovery_peers: StdMutex::new(None),
            auto_repair_probes: AtomicBool::new(auto_repair_probes),
            exclusive_sessions: Arc::new(Mutex::new(())),
        });
        Self {
            state,
            family,
            kind: SessionKind::Default,
            name: None,
            branch: None,
            snapshot_compat_length: None,
            snapshot_reorg_limit: None,
            snapshot_length: None,
            snapshot_byte_length: None,
            readonly,
            wait,
            timeout_ms,
            weak,
            local,
        }
    }
}

#[derive(Debug)]
struct AppliedAtomicState {
    undo: crate::storage::StorageUndo,
    journal_delta: Vec<crate::common::StoreInfo>,
    outcome: AppendOutcome,
    published_length: u64,
    published_fork: u64,
    parent_generation: u64,
}

type AppliedAtomicPublication = (
    Arc<Mutex<Hypercore>>,
    Arc<BranchState>,
    AppliedAtomicState,
    Weak<SessionFamily>,
    Option<PendingAtomicTreeEvent>,
    u64,
);

async fn rollback_transaction_error(
    core: &mut Hypercore,
    error: HypercoreError,
    operation: &str,
) -> HypercoreError {
    if let Err(rollback_error) = core.storage.rollback_transaction().await {
        return HypercoreError::InvalidOperation {
            context: format!(
                "{operation} failed ({error}) and storage rollback failed ({rollback_error})"
            ),
        };
    }
    if let Err(reload_error) = core.reload_from_storage().await {
        return HypercoreError::InvalidOperation {
            context: format!(
                "{operation} failed ({error}); storage rolled back but live-state reload failed ({reload_error})"
            ),
        };
    }
    error
}

/// Publish the exact storage mutations produced by an atomized branch.
///
/// This is deliberately below the Hypercore append/truncate API. Replaying
/// blocks would manufacture new signatures, cannot represent sparse clears,
/// and can resurrect dependency bytes that the parent removed after the atom
/// was created. The storage journal contains only writes/deletes/truncations
/// actually made by the atom view, so untouched parent state remains live.
async fn apply_atomic_storage_state(
    target: &Arc<Mutex<Hypercore>>,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
) -> Result<AppliedAtomicState, HypercoreError> {
    let mut dst = target.lock().await;
    apply_atomic_storage_state_locked(&mut dst, branch, key_pair).await
}

async fn apply_atomic_storage_state_locked(
    dst: &mut Hypercore,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
) -> Result<AppliedAtomicState, HypercoreError> {
    rebase_atomic_branch_locked(dst, branch, key_pair).await?;
    let remote_contiguous_length = dst.remote_contiguous_length();
    let recovering = dst.recovering();
    let touched_user_data = branch
        .pending_user_data
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    let mut src = branch.core.lock().await;
    // A Rust branch keeps its own compact header. Rebase the fields that are
    // CoreStorage-global before flushing it so the final journalled header does
    // not overwrite unrelated parent user data/hints with values captured when
    // the branch was created.
    src.sync_dependency_metadata_from_parent(
        dst,
        &touched_user_data,
        remote_contiguous_length,
        recovering,
    )
    .await?;
    // Materialize any pending tree/bitfield traces into the branch journal.
    src.flush().await?;
    let delta = src.storage.take_journal_contents();

    // Apply the branch delta and dependency clears exactly once inside one
    // recoverable storage transaction. Earlier code previewed the delta,
    // rolled it back, reloaded the core, and then applied the same writes a
    // second time just to derive packed Data clear offsets. Computing clears
    // against the already-staged transactional state removes that duplicate
    // I/O while preserving a cross-core undo record for SharedAtom::flush().
    let dependency_clears = branch
        .cleared_ranges_snapshot()
        .into_iter()
        .filter_map(|(start, end)| {
            let end = end.min(branch.base_length());
            (start < end).then_some((start, end))
        })
        .collect::<Vec<_>>();

    // Temporarily detach the destination journal instead of deep-cloning it.
    // A journal record can own full data blocks, so snapshotting an unrelated
    // parent journal here can otherwise double its entire retained payload.
    let saved_journal = dst.storage.take_journal_handle();
    if let Err(error) = dst.storage.begin_transaction() {
        dst.storage.restore_journal_handle(saved_journal);
        src.storage.prepend_journal_contents(delta);
        return Err(error);
    }
    let publication = async {
        dst.storage.apply_unjournaled(&delta).await?;
        dst.reload_from_storage().await?;

        if !dependency_clears.is_empty() {
            dst.storage.start_journal();
            for (start, end) in dependency_clears {
                dst.clear(start, end).await?;
            }
            dst.flush().await?;
        }
        Ok::<(), HypercoreError>(())
    }
    .await;

    if let Err(error) = publication {
        let error = rollback_transaction_error(dst, error, "Atomic publication").await;
        dst.storage.restore_journal_handle(saved_journal);
        src.storage.prepend_journal_contents(delta);
        return Err(error);
    }

    let undo = match dst.storage.seal_transaction() {
        Ok(undo) => undo,
        Err(error) => {
            let error = rollback_transaction_error(dst, error, "Atomic publication").await;
            dst.storage.restore_journal_handle(saved_journal);
            src.storage.prepend_journal_contents(delta);
            return Err(error);
        }
    };
    dst.storage.restore_journal_handle(saved_journal);
    drop(src);

    Ok(AppliedAtomicState {
        journal_delta: delta,
        outcome: AppendOutcome {
            length: dst.length(),
            byte_length: dst.encoded_byte_length(),
        },
        published_length: dst.length(),
        published_fork: dst.fork(),
        parent_generation: dst.storage.generation(),
        undo,
    })
}

async fn rollback_atomic_storage_state(
    target: &Arc<Mutex<Hypercore>>,
    branch: &Arc<BranchState>,
    applied: AppliedAtomicState,
) -> Result<(), HypercoreError> {
    let AppliedAtomicState {
        undo,
        journal_delta,
        ..
    } = applied;
    let result = {
        let mut dst = target.lock().await;
        rollback_atomic_storage_state_locked(&mut dst, undo).await
    };
    branch
        .core
        .lock()
        .await
        .storage
        .prepend_journal_contents(journal_delta);
    result
}

async fn rollback_atomic_storage_state_locked(
    dst: &mut Hypercore,
    undo: crate::storage::StorageUndo,
) -> Result<(), HypercoreError> {
    dst.storage.rollback(undo).await?;
    dst.reload_from_storage().await
}

/// Legacy bounded atomic commit. `SharedAtom::flush()` never uses this path;
/// it exists only for the Rust-only `commit(branch, Some(length))` API where a
/// caller explicitly asks to publish a strict prefix of an atomized session.
async fn commit_atomic_prefix(
    target: &Arc<Mutex<Hypercore>>,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
    length: u64,
) -> Result<Option<AppendOutcome>, HypercoreError> {
    let mut dst = target.lock().await;
    let mut src = branch.core.lock().await;
    if length > src.length() {
        return Err(HypercoreError::BadArgument {
            context: format!(
                "Commit length {length} exceeds branch length {}",
                src.length()
            ),
        });
    }
    let base_length = branch.base_length();
    if length < base_length {
        return Ok(None);
    }

    let source_fork = src.fork();
    let overwrite_start = base_length.min(dst.length());
    dst.storage.begin_transaction()?;
    let result = async {
        if dst.length() != overwrite_start || dst.fork() != source_fork {
            dst.truncate_session(
                overwrite_start,
                TruncateOptions {
                    fork: Some(source_fork),
                    key_pair,
                    ..TruncateOptions::default()
                },
                false,
            )
            .await?;
        }

        // This compatibility-only prefix commit still has to materialize blocks
        // because it intentionally publishes only part of an atom. Keep the
        // working set bounded and wrap the whole operation in one recoverable
        // transaction so a later sparse hole/signing/I/O failure cannot leave a
        // partially committed destination.
        let mut next = overwrite_start;
        while next < length {
            let end = (next + 128).min(length);
            let mut blocks = Vec::with_capacity((end - next) as usize);
            for index in next..end {
                let Some(block) = src.get(index).await? else {
                    return Ok::<Option<AppendOutcome>, HypercoreError>(None);
                };
                blocks.push(block);
            }
            dst.append_session(
                &blocks,
                AppendOptions {
                    key_pair,
                    ..AppendOptions::default()
                },
                None,
            )
            .await?;
            next = end;
        }
        Ok(Some(AppendOutcome {
            length: dst.length(),
            byte_length: dst.encoded_byte_length(),
        }))
    }
    .await;

    match result {
        Ok(Some(outcome)) => {
            dst.storage.commit_transaction()?;
            branch.record_committed_base(length);
            Ok(Some(outcome))
        }
        Ok(None) => {
            dst.storage.rollback_transaction().await?;
            dst.reload_from_storage().await?;
            Ok(None)
        }
        Err(error) => {
            Err(rollback_transaction_error(&mut dst, error, "Partial atomic commit").await)
        }
    }
}

async fn commit_atomic_state(
    target: &Arc<Mutex<Hypercore>>,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
    length: Option<u64>,
) -> Result<Option<AppendOutcome>, HypercoreError> {
    if let Some(length) = length {
        return commit_atomic_prefix(target, branch, key_pair, length).await;
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    if branch.native_corestore {
        // Native Corestore atoms already contain the exact logical record
        // mutations in their private View. Publish that transaction directly;
        // replaying a Rust journal into the root would manufacture a second
        // semantic transaction and can diverge from HypercoreStorage Atom.
        let mut dst = target.lock().await;
        let mut src = branch.core.lock().await;
        src.flush().await?;
        let outcome = AppendOutcome {
            length: src.length(),
            byte_length: src.encoded_byte_length(),
        };
        let published_fork = src.fork();
        let prepared = src
            .storage
            .prepared_corestore_transaction()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore atom participant has no staged transaction".into(),
            })?;
        crate::storage::commit_prepared_corestore(std::slice::from_ref(&prepared))?;
        src.storage
            .finalize_corestore_transaction_after_external_commit()?;
        src.storage.begin_transaction()?;
        dst.reload_from_storage().await?;
        let parent_generation = dst.storage.generation();
        drop(src);
        drop(dst);
        branch
            .finish_atomic_epoch(outcome.length, published_fork, parent_generation)
            .await;
        return Ok(Some(outcome));
    }

    let applied = apply_atomic_storage_state(target, branch, key_pair).await?;
    let backend_commit = {
        let mut dst = target.lock().await;
        dst.storage.commit_sealed_backend_transaction()
    };
    if let Err(error) = backend_commit {
        return match rollback_atomic_storage_state(target, branch, applied).await {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Atomic Corestore publication failed ({error}) and rollback also failed ({rollback_error})"
                ),
            }),
        };
    }
    branch
        .finish_atomic_epoch(
            applied.published_length,
            applied.published_fork,
            applied.parent_generation,
        )
        .await;
    Ok(Some(applied.outcome))
}

impl SharedCore {
    /// Install the private Corestore session-registry tracker on this handle.
    ///
    /// Descendant Hypercore sessions inherit this tracker automatically. It is
    /// deliberately separate from `ongc`, matching JS's shared `sessions`
    /// membership which remains effective even when a child overrides `ongc`.
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn install_corestore_session_tracker(
        &self,
        on_open: impl Fn(SharedCore) + Send + Sync + 'static,
        on_close: impl Fn() + Send + Sync + 'static,
    ) {
        let tracker = CorestoreSessionTracker {
            on_open: Arc::new(on_open),
            on_close: Arc::new(on_close),
        };
        *self
            .local
            .corestore_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tracker.clone());
        self.local
            .corestore_tracker_closed
            .store(false, Ordering::Release);
        tracker.opened(self.clone());
    }

    /// Create a shared session root from a [`Hypercore`].
    pub fn from_hypercore(core: Hypercore) -> Self {
        core.into()
    }

    async fn enqueue_replication(&self, messages: impl IntoIterator<Item = (PeerId, WireMessage)>) {
        let messages = messages.into_iter().collect::<Vec<_>>();
        for (peer, message) in &messages {
            if let WireMessage::Data(data) = message
                && let Some(block) = data.block.as_ref()
                && let Some(value) = block.value.as_ref()
            {
                let byte_length = value.len() as u64;
                self.family.record_transfer(true, block.index, byte_length);
                self.family
                    .broadcast_transfer(true, block.index, byte_length, *peer)
                    .await;
            }
        }
        self.family
            .replication_outgoing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(messages);
    }

    async fn notify_default_append(&self, start: u64, length: u64) {
        if self.kind != SessionKind::Default || length == 0 {
            return;
        }
        let root = self.family.root.lock().await;
        let mut replicator = self.family.replicator.lock().await;
        let mut outgoing = replicator.on_local_upgrade(&root);
        outgoing.extend(replicator.on_local_range(&root, start, length, false));
        drop(replicator);
        drop(root);
        self.enqueue_replication(outgoing).await;
    }

    async fn notify_default_clear(&self, start: u64, length: u64) {
        if self.kind != SessionKind::Default || length == 0 {
            return;
        }
        let root = self.family.root.lock().await;
        let outgoing = self
            .family
            .replicator
            .lock()
            .await
            .on_local_range(&root, start, length, true);
        drop(root);
        self.enqueue_replication(outgoing).await;
    }

    async fn notify_default_truncate(&self, new_length: u64, truncated: u64) {
        if self.kind != SessionKind::Default {
            return;
        }
        let root = self.family.root.lock().await;
        let outgoing = self
            .family
            .replicator
            .lock()
            .await
            .on_local_truncate(&root, new_length, truncated);
        drop(root);
        self.enqueue_replication(outgoing).await;
    }

    async fn schedule_replication(&self) -> Result<(), HypercoreError> {
        let mut root = self.family.root.lock().await;
        let mut replicator = self.family.replicator.lock().await;
        let outgoing = replicator.schedule(&mut root).await?;
        drop(replicator);
        drop(root);
        self.enqueue_replication(outgoing).await;
        Ok(())
    }

    pub(crate) fn register_download_range_now(
        &self,
        start: u64,
        end: Option<u64>,
        linear: bool,
        blocks: Option<Vec<u64>>,
        context: Option<&RequestContext>,
    ) -> Result<RangeRef, HypercoreError> {
        // Hypercore JS Download._open() only waits for the session's original
        // opening promise, then attaches the range through the retained shared
        // Core replicator. Closing one child does not prevent creating a new
        // range while another strong session keeps that Core alive.
        if self.family.closing.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            });
        }
        let id = self
            .family
            .ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .attach(start, end, linear, blocks);
        let range = RangeRef::new(id, &self.family.ranges);
        if let Err(error) = context
            .unwrap_or(&self.local.active_requests)
            .track_range(&range)
        {
            drop(range);
            return Err(error);
        }
        Ok(range)
    }

    pub(crate) async fn register_download_range(
        &self,
        start: u64,
        end: Option<u64>,
        linear: bool,
        blocks: Option<Vec<u64>>,
        context: Option<&RequestContext>,
    ) -> Result<RangeRef, HypercoreError> {
        let range = self.register_download_range_now(start, end, linear, blocks, context)?;
        if let Err(error) = self.schedule_replication().await {
            drop(range);
            return Err(error);
        }
        Ok(range)
    }

    pub(crate) async fn reschedule_replication(&self) -> Result<(), HypercoreError> {
        self.schedule_replication().await
    }

    #[cfg(test)]
    pub(crate) fn registered_download_ranges(&self) -> usize {
        self.family
            .ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Create and attach an owned Hypercore Protomux channel. The returned
    /// bytes are the local `hypercore/alpha` open frame; subsequent transport
    /// packets should be passed to [`ProtocolChannel::receive`].
    pub async fn create_protocol_channel(
        &self,
        channel_id: u64,
        is_initiator: bool,
        handshake_hash: [u8; 64],
    ) -> Result<(ProtocolChannel, Vec<u8>), HypercoreError> {
        if channel_id == 0 {
            return Err(HypercoreError::BadArgument {
                context: "Protomux channel id zero is reserved".into(),
            });
        }
        let discovery_key = self.discovery_key().await?;
        let (peer, handshake) = self
            .add_replication_peer(is_initiator, handshake_hash)
            .await?;
        let open = match Frame::open(
            channel_id,
            "hypercore/alpha",
            Some(&discovery_key),
            &handshake,
        ) {
            Ok(open) => open,
            Err(error) => {
                let _ = self.remove_replication_peer(peer).await;
                return Err(error.into());
            }
        };
        Ok((
            ProtocolChannel {
                core: self.clone(),
                peer,
                channel_id,
                remote_channel_id: AtomicU64::new(0),
                discovery_key,
                closed: AtomicBool::new(false),
            },
            open,
        ))
    }

    /// Attach one Hypercore replication channel to the shared core.
    ///
    /// The caller owns transport I/O. Send the returned handshake through the
    /// channel handshake and drain [`SharedCore::replication_outgoing`] for the
    /// initial sync and any immediately schedulable requests.
    pub async fn add_replication_peer(
        &self,
        is_initiator: bool,
        handshake_hash: [u8; 64],
    ) -> Result<(PeerId, WireHandshake), HypercoreError> {
        // JS `replicate()` attaches directly to `this.core.replicator` after the
        // session's original opening promise settles. A closed child can thus
        // attach transport while another strong session keeps the Core alive.
        if self.family.closing.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            });
        }
        let mut root = self.family.root.lock().await;
        let mut replicator = self.family.replicator.lock().await;
        let (id, handshake, sync) = replicator.add_peer(&root, is_initiator, handshake_hash);
        let mut outgoing = Vec::new();
        if let Some(sync) = sync {
            outgoing.push((id, sync));
        }
        outgoing.extend(replicator.schedule(&mut root).await?);
        drop(replicator);
        drop(root);
        self.enqueue_replication(outgoing).await;
        Ok((id, handshake))
    }

    /// Authenticate the remote handshake for an attached peer and schedule
    /// retained high-level requests against it.
    pub async fn accept_replication_handshake(
        &self,
        peer: PeerId,
        handshake: &WireHandshake,
    ) -> Result<(), HypercoreError> {
        if self.family.closing.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            });
        }
        let (repair_fork, repair_length) = {
            let state = self.state.lock().await;
            (state.fork(), state.length())
        };
        let (newly_opened, repair_requests) = {
            let root = self.family.root.lock().await;
            let mut replicator = self.family.replicator.lock().await;
            let was_open = replicator.peer_opened(peer);
            let opened = replicator.accept_handshake(&root, peer, handshake)?;
            let newly_opened = !was_open && replicator.peer_opened(peer);
            let repair_requests = if newly_opened
                && root.repair_mode()
                && self.family.auto_repair_probes.load(Ordering::Acquire)
            {
                replicator.repair_tree_node_requests(repair_fork, repair_length)
            } else {
                Vec::new()
            };
            drop(replicator);
            self.enqueue_replication(opened.into_iter().map(|message| (peer, message)))
                .await;
            (newly_opened, repair_requests)
        };
        if newly_opened {
            self.family.configure_extension_peer(peer);
            self.family.broadcast_all(HypercoreEvent::PeerAdd { peer });
        }
        self.enqueue_replication(repair_requests).await;
        self.schedule_replication().await
    }

    /// Feed one decoded Hypercore channel message to the high-level
    /// Replicator. Returned events are observations for the application; wire
    /// responses and newly scheduled requests are queued for
    /// [`SharedCore::replication_outgoing`].
    pub async fn replication_message(
        &self,
        peer: PeerId,
        message: WireMessage,
    ) -> Result<Vec<PeerEvent>, HypercoreError> {
        // Hypercore 11.35.4 stops draining requests, push work, ranges, and
        // background updates as soon as Core.close() starts. Our scheduler is
        // synchronous rather than queue-driven, so dropping every late frame
        // at the family closing boundary is the equivalent behavior: no new
        // proof/storage work and no non-critical close-race error escapes to
        // the transport.
        if self.family.closing.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        // Transport belongs to the retained Core replicator, not to the
        // session-local opened bit. This permits a channel attached through a
        // now-closed child to keep driving the still-live family, as in JS.
        let received_data = match &message {
            WireMessage::Data(data) => Some(data.clone()),
            _ => None,
        };
        let received_payload = match &message {
            WireMessage::Data(data) => data.block.as_ref().and_then(|block| {
                block
                    .value
                    .as_ref()
                    .map(|value| (block.index, value.len() as u64))
            }),
            _ => None,
        };
        let mut root = self.family.root.lock().await;
        let before_length = root.length();
        let before_remote_contiguous = root.remote_contiguous_hint();
        let had_manifest = root.manifest().is_some();
        let mut replicator = self.family.replicator.lock().await;
        let mut step = replicator.on_message(&mut root, peer, message).await?;
        let conflict_outgoing = if step
            .events
            .iter()
            .any(|event| matches!(event, PeerEvent::Conflict { .. }))
        {
            replicator.conflict_responses(&mut root).await?
        } else {
            Vec::new()
        };
        let terminal_error = step.terminal_error.take();
        let repair_outcome = if let Some(proof) = step.repair.take() {
            let proof = Arc::new(proof);
            // Hypercore 11 emits `repairing` from Core._repairTreeNodes before
            // verification or persistence starts. Keep the same proof allocation for
            // the matching `repaired` event.
            self.family.broadcast_all(HypercoreEvent::Repairing {
                proof: Arc::clone(&proof),
            });
            let repaired = root.repair_local_conflict_prefix(&proof).await?;
            replicator.finish_repair(repaired);
            Some((proof, repaired))
        } else {
            None
        };
        let scheduled = if terminal_error.is_none() {
            replicator.schedule(&mut root).await?
        } else {
            Vec::new()
        };
        let after_length = root.length();
        let after_fork = root.fork();
        let after_remote_contiguous = root.remote_contiguous_hint();
        let learned_manifest = !had_manifest && root.manifest().is_some();
        drop(replicator);
        drop(root);

        let conflict = step.events.iter().find_map(|event| match event {
            PeerEvent::Conflict {
                length,
                fork,
                proof,
            } => Some((*length, *fork, Arc::new(proof.clone()))),
            _ => None,
        });
        if let Some((length, fork, proof)) = conflict {
            // Drop ordinary scheduler traffic; pinned Hypercore sends only the
            // final local request-id-zero conflict proof before closing channels.
            self.family
                .replication_outgoing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            self.enqueue_replication(conflict_outgoing).await;
            self.family.broadcast_all(HypercoreEvent::Conflict {
                length,
                fork,
                proof,
            });
            self.family.close_after_conflict().await;
            return Ok(step.events);
        }

        if let Some(response) = received_data {
            for event in &step.events {
                if let PeerEvent::InvalidData { request, error } = event {
                    self.family
                        .broadcast_all(HypercoreEvent::VerificationError {
                            error: error.clone(),
                            request: *request,
                            response: response.clone(),
                            peer,
                        });
                }
            }
        }
        for event in &step.events {
            if let PeerEvent::InvalidRequest { request, error } = event {
                self.family.broadcast_all(HypercoreEvent::InvalidRequest {
                    error: error.clone(),
                    request: request.clone(),
                    peer,
                });
            }
        }
        if let Some(error) = terminal_error {
            return Err(error);
        }

        if let Some((index, bytes)) = received_payload
            && step
                .events
                .iter()
                .any(|event| matches!(event, PeerEvent::Data { applied: true, .. }))
        {
            self.family.record_transfer(false, index, bytes);
            self.family
                .broadcast_transfer(false, index, bytes, peer)
                .await;
        }
        if let Some((ancestors, _)) = step.reorg_truncate {
            self.family.broadcast_state(
                &self.family.root,
                HypercoreEvent::Truncate {
                    ancestors,
                    fork: after_fork,
                },
            );
        } else if after_length > before_length {
            self.family
                .broadcast_state(&self.family.root, HypercoreEvent::Append);
        }
        if after_remote_contiguous != before_remote_contiguous {
            self.family
                .broadcast_all(HypercoreEvent::RemoteContiguousLength {
                    length: after_remote_contiguous,
                });
        }
        if learned_manifest {
            self.family.broadcast_all(HypercoreEvent::Manifest);
        }
        if let Some((proof, repaired)) = repair_outcome {
            if repaired {
                // JS's repair-mode session installs a `peer-add` handler and removes
                // it on `repaired`. Keep `_repairMode` semantics intact while preventing
                // future peers from receiving redundant automatic repair probes.
                self.family
                    .auto_repair_probes
                    .store(false, Ordering::Release);
                self.family
                    .broadcast_all(HypercoreEvent::Repaired { proof });
            } else {
                self.family.broadcast_all(HypercoreEvent::RepairFailed);
            }
        }
        self.enqueue_replication(step.outgoing).await;
        self.enqueue_replication(scheduled).await;
        for event in &step.events {
            let PeerEvent::Extension(extension) = event else {
                continue;
            };
            if let Some(callback) = self.family.extension_callback(peer, &extension.name) {
                callback.call(extension.message.clone(), peer);
            }
        }
        Ok(step.events)
    }

    /// Register or replace a raw Hypercore extension handler on this session.
    pub fn register_extension(
        &self,
        name: impl Into<String>,
        on_message: Option<ExtensionHandler>,
    ) -> Result<Extension, HypercoreError> {
        self.ensure_open()?;
        let name = name.into();
        // JS accepts the empty string as an extension Map key. On a fresh peer
        // an empty wire name resolves through the initial lastExtensionRecv="".
        let callback = on_message;
        let mut extensions = self
            .local
            .extensions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (id, binding) = if let Some(existing) = extensions.get_mut(&name) {
            existing.on_message = callback;
            (existing.id, Arc::clone(&existing.binding))
        } else {
            let id = self
                .local
                .next_extension_id
                .fetch_add(1, Ordering::AcqRel)
                .max(1);
            let binding = Arc::new(StdMutex::new(ExtensionBinding {
                family: Arc::downgrade(&self.family),
                local: Arc::downgrade(&self.local),
            }));
            extensions.insert(
                name.clone(),
                SessionExtensionState {
                    id,
                    on_message: callback,
                    binding: Arc::clone(&binding),
                },
            );
            (id, binding)
        };
        drop(extensions);
        self.family.update_extension_route(&self.local, &name, id);
        Ok(Extension { binding, name, id })
    }

    /// Remove an attached peer. Any logical request it owned remains pending
    /// and is reassigned to another peer when possible.
    pub async fn remove_replication_peer(&self, peer: PeerId) -> Result<bool, HypercoreError> {
        let (removed, was_open) = {
            let mut replicator = self.family.replicator.lock().await;
            let was_open = replicator.peer_opened(peer);
            (replicator.remove_peer(peer), was_open)
        };
        if removed {
            self.family.remove_extension_peer(peer);
            if was_open {
                self.family
                    .broadcast_all(HypercoreEvent::PeerRemove { peer });
            }
            self.schedule_replication().await?;
        }
        Ok(removed)
    }

    /// Update transport quality used to bound this peer's inflight window.
    pub async fn set_replication_transport_metrics(
        &self,
        peer: PeerId,
        udx: bool,
        rtt_ms: u64,
    ) -> Result<(), HypercoreError> {
        self.family
            .replicator
            .lock()
            .await
            .set_transport_metrics(peer, udx, rtt_ms)?;
        self.schedule_replication().await
    }

    /// Change the default per-peer replication inflight window at runtime.
    pub async fn set_replication_inflight_range(
        &self,
        min: usize,
        max: usize,
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.family
            .replicator
            .lock()
            .await
            .set_inflight_range(min, max);
        self.schedule_replication().await
    }

    /// Enable or disable unsolicited proof pushes and immediately publish the
    /// updated Sync policy to opened peers.
    pub async fn set_replication_allow_push(&self, allow_push: bool) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let root = self.family.root.lock().await;
        let outgoing = self
            .family
            .replicator
            .lock()
            .await
            .set_allow_push(&root, allow_push);
        drop(root);
        self.enqueue_replication(outgoing).await;
        Ok(())
    }

    /// Push one locally available block to all opened peers that negotiated
    /// unsolicited pushes.
    pub async fn replication_push(&self, index: u64) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let mut root = self.family.root.lock().await;
        let outgoing = self
            .family
            .replicator
            .lock()
            .await
            .push(&mut root, index)
            .await?;
        drop(root);
        self.enqueue_replication(outgoing).await;
        Ok(())
    }

    /// Drain wire messages produced by the high-level Replicator.
    pub fn replication_outgoing(&self) -> Vec<(PeerId, WireMessage)> {
        self.family
            .replication_outgoing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect::<Vec<_>>()
    }

    /// Drain only messages belonging to one attached peer. Multi-transport
    /// callers should use this instead of racing on the all-peers queue.
    pub fn replication_outgoing_for(&self, peer: PeerId) -> Vec<WireMessage> {
        let mut queue = self
            .family
            .replication_outgoing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut keep = VecDeque::with_capacity(queue.len());
        let mut outgoing = Vec::new();
        while let Some((id, message)) = queue.pop_front() {
            if id == peer {
                outgoing.push(message);
            } else {
                keep.push_back((id, message));
            }
        }
        *queue = keep;
        drop(queue);
        outgoing
    }

    /// Snapshot high-level replication scheduler counters.
    pub async fn replication_stats(&self) -> ReplicatorStats {
        self.family.replicator.lock().await.stats()
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_runtime_id(&self) -> usize {
        Arc::as_ptr(&self.family) as usize
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_downloading_snapshot(&self) -> (bool, u64) {
        let state = self.family.downloading_state.load(Ordering::Acquire);
        (state & 1 != 0, state >> 1)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) async fn refresh_corestore_downloading_snapshot(&self) -> (bool, u64) {
        let downloading = self.family.replicator.lock().await.corestore_downloading();
        self.publish_downloading_state(downloading);
        self.corestore_downloading_snapshot()
    }

    fn publish_downloading_state(&self, downloading: bool) {
        let mut state = self.family.downloading_state.load(Ordering::Acquire);
        loop {
            let previous = state & 1 != 0;
            if previous == downloading {
                return;
            }
            let generation = (state >> 1) + u64::from(!previous && downloading);
            let next = (generation << 1) | u64::from(downloading);
            match self.family.downloading_state.compare_exchange_weak(
                state,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => state = actual,
            }
        }
    }

    /// Snapshot payload transfer counters across all sessions of this core.
    pub fn replication_transfer_stats(&self) -> ReplicationTransferStats {
        ReplicationTransferStats {
            uploaded_blocks: self.family.transfer_uploaded_blocks.load(Ordering::Acquire),
            uploaded_bytes: self.family.transfer_uploaded_bytes.load(Ordering::Acquire),
            downloaded_blocks: self
                .family
                .transfer_downloaded_blocks
                .load(Ordering::Acquire),
            downloaded_bytes: self
                .family
                .transfer_downloaded_bytes
                .load(Ordering::Acquire),
        }
    }

    /// Monitor payload traffic for a half-open block range. The monitor uses
    /// constant memory and is automatically detached when all handles drop.
    pub fn monitor_replication_range(&self, start: u64, end: u64) -> ReplicationTransferMonitor {
        let counters = Arc::new(TransferMonitorCounters {
            start,
            end: end.max(start),
            uploaded_blocks: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            downloaded_blocks: AtomicU64::new(0),
            downloaded_bytes: AtomicU64::new(0),
        });
        let mut monitors = self
            .family
            .transfer_monitors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        monitors.retain(|weak| weak.strong_count() != 0);
        monitors.push(Arc::downgrade(&counters));
        ReplicationTransferMonitor { counters }
    }

    /// Return whether this session handle has been closed.
    pub fn closed(&self) -> bool {
        self.local.closed.load(Ordering::Acquire)
    }

    /// Hypercore JS `opened` property. `SharedCore` instances are born ready,
    /// so this remains true until this particular session is closed.
    pub fn opened(&self) -> bool {
        !self.closed()
    }

    /// Number of `get()` calls on this session that actually entered remote
    /// waiting. Hypercore JS exposes this as a monotonic public counter.
    pub fn waits(&self) -> u64 {
        self.local.waits.load(Ordering::Acquire)
    }

    /// Whether this session was opened as a writable exclusive session.
    ///
    /// Hypercore JS retains the public `exclusive` flag after close. Explicitly
    /// read-only sessions never enter the exclusive queue and keep this false.
    pub fn exclusive(&self) -> bool {
        self.local.exclusive.load(Ordering::Acquire)
    }

    /// Wait for initial opening to complete.
    ///
    /// `SharedCore` is only constructed from an already-open `Hypercore`, so this
    /// is an immediately-ready compatibility facade for Hypercore JS `ready()`.
    /// Like the JS opening promise, it remains successfully awaitable after close.
    pub async fn ready(&self) -> Result<(), HypercoreError> {
        Ok(())
    }

    /// Stable z-base32-style id for this Hypercore public key.
    pub fn id(&self) -> &str {
        &self.family.core_id
    }

    /// Return the opaque application cache shared by this Core family.
    ///
    /// Pinned Hypercore exposes `null` from a closed session even while another
    /// session keeps the underlying Core alive.
    pub fn global_cache(&self) -> Option<GlobalCache> {
        if self.closed() {
            None
        } else {
            self.family.global_cache.clone()
        }
    }

    /// Whether this session can still be read.
    pub fn readable(&self) -> bool {
        !self.closed() && !self.family.closing.load(Ordering::Acquire)
    }

    /// Public Hypercore key.
    pub async fn key(&self) -> Result<[u8; 32], HypercoreError> {
        Ok(*self.state.lock().await.key())
    }

    /// Discovery key used by replication discovery.
    pub async fn discovery_key(&self) -> Result<[u8; 32], HypercoreError> {
        Ok(self.state.lock().await.discovery_key())
    }

    /// Current authentication manifest. Hypercore JS exposes `this.core.manifest`,
    /// so every session reads the shared default Core rather than a branch copy.
    pub async fn manifest(&self) -> Result<Option<crate::Manifest>, HypercoreError> {
        Ok(self.family.root.lock().await.manifest().cloned())
    }

    /// Canonical encoded manifest bytes from the shared default Core.
    pub async fn manifest_raw(&self) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.family.root.lock().await.manifest_raw()
    }

    /// Current authenticated fork.
    pub async fn fork(&self) -> Result<u64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        Ok(self.state.lock().await.fork())
    }

    async fn encryption_context(&self) -> Result<EncryptionContext, HypercoreError> {
        self.ensure_open()?;
        let core = self.family.root.lock().await;
        Ok(EncryptionContext {
            key: *core.key(),
            compat: core.compat(),
        })
    }

    fn encryption_mode(&self) -> SessionEncryption {
        self.local
            .encryption
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn builtin_encryption_snapshot(
        &self,
        encryption: &Arc<StdMutex<crate::crypto::DefaultEncryption>>,
    ) -> crate::crypto::DefaultEncryption {
        let (key, compat) = {
            let core = self.family.root.lock().await;
            (*core.key(), core.compat())
        };
        let mut encryption = encryption
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        encryption.reload(&key, compat);
        encryption.clone()
    }

    /// Replace this session's encryption provider. `None` explicitly disables
    /// inherited/default encryption for this session and its future children.
    pub fn set_encryption(
        &self,
        provider: Option<Arc<dyn EncryptionProvider>>,
    ) -> Result<(), HypercoreError> {
        // Hypercore JS keeps encryption as session-local configuration and permits
        // changing it after close; `setEncryption()` only awaits the already-settled
        // opening promise and does not reject a closed session.
        *self
            .local
            .encryption
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = match provider {
            Some(provider) => SessionEncryption::Custom(provider),
            None => SessionEncryption::Disabled,
        };
        Ok(())
    }

    /// Replace this session's encryption with Hypercore's built-in provider,
    /// deriving the block key from an application encryption key. The provider
    /// is session-local and inherited by future child sessions, matching
    /// JavaScript `setEncryptionKey(key)`.
    pub async fn set_encryption_key(&self, key: [u8; 32]) -> Result<(), HypercoreError> {
        self.set_builtin_encryption_key(key, false).await
    }

    /// Replace this session's encryption with Hypercore's built-in provider
    /// using an already-derived block key, matching
    /// JavaScript `setEncryptionKey(key, { block: true })`.
    pub async fn set_block_encryption_key(&self, key: [u8; 32]) -> Result<(), HypercoreError> {
        self.set_builtin_encryption_key(key, true).await
    }

    async fn set_builtin_encryption_key(
        &self,
        key: [u8; 32],
        direct_block_key: bool,
    ) -> Result<(), HypercoreError> {
        // Keep the same post-close mutability as JS `setEncryptionKey()`. The
        // authenticated key/compat mode remain readable from the retained state.
        let encryption = {
            let core = self.family.root.lock().await;
            crate::crypto::DefaultEncryption::new_with_profile(
                key,
                core.key(),
                direct_block_key,
                core.compat(),
                core.compatibility_profile(),
            )
        };
        *self
            .local
            .encryption
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            SessionEncryption::Builtin(Arc::new(StdMutex::new(encryption)));
        Ok(())
    }

    /// Resume inheriting the core's built-in encryption provider.
    pub fn inherit_encryption(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        *self
            .local
            .encryption
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = SessionEncryption::Inherit;
        Ok(())
    }

    /// Replace or clear the session-level read-sequence callback.
    ///
    /// This makes Hypercore JS's documented constructor/session `onseq` hook
    /// configurable on an already-created Rust root as well as child sessions.
    /// Future child sessions inherit the current hook.
    pub fn set_onseq(&self, hook: Option<SessionHook>) {
        *self
            .local
            .onseq
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// Replace or clear the session-level missing-data wait callback.
    /// Future child sessions inherit the current hook.
    pub fn set_onwait(&self, hook: Option<SessionHook>) {
        *self
            .local
            .onwait
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// Replace or clear this session's value codec. Like pinned Hypercore JS,
    /// child sessions start with the constructor default unless they explicitly
    /// provide `SessionOptions::value_encoding`.
    pub fn set_value_encoding(
        &self,
        encoding: Option<Arc<dyn ValueEncoding>>,
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        *self
            .local
            .value_encoding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = encoding;
        Ok(())
    }

    /// Replace or clear the whole-batch append encoder.
    pub fn set_batch_encoding(
        &self,
        encoding: Option<Arc<dyn BatchEncoding>>,
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        *self
            .local
            .encode_batch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = encoding;
        Ok(())
    }

    /// Per-block encryption padding for this session state.
    pub async fn padding(&self) -> Result<u64, HypercoreError> {
        match self.encryption_mode() {
            SessionEncryption::Inherit => {
                let encrypted = self.state.lock().await.encryption_configuration().is_some();
                let has_manifest = self.family.root.lock().await.manifest().is_some();
                Ok(if encrypted && has_manifest {
                    crate::crypto::DefaultEncryption::PADDING as u64
                } else {
                    0
                })
            }
            SessionEncryption::Disabled => Ok(0),
            SessionEncryption::Builtin(_) => {
                if self.family.root.lock().await.manifest().is_none() {
                    Ok(0)
                } else {
                    Ok(crate::crypto::DefaultEncryption::PADDING as u64)
                }
            }
            SessionEncryption::Custom(provider) => {
                let context = {
                    let core = self.family.root.lock().await;
                    if core.manifest().is_none() {
                        return Ok(0);
                    }
                    EncryptionContext {
                        key: *core.key(),
                        compat: core.compat(),
                    }
                };
                // JS passes the session's public `length` to padding(). Named
                // snapshot handles therefore keep using their frozen length even
                // while the backing named SessionState continues to advance.
                let index = self.length().await?;
                Ok(provider.padding(context, index) as u64)
            }
        }
    }

    /// Contiguous local availability prefix for the default shared core.
    ///
    /// Hypercore JS deliberately reads `this.core.state` here rather than the
    /// calling session state, so named, atomic, and snapshot sessions expose
    /// the same contiguous prefix as the default core.
    pub async fn contiguous_length(&self) -> Result<u64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        Ok(self.family.root.lock().await.contiguous_length())
    }

    /// Hypercore 11.35.4 currently exposes `contiguousByteLength` as a
    /// placeholder getter that always returns zero, including after close.
    pub async fn contiguous_byte_length(&self) -> Result<u64, HypercoreError> {
        Ok(0)
    }

    /// Subscribe to JS-visible session/core events.
    pub fn subscribe_events(&self) -> HypercoreEventReceiver {
        if !self.closed() {
            self.family.ensure_extension_monitor(&self.local);
        }
        let (sender, live) = unbounded();
        let mut subscribers = self
            .local
            .event_subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.local.closed.load(Ordering::Acquire) {
            let _ = sender.unbounded_send(HypercoreEvent::Close);
        } else {
            subscribers.push(sender);
        }
        drop(subscribers);
        HypercoreEventReceiver { live }
    }

    /// Currently attached replication peers.
    pub async fn peers(&self) -> Vec<PeerId> {
        if self.closed() {
            return Vec::new();
        }
        self.family.replicator.lock().await.peer_ids()
    }

    /// Rust-only per-core recovery-peer override using local attached-peer identifiers.
    ///
    /// For Hypercore JS `Hypercore.setRecoveryPeers()` semantics, use the module-level
    /// [`set_recovery_peers`] function, which filters by authenticated remote Noise keys.
    pub fn set_recovery_peers(&self, peers: impl IntoIterator<Item = PeerId>) {
        *self
            .family
            .recovery_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(peers.into_iter().collect());
    }

    /// Restore the default recovery policy where every attached peer participates.
    pub fn clear_recovery_peers(&self) {
        *self
            .family
            .recovery_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Associate an attached replication channel with its authenticated remote Noise key.
    ///
    /// Transport integrations should call this once the outer Noise/SecretStream handshake
    /// has established the remote identity. Recovery-peer filtering in pinned Hypercore
    /// 11.35.2 compares `peer.remotePublicKey` against the process-global allow-list.
    pub async fn set_replication_remote_public_key(
        &self,
        peer: PeerId,
        remote_public_key: [u8; 32],
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.family
            .replicator
            .lock()
            .await
            .set_peer_remote_public_key(peer, remote_public_key)
    }

    /// Return whether this session is weak and therefore does not keep the core alive.
    pub const fn weak(&self) -> bool {
        self.weak
    }

    /// Return the session-local missing-data wait policy.
    pub const fn wait(&self) -> bool {
        self.wait
    }

    /// Return the session-local timeout in milliseconds.
    pub const fn timeout(&self) -> u64 {
        self.timeout_ms
    }

    /// Return the session-local active state.
    pub fn active(&self) -> bool {
        self.local.active.load(Ordering::Acquire)
    }

    async fn sync_root_active(&self) {
        let mut root = self.family.root.lock().await;
        let active_sessions = {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.family.closing.load(Ordering::Acquire) {
                0
            } else {
                self.family
                    .replication_active_sessions
                    .load(Ordering::Acquire)
            }
        };
        let active = active_sessions != 0;
        root.set_active(active);
        let (outgoing, downloading) = {
            let mut replicator = self.family.replicator.lock().await;
            let outgoing = replicator.update_activity(&root, active_sessions);
            (outgoing, replicator.corestore_downloading())
        };
        self.publish_downloading_state(downloading);
        drop(root);
        self.enqueue_replication(outgoing).await;
    }

    /// Enable or disable this session's contribution to replication activity.
    pub async fn set_active(&self, active: bool) -> Result<(), HypercoreError> {
        {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // JS `setActive()` is a no-op once closing has started rather than a
            // SESSION_CLOSED error. Preserve the previous local active bit too.
            if self.closed() || self.family.closing.load(Ordering::Acquire) {
                return Ok(());
            }
            let previous = self.local.active.swap(active, Ordering::AcqRel);
            if previous == active {
                return Ok(());
            }
            if active {
                self.family
                    .replication_active_sessions
                    .fetch_add(1, Ordering::AcqRel);
            } else {
                let _ = decrement_nonzero(&self.family.replication_active_sessions);
            }
        }
        self.sync_root_active().await;
        Ok(())
    }

    /// Mark peer discovery as active until the returned guard is dropped.
    pub fn finding_peers(&self) -> FindingPeers {
        let active = {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.closed() || self.family.closing.load(Ordering::Acquire) {
                false
            } else {
                self.local.finding_peers.fetch_add(1, Ordering::AcqRel);
                self.family.finding_peers.fetch_add(1, Ordering::AcqRel);
                true
            }
        };
        FindingPeers {
            family: Arc::downgrade(&self.family),
            local: Arc::downgrade(&self.local),
            active,
        }
    }

    /// Return whether this session permits mutation.
    pub fn writable(&self) -> bool {
        !self.closed()
            && !self.family.closing.load(Ordering::Acquire)
            && self.local.writable.load(Ordering::Acquire)
    }

    /// Return this session's current signing key pair. New sessions first use
    /// the core header key pair and only fall back to the parent's current
    /// session-local key pair when the core has none, matching Hypercore JS.
    pub fn key_pair(&self) -> Option<PartialKeypair> {
        self.local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replace this session's signing key pair without changing the shared core identity.
    /// A matching key pair can promote a manifestless compat core on its next append,
    /// matching Hypercore JS `setKeyPair()`.
    pub fn set_key_pair(&self, key_pair: Option<PartialKeypair>) -> Result<(), HypercoreError> {
        *self
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = key_pair;
        Ok(())
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) async fn set_group_update_hook(&self, hook: Option<crate::core::GroupUpdateHook>) {
        self.family.root.lock().await.set_group_update_hook(hook);
    }

    /// Return the persistent Corestore-style group associated with this core family.
    pub async fn group(&self) -> Result<Option<[u8; 32]>, HypercoreError> {
        self.ensure_open()?;
        Ok(self.family.root.lock().await.group())
    }

    /// Register the underlying core with a persistent group.
    ///
    /// Group membership is core-wide in Hypercore JS, so named, atomic and
    /// snapshot handles all route this operation to the default/root state.
    pub async fn set_group(&self, group: [u8; 32]) -> Result<(), HypercoreError> {
        // JS only waits for initial opening here. A closed child can still route
        // the mutation through a live shared Core retained by another session.
        self.family.root.lock().await.set_group(group).await
    }

    /// JavaScript `core.core.activeSessions`: number of live non-weak sessions.
    ///
    /// This is independent of the session-local `active` replication flag. A
    /// non-weak `{ active: false }` session still counts, while a weak
    /// `{ active: true }` session does not.
    pub fn active_sessions(&self) -> usize {
        self.family.js_active_sessions.load(Ordering::Acquire)
    }

    /// Number of sessions currently contributing to replication activity.
    pub fn replication_active_sessions(&self) -> usize {
        self.family
            .replication_active_sessions
            .load(Ordering::Acquire)
    }

    /// Exclude an implementation-only Corestore ownership root from the JS
    /// session count. Corestore JS stores the underlying `Core` separately from
    /// the Hypercore sessions returned by `get()`.
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn exclude_corestore_owner_from_active_sessions(&self) {
        let _lifecycle = self
            .family
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .local
            .counts_as_js_session
            .swap(false, Ordering::AcqRel)
        {
            let _ = decrement_nonzero(&self.family.js_active_sessions);
        }
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn idle_for_corestore_gc(&self) -> bool {
        // The Corestore-owned hidden root is one strong session. Any additional
        // strong session created from a watch callback or other direct SharedCore
        // access must keep the underlying Core alive just like Hypercore's
        // Core.hasSession() prevents CoreTracker GC. Weak sessions deliberately do
        // not block GC and are closed when the hidden root is retired.
        if self.family.strong_sessions.load(Ordering::Acquire) > 1 {
            return false;
        }
        let Some(_root) = self.family.root.try_lock() else {
            return false;
        };
        let Some(replicator) = self.family.replicator.try_lock() else {
            return false;
        };
        replicator.idle_for_corestore_gc()
    }

    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed() || self.family.closing.load(Ordering::Acquire) {
            Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            })
        } else {
            Ok(())
        }
    }

    fn snapshot_compat_length(&self) -> Option<u64> {
        self.snapshot_compat_length
            .as_ref()
            .map(|length| length.load(Ordering::Acquire))
    }

    /// Whether this session was opened with snapshot semantics. Like the JS
    /// `snapshotted` property, this remains true after the handle closes.
    pub fn snapshotted(&self) -> bool {
        self.snapshot_compat_length.is_some()
    }

    fn dependency_parent_for_index(&self, index: u64) -> Option<Arc<Mutex<Hypercore>>> {
        let branch = self.branch.as_ref()?;
        if self.kind != SessionKind::Atomic && self.kind != SessionKind::Named {
            return None;
        }
        if branch.native_corestore {
            return None;
        }
        if self.kind == SessionKind::Named && index >= branch.base_length() {
            return None;
        }
        if branch.is_cleared(index) {
            return None;
        }
        branch.dependency_parent.as_ref()?.upgrade()
    }

    async fn effective_branch_state(&self) -> Result<Option<Hypercore>, HypercoreError> {
        if self.kind != SessionKind::Atomic && self.kind != SessionKind::Named {
            return Ok(None);
        }
        let Some(branch) = self.branch.as_ref() else {
            return Ok(None);
        };
        if branch.native_corestore {
            return Ok(None);
        }
        let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade) else {
            return Ok(None);
        };

        let mut parent = parent.lock().await;
        let mut effective = parent.dependency_branch_copy(None).await?;
        drop(parent);
        if self.kind == SessionKind::Atomic {
            effective = materialize_atomic_view(effective, branch, false).await?;
            return Ok(Some(effective));
        }
        let named_user_data = branch.core.lock().await.user_data_entries().await?;
        effective = materialize_named_view(effective, branch, false).await?;
        effective.replace_header_user_data_entries(named_user_data)?;
        effective.flush().await?;
        Ok(Some(effective))
    }

    /// Rebase a mutable dependency session when its parent storage changed
    /// since the branch was last materialized. Rebuild the effective sparse
    /// state from the current parent prefix plus the branch-owned suffix,
    /// avoiding stale packed-data offsets without retaining a second operation log.
    async fn rebase_branch_if_parent_changed(&self) -> Result<(), HypercoreError> {
        if self.kind != SessionKind::Atomic && self.kind != SessionKind::Named {
            return Ok(());
        }
        let Some(branch) = self.branch.as_ref() else {
            return Ok(());
        };
        let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade) else {
            return Ok(());
        };

        // SessionState owns tree/storage state in JS, but authentication lives
        // on the shared Core. A branch created before the root learns its
        // manifest must therefore acquire the shared verifier before its next
        // local operation, even when no tree rebase is required.
        {
            let parent_core = parent.lock().await;
            let mut branch_core = branch.core.lock().await;
            if self.kind == SessionKind::Atomic {
                branch_core.stage_manifest_from_parent(&parent_core)?;
            } else {
                branch_core.stage_manifest_from_parent_volatile(&parent_core)?;
            }
        }
        if branch.native_corestore {
            return Ok(());
        }

        if self.kind == SessionKind::Atomic {
            let key_pair = self
                .local
                .key_pair
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            return rebase_atomic_branch(&parent, branch, key_pair.as_ref()).await;
        }

        let mut parent = parent.lock().await;
        let parent_generation = parent.storage.generation();
        if parent_generation == branch.parent_generation.load(Ordering::Acquire) {
            return Ok(());
        }
        // A same-fork parent extension cannot alter any dependency block below
        // the named session's boundary. Keep the existing sparse dependency
        // roots and merely acknowledge the generation. Rebuilding from the
        // parent's new aggregate root would require historical leaf nodes that
        // CoreStorage deliberately does not copy into a named session.
        if parent.fork() == branch.base_fork() && parent.length() >= branch.base_length() {
            branch
                .parent_generation
                .store(parent_generation, Ordering::Release);
            return Ok(());
        }
        let rebased = parent.dependency_branch_copy(None).await?;
        let parent_generation = parent.storage.generation();
        drop(parent);

        // Replaying physical byte offsets is incorrect when a dependency block
        // was rewritten with a different encoded size. Recreate the branch from
        // its persisted authenticated sparse suffix on top of the current parent
        // dependency, so this remains correct after close/reopen as well.
        let mut rebased = materialize_named_view(rebased, branch, true).await?;
        // The named user-data namespace is independent of the parent data
        // pointer. Hold the branch lock while transferring ownership so readers
        // never observe the temporary empty namespace; on failure move it back.
        let mut branch_core = branch.core.lock().await;
        let named_user_data = branch_core.take_header_user_data_entries()?;
        rebased.replace_header_user_data_entries(named_user_data)?;
        if let Err(error) = rebased.flush().await {
            let named_user_data = rebased.take_header_user_data_entries()?;
            branch_core.replace_header_user_data_entries(named_user_data)?;
            return Err(error);
        }
        *branch_core = rebased;
        branch
            .parent_generation
            .store(parent_generation, Ordering::Release);
        Ok(())
    }

    fn check_snapshot_index(&self, index: u64) -> Result<(), HypercoreError> {
        let reorg_limit = self
            .snapshot_reorg_limit
            .as_ref()
            .map_or(u64::MAX, |length| length.load(Ordering::Acquire));
        let compat_length = self.snapshot_compat_length().unwrap_or(u64::MAX);
        let length = compat_length.min(reorg_limit);
        if index >= length {
            return Err(HypercoreError::SnapshotNotAvailable {
                context: format!(
                    "snapshot at index {index} not available (max compat length {length}, {})",
                    self.family.discovery_id,
                ),
            });
        }
        Ok(())
    }

    fn lower_snapshot_compatibility(&self, state: &Arc<Mutex<Hypercore>>, length: u64) {
        let truncating_default = Arc::ptr_eq(state, &self.family.root);
        let mut snapshots = self
            .family
            .snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshots.retain(|registration| {
            let Some(source) = registration.source.upgrade() else {
                return false;
            };
            let Some(compat_length) = registration.compat_length.upgrade() else {
                return false;
            };
            // Hypercore JS lowers every snapshot when the default state truncates,
            // and otherwise lowers snapshots belonging to the same session state.
            if truncating_default || Arc::ptr_eq(&source, state) {
                compat_length.fetch_min(length, Ordering::AcqRel);
            }
            true
        });
    }

    fn validate_session_entry(&self, options: &SessionOptions) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let atomic = options.atomic || options.atom.is_some();
        if options.checkout.is_some() && options.name.is_none() && !atomic {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Checkouts are only supported on atoms or named sessions ({})",
                    self.family.discovery_id
                ),
            });
        }
        Ok(())
    }

    /// Create a child session.
    pub async fn session(&self, options: SessionOptions) -> Result<Self, HypercoreError> {
        // Native Corestore session creation includes resume/create/atom/snapshot
        // state machines. Keep that implementation out of the caller's future
        // so ordinary session construction remains safe on standard stacks.
        Box::pin(self.session_inner(options)).await
    }

    /// Create a session serialized against other exclusive sessions in this core family.
    ///
    /// Hypercore JS exposes this as `core.session({ exclusive: true })`. Rust keeps
    /// [`SessionOptions`] source-compatible by making exclusivity an explicit
    /// constructor instead of adding another required public struct field. Ordinary
    /// sessions remain available while an exclusive session is open; only other
    /// exclusive sessions wait for the guard to be released.
    pub async fn exclusive_session(&self, options: SessionOptions) -> Result<Self, HypercoreError> {
        // `session()` performs its synchronous checkout admission before the child
        // exists. Preserve that ordering here as well, before either pushOnly or
        // exclusive-lock side effects.
        self.validate_session_entry(&options)?;
        // Hypercore JS only enters Core.lockExclusive() when the effective
        // child session is not explicitly read-only. `session()` inherits the
        // parent's readonly capability when `writable` is omitted, so mirror
        // that resolution before taking the family-wide exclusive lease.
        let readonly = options.writable.map_or(self.readonly, |writable| !writable);
        if readonly {
            return self.session(options).await;
        }
        // In pinned `_openSession()`, pushOnly is core-wide and is set before
        // `lockExclusive()` is awaited. A blocked exclusive child therefore changes
        // replication policy immediately rather than only after acquiring the lease.
        if options.push_only {
            self.family.replicator.lock().await.set_push_only(true);
        }
        let exclusive_guard = self.family.exclusive_sessions.clone().lock_arc().await;
        let session = self.session(options).await?;
        *session
            .local
            .exclusive_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(exclusive_guard);
        session.local.exclusive.store(true, Ordering::Release);
        Ok(session)
    }

    async fn session_inner(&self, options: SessionOptions) -> Result<Self, HypercoreError> {
        self.validate_session_entry(&options)?;
        // Hypercore 11.35.4 moved group installation into `_openSession()`. The
        // operation is awaited before key-pair resolution, and an already-grouped
        // Core ignores a later conflicting session option.
        if let Some(group) = options.group
            && self.group().await?.is_none()
        {
            self.set_group(group).await?;
        }
        let atom = options.atom.clone();
        let atomic = options.atomic || atom.is_some();
        if options.push_only {
            self.family.replicator.lock().await.set_push_only(true);
        }
        let inherited_atom = self
            .local
            .atom_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        if let (Some(atom), Some(existing)) = (atom.as_ref(), inherited_atom.as_ref())
            && !Arc::ptr_eq(&atom.entries, existing)
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Session is already atomized with a different atom".into(),
            });
        }
        let same_atom = atom
            .as_ref()
            .zip(inherited_atom.as_ref())
            .is_some_and(|(atom, existing)| Arc::ptr_eq(&atom.entries, existing));
        let register_snapshot = options.snapshot && self.kind != SessionKind::Snapshot;
        let weak = options.weak.unwrap_or(self.weak);
        let inherited_readonly = if self.kind == SessionKind::Snapshot && !options.snapshot {
            // JS does not inherit the snapshot handle capability through an
            // ordinary `snapshot.session()`: the child reports writable based
            // on its key capability, while mutations still fail at the frozen
            // storage state itself.
            false
        } else {
            self.readonly
        };
        let readonly = options
            .writable
            .map_or(inherited_readonly, |writable| !writable);
        let wait = self.wait && options.wait != Some(false);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let active = options.active.unwrap_or(!weak);
        // Hypercore `_openSession()` resolves the explicit option first, then the
        // shared Core header keyPair, and only then the creating session's local
        // keyPair. Keep the header value cached outside the async root lock so
        // synchronous lifecycle admission cannot lose a purge race.
        let header_key_pair = self
            .family
            .header_key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let inherited_key_pair = self
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let key_pair = options.key_pair.or(header_key_pair).or(inherited_key_pair);
        let marking = self.local.marking.load(Ordering::Acquire);
        let corestore_tracker = self
            .local
            .corestore_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let ongc = options.ongc.or_else(|| {
            self.local
                .ongc
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        });
        let onseq = options.onseq.or_else(|| {
            self.local
                .onseq
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        });
        let onwait = options.onwait.or_else(|| {
            self.local
                .onwait
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        });
        // Unlike wait/timeout/hooks/weakness, Hypercore JS does not synthesize
        // valueEncoding or encodeBatch into child session options. A child starts
        // with the constructor defaults unless it explicitly supplies its own codec.
        let value_encoding = options.value_encoding;
        let encode_batch = options.encode_batch;
        let inherited_session_encryption = self
            .local
            .encryption
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        // With no child encryption override, `_openSession()` simply carries
        // the creating session's encryption policy forward. Avoid taking the
        // async state lock before synchronous lifecycle admission.
        let session_encryption = if options.encryption_key.is_none() && options.encryption.is_none()
        {
            inherited_session_encryption
        } else {
            let parent_has_encryption = match &inherited_session_encryption {
                SessionEncryption::Builtin(_) | SessionEncryption::Custom(_) => true,
                SessionEncryption::Disabled => false,
                SessionEncryption::Inherit => {
                    self.state.lock().await.encryption_configuration().is_some()
                }
            };
            // `_openSession()` copies an existing parent encryption provider before it
            // examines the child's encryption options. Only a plain parent can use the
            // child's legacy `encryptionKey` / `encryption` constructor options.
            if parent_has_encryption {
                inherited_session_encryption
            } else if let Some(key) = options.encryption_key {
                let core = self.family.root.lock().await;
                SessionEncryption::Builtin(Arc::new(StdMutex::new(
                    crate::crypto::DefaultEncryption::new_with_profile(
                        key,
                        core.key(),
                        options.is_block_key,
                        core.compat(),
                        core.compatibility_profile(),
                    ),
                )))
            } else if let Some(provider) = options.encryption.clone() {
                SessionEncryption::Custom(provider)
            } else {
                inherited_session_encryption
            }
        };

        // Hypercore JS gives an explicit storage atom precedence over `name` and
        // `snapshot`. Reusing the same atom must share the already atomized state
        // instead of creating a chained clone whose head would be flushed twice.
        let mut named_reservation = None;
        let (
            state,
            kind,
            branch,
            mut snapshot_compat_length,
            mut snapshot_reorg_limit,
            mut snapshot_length,
            mut snapshot_byte_length,
        ) = if atomic {
            if same_atom && self.kind == SessionKind::Atomic {
                (
                    self.state.clone(),
                    SessionKind::Atomic,
                    self.branch.clone(),
                    None,
                    None,
                    self.snapshot_length,
                    None,
                )
            } else {
                let atomic_default = self.kind == SessionKind::Default
                    || (self.kind == SessionKind::Atomic
                        && self
                            .branch
                            .as_ref()
                            .is_some_and(|branch| branch.atomic_default));
                let mut parent = self.state.lock().await;
                let base_length = parent.length();
                #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
                let native_atom = if parent.storage.is_corestore() {
                    Some(match atom.as_ref() {
                        Some(atom) => atom.corestore_atom_for(&parent.storage)?,
                        None => parent.storage.create_corestore_atom()?,
                    })
                } else {
                    None
                };
                #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
                let mut copy = match native_atom.as_ref() {
                    Some(atom) => parent.corestore_atomic_copy(atom).await?,
                    None => parent.dependency_branch_copy(None).await?,
                };
                #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
                let mut copy = parent.dependency_branch_copy(None).await?;
                let native_corestore = copy.storage.is_corestore();
                if !native_corestore {
                    copy.storage.start_journal();
                }
                let branch = Arc::new(BranchState {
                    core: Arc::new(Mutex::new(copy)),
                    native_corestore,
                    open_handles: AtomicUsize::new(0),
                    atomic_default,
                    base_length: AtomicU64::new(base_length),
                    base_fork: AtomicU64::new(parent.fork()),
                    parent_generation: AtomicU64::new(parent.storage.generation()),
                    dependency_parent: Some(Arc::downgrade(&self.state)),
                    pending_user_data: StdMutex::new(HashSet::new()),
                    pending_tree_event: StdMutex::new(None),
                    cleared_ranges: StdMutex::new(Vec::new()),
                    #[cfg(not(target_arch = "wasm32"))]
                    metadata_path: None,
                    #[cfg(not(target_arch = "wasm32"))]
                    fork_metadata_path: None,
                });
                (
                    branch.core.clone(),
                    SessionKind::Atomic,
                    Some(branch),
                    None,
                    None,
                    None,
                    None,
                )
            }
        } else if let Some(name) = options.name.as_deref() {
            // In JS, `snapshot` is a session capability layered on top of a
            // named state. It must not discard the name/state selection.
            let (branch, reservation) = self.named_branch(name, options.overwrite).await?;
            named_reservation = Some(reservation);
            if options.snapshot {
                let core = branch.core.lock().await;
                let length = core.length();
                let byte_length = core.byte_length();
                drop(core);
                let compat_length = Arc::new(AtomicU64::new(length));
                let reorg_limit = Arc::new(AtomicU64::new(u64::MAX));
                (
                    branch.core.clone(),
                    SessionKind::Named,
                    Some(branch),
                    Some(compat_length),
                    Some(reorg_limit),
                    Some(length),
                    Some(byte_length),
                )
            } else {
                (
                    branch.core.clone(),
                    SessionKind::Named,
                    Some(branch),
                    None,
                    None,
                    None,
                    None,
                )
            }
        } else if options.snapshot {
            if self.kind == SessionKind::Snapshot {
                (
                    self.state.clone(),
                    SessionKind::Snapshot,
                    None,
                    self.snapshot_compat_length.clone(),
                    self.snapshot_reorg_limit.clone(),
                    self.snapshot_length,
                    self.snapshot_byte_length,
                )
            } else {
                let mut source = self.state.lock().await;
                let snapshot = source.snapshot().await?;
                let reorg_limit = Arc::new(AtomicU64::new(u64::MAX));
                source.register_snapshot_reorg_limit(&reorg_limit);
                drop(source);
                let root_length = self.family.root.lock().await.length();
                let compat_length = Arc::new(AtomicU64::new(snapshot.length().min(root_length)));
                let length = snapshot.length();
                let byte_length = snapshot.byte_length();
                (
                    Arc::new(Mutex::new(snapshot)),
                    SessionKind::Snapshot,
                    None,
                    Some(compat_length),
                    Some(reorg_limit),
                    Some(length),
                    Some(byte_length),
                )
            }
        } else {
            // A snapshot capability belongs to the handle, not to the mutable
            // named/atomic SessionState selected by that handle. Hypercore JS
            // therefore gives an ordinary child session a live view of that
            // state even when its parent handle was snapshotted.
            let inherited_snapshot_length = (self.kind == SessionKind::Snapshot)
                .then_some(self.snapshot_length)
                .flatten();
            let inherited_snapshot_byte_length = (self.kind == SessionKind::Snapshot)
                .then_some(self.snapshot_byte_length)
                .flatten();
            let child_kind = if self.kind == SessionKind::Snapshot {
                SessionKind::Default
            } else {
                self.kind
            };
            (
                self.state.clone(),
                child_kind,
                self.branch.clone(),
                None,
                None,
                inherited_snapshot_length,
                inherited_snapshot_byte_length,
            )
        };

        if let Some(checkout) = options.checkout {
            let mut core = state.lock().await;
            if checkout > core.length() {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Invalid checkout {checkout}, length is {}", core.length()),
                });
            }
            if core
                .manifest()
                .and_then(|manifest| manifest.prologue.as_ref())
                .is_some_and(|p| checkout < p.length)
            {
                return Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Invalid checkout {checkout}: checkout breaks manifest prologue"
                    ),
                });
            }
            if checkout < core.length() {
                core.truncate_branch(checkout).await?;
            }
            if let Some(branch) = branch.as_ref() {
                branch.set_base_length(branch.base_length().min(checkout))?;
            }
        }

        if options.snapshot && kind != SessionKind::Snapshot {
            let core = state.lock().await;
            snapshot_compat_length = Some(Arc::new(AtomicU64::new(core.length())));
            snapshot_reorg_limit = Some(Arc::new(AtomicU64::new(u64::MAX)));
            snapshot_length = Some(core.length());
            snapshot_byte_length = Some(core.byte_length());
        }

        let (mut close_signal, close_receiver) = broadcast(1);
        close_signal.set_await_active(false);
        let close_guard = close_receiver.deactivate();
        let inherited_atom_registry = if kind == SessionKind::Atomic {
            atom.as_ref()
                .map(|atom| Arc::downgrade(&atom.entries))
                .or_else(|| inherited_atom.as_ref().map(Arc::downgrade))
        } else {
            None
        };
        let session_writable = !readonly
            && (kind != SessionKind::Default
                || key_pair
                    .as_ref()
                    .and_then(|pair| pair.secret.as_ref())
                    .is_some());
        let local = Arc::new(SessionLocal {
            key_pair: StdMutex::new(key_pair),
            writable: AtomicBool::new(session_writable),
            active: AtomicBool::new(active),
            finding_peers: AtomicUsize::new(0),
            waits: AtomicU64::new(0),
            exclusive: AtomicBool::new(false),
            snapshot_length,
            marking: AtomicBool::new(marking),
            closed: AtomicBool::new(false),
            counts_as_js_session: AtomicBool::new(!weak),
            active_requests: RequestContext::new(),
            close_signal,
            _close_guard: close_guard,
            event_state: Arc::downgrade(&state),
            event_subscribers: StdMutex::new(Vec::new()),
            atom_registry: StdMutex::new(inherited_atom_registry),
            corestore_tracker: StdMutex::new(corestore_tracker.clone()),
            corestore_tracker_closed: AtomicBool::new(false),
            ongc: StdMutex::new(ongc),
            ongc_fired: AtomicBool::new(false),
            onseq: StdMutex::new(onseq),
            onwait: StdMutex::new(onwait),
            value_encoding: StdMutex::new(value_encoding),
            encode_batch: StdMutex::new(encode_batch),
            encryption: StdMutex::new(session_encryption),
            extensions: StdMutex::new(HashMap::new()),
            next_extension_id: AtomicU64::new(1),
            exclusive_guard: StdMutex::new(None),
        });
        let activate_root = {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.ensure_open()?;
            if register_snapshot {
                let compat_length = snapshot_compat_length.as_ref().ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Snapshot registration is missing compatibility state".into(),
                    }
                })?;
                let snapshot_source = if kind == SessionKind::Named || kind == SessionKind::Atomic {
                    &state
                } else {
                    &self.state
                };
                self.family
                    .snapshots
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(SnapshotRegistration {
                        source: Arc::downgrade(snapshot_source),
                        compat_length: Arc::downgrade(compat_length),
                    });
            }
            if kind == SessionKind::Atomic {
                let branch = branch
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Atomic session is missing branch state".into(),
                    })?;
                register_branch(&self.family, branch);
            }
            if !weak {
                self.family.strong_sessions.fetch_add(1, Ordering::AcqRel);
                self.family
                    .js_active_sessions
                    .fetch_add(1, Ordering::AcqRel);
            }
            let activate_root = active
                && self
                    .family
                    .replication_active_sessions
                    .fetch_add(1, Ordering::AcqRel)
                    == 0;
            self.family
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(Arc::downgrade(&local));
            activate_root
        };
        if activate_root {
            self.sync_root_active().await;
        }
        if local.closed.load(Ordering::Acquire) || self.family.closing.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            });
        }
        if kind == SessionKind::Named {
            if let Some(reservation) = named_reservation.take() {
                reservation.commit();
            } else if let Some(branch) = branch.as_ref() {
                branch.open_handles.fetch_add(1, Ordering::AcqRel);
            }
        }
        let session_name = if kind == SessionKind::Named {
            options.name.clone()
        } else {
            None
        };
        let session = Self {
            state,
            family: self.family.clone(),
            kind,
            name: session_name,
            branch,
            snapshot_compat_length,
            snapshot_reorg_limit,
            snapshot_length,
            snapshot_byte_length,
            readonly: readonly || kind == SessionKind::Snapshot,
            wait,
            timeout_ms,
            weak,
            local,
        };
        for (key, value) in options.user_data {
            if let Err(error) = session.set_user_data(key, Some(value)).await {
                let _ = session.close().await;
                return Err(error);
            }
        }
        if let Some(manifest) = options.manifest {
            let installed = session
                .family
                .root
                .lock()
                .await
                .set_manifest(manifest)
                .await;
            match installed {
                Ok(true) => session.family.broadcast_all(HypercoreEvent::Manifest),
                Ok(false) => {}
                Err(error) => {
                    let _ = session.close().await;
                    return Err(error);
                }
            }
        }
        if let Some(atom) = atom {
            let branch = session
                .branch
                .as_ref()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Atom session is missing branch state".into(),
                })?
                .clone();
            *session
                .local
                .atom_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some(Arc::downgrade(&atom.entries));
            atom.register(AtomEntry {
                target: self.state.clone(),
                branch,
                local: Arc::downgrade(&session.local),
                family: Arc::downgrade(&self.family),
            });
        }
        if let Some(tracker) = corestore_tracker {
            tracker.opened(session.clone());
        }
        Ok(session)
    }

    /// Move this session handle to another Hypercore family.
    ///
    /// JavaScript mutates the session object in place. Rust cannot safely do
    /// that when cloned handles may exist, so this ownership-safe equivalent
    /// consumes `self` and returns the migrated handle. Aliased or atomized
    /// sessions are rejected instead of creating two handles with one logical
    /// session identity.
    pub async fn transfer_session(self, destination: &SharedCore) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        destination.ensure_open()?;
        if Arc::ptr_eq(&self.family, &destination.family) {
            return Ok(self);
        }
        if Arc::strong_count(&self.local) != 1 {
            return Err(HypercoreError::InvalidOperation {
                context:
                    "Cannot transfer an aliased Hypercore session; consume the last live handle"
                        .into(),
            });
        }
        if self.kind == SessionKind::Atomic {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot transfer an atomized session between Hypercore families".into(),
            });
        }
        if self.local.marking.load(Ordering::Acquire) {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot transfer a session while GC marking is active".into(),
            });
        }
        if self.local.finding_peers.load(Ordering::Acquire) != 0 {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot transfer a session while findingPeers guards are active".into(),
            });
        }

        let encryption = self.encryption_mode();
        let exclusive = self.exclusive();
        let key_pair = self
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let writable = self.local.writable.load(Ordering::Acquire);
        let waits = self.local.waits.load(Ordering::Acquire);
        let ongc = self
            .local
            .ongc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let corestore_tracker = self
            .local
            .corestore_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let onseq = self
            .local
            .onseq
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let onwait = self
            .local
            .onwait
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let value_encoding = self
            .local
            .value_encoding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let encode_batch = self
            .local
            .encode_batch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let extensions = self
            .local
            .extensions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let next_extension_id = self.local.next_extension_id.load(Ordering::Acquire);
        // `session()` treats `None` hooks as inheritance. transferSession is a
        // mutation of an existing JS object, so use temporary no-op sentinels
        // during destination admission when the source property is explicitly empty.
        // The exact `None` values are restored immediately after admission.
        let admission_ongc = Some(ongc.clone().unwrap_or_else(|| SessionGcHook::new(|| {})));
        let admission_onseq = Some(onseq.clone().unwrap_or_else(|| SessionHook::new(|_| {})));
        let admission_onwait = Some(onwait.clone().unwrap_or_else(|| SessionHook::new(|_| {})));
        let options = SessionOptions {
            key_pair: key_pair.clone(),
            group: None,
            writable: Some(!self.readonly),
            wait: Some(self.wait),
            timeout_ms: Some(self.timeout_ms),
            weak: Some(self.weak),
            active: Some(self.local.active.load(Ordering::Acquire)),
            push_only: false,
            snapshot: self.snapshotted(),
            name: self.name.clone(),
            overwrite: false,
            atomic: false,
            atom: None,
            user_data: Vec::new(),
            manifest: None,
            checkout: None,
            ongc: admission_ongc,
            onseq: admission_onseq,
            onwait: admission_onwait,
            value_encoding,
            encode_batch,
            encryption: None,
            encryption_key: None,
            is_block_key: false,
        };
        let mut moved = destination.session(options).await?;
        // `transferSession()` keeps the same JS session object and therefore
        // keeps its original shared `sessions` array. Undo any tracker inherited
        // from the destination handle, then enroll the migrated Rust handle in
        // the source tracker before retiring the source handle. The source close
        // below balances this extra enrollment, leaving one logical Corestore
        // membership throughout the transfer.
        moved.local.fire_corestore_tracker_close();
        *moved
            .local
            .corestore_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = corestore_tracker.clone();
        moved
            .local
            .corestore_tracker_closed
            .store(false, Ordering::Release);
        if let Some(tracker) = corestore_tracker {
            tracker.opened(moved.clone());
        }
        // `transferSession()` mutates the same JS session object. Destination
        // constructor inheritance must therefore not replace any local property
        // that already belonged to the source handle. Reapply exact source-local
        // values after destination admission, including explicit `None` hooks and
        // keyPair plus the monotonic public `waits` counter.
        moved.wait = self.wait;
        moved.timeout_ms = self.timeout_ms;
        moved.readonly = self.readonly;
        moved.weak = self.weak;
        *moved
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = key_pair;
        moved.local.writable.store(writable, Ordering::Release);
        moved.local.waits.store(waits, Ordering::Release);
        *moved
            .local
            .ongc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ongc;
        *moved
            .local
            .onseq
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = onseq;
        *moved
            .local
            .onwait
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = onwait;
        moved
            .local
            .next_extension_id
            .store(next_extension_id, Ordering::Release);
        {
            let mut destination_extensions = moved
                .local
                .extensions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *destination_extensions = extensions.clone();
        }
        for (name, state) in &extensions {
            *state
                .binding
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = ExtensionBinding {
                family: Arc::downgrade(&moved.family),
                local: Arc::downgrade(&moved.local),
            };
            moved
                .family
                .update_extension_route(&moved.local, name, state.id);
        }
        moved.local.exclusive.store(exclusive, Ordering::Release);
        match encryption {
            SessionEncryption::Inherit => moved.inherit_encryption()?,
            SessionEncryption::Disabled => moved.set_encryption(None)?,
            SessionEncryption::Builtin(provider) => {
                *moved
                    .local
                    .encryption
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    SessionEncryption::Builtin(provider);
            }
            SessionEncryption::Custom(provider) => moved.set_encryption(Some(provider))?,
        }
        // JS clears the old core's activeRequests only once the session has
        // actually switched cores. Keep the same failure boundary here: a
        // destination-open/configuration error must not cancel source work.
        self.local.active_requests.clear();

        // `transferSession()` keeps the same EventEmitter in JS. Preserve that
        // observable lifetime by moving the subscribers to the returned Rust
        // handle before closing the source handle, then emit `migrate` with the
        // destination public key. The source close therefore cannot inject a
        // synthetic `close` into a successfully migrated event stream.
        let migrated_key = *moved.family.root.lock().await.key();
        {
            let mut source = self
                .local
                .event_subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut destination = moved
                .local
                .event_subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            destination.extend(source.drain(..));
            destination.retain(|sender| {
                sender
                    .unbounded_send(HypercoreEvent::Migrate { key: migrated_key })
                    .is_ok()
            });
        }

        // JS moves the same session object and therefore does not call `_removeSession`
        // or `ongc` during transfer. Suppress the source-handle removal callback; the
        // transferred handle inherited it above and will fire it on its eventual close.
        self.local.ongc_fired.store(true, Ordering::Release);
        self.close().await?;
        Ok(moved)
    }

    /// Create an isolated read-only snapshot session.
    pub async fn snapshot(&self) -> Result<Self, HypercoreError> {
        self.snapshot_with_options(SessionOptions::default()).await
    }

    /// Create a snapshot while forwarding session options.
    ///
    /// Hypercore JS implements `snapshot(opts)` as
    /// `session({ ...opts, snapshot: true })`, so an explicit `snapshot` value
    /// in `options` is always overridden while the remaining session options
    /// keep their ordinary constructor semantics.
    pub async fn snapshot_with_options(
        &self,
        mut options: SessionOptions,
    ) -> Result<Self, HypercoreError> {
        options.snapshot = true;
        self.session(options).await
    }

    async fn named_branch(
        &self,
        name: &str,
        overwrite: bool,
    ) -> Result<(Arc<BranchState>, NamedBranchReservation), HypercoreError> {
        let _creation = self.family.named_creation[named_creation_shard(name)]
            .lock()
            .await;
        self.ensure_open()?;
        if !overwrite {
            let mut named = self
                .family
                .named
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(branch) = named.get(name).and_then(Weak::upgrade)
                && increment_nonzero(&branch.open_handles)
            {
                let reservation =
                    NamedBranchReservation::new(self.family.clone(), name, branch.clone());
                return Ok((branch, reservation));
            }
            named.remove(name);
        }

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.state.lock().await.storage.is_corestore() {
            let branch = self.named_corestore_branch(name, overwrite).await?;
            let reservation =
                NamedBranchReservation::new(self.family.clone(), name, branch.clone());
            return Ok((branch, reservation));
        }

        let (
            mut base_length,
            mut base_fork,
            mut parent_generation,
            parent_key,
            parent_wait,
            parent_timeout,
            parent_active,
            parent_encryption,
            dir,
        ) = {
            let parent = self.state.lock().await;
            (
                parent.length(),
                parent.fork(),
                parent.storage.generation(),
                *parent.key(),
                parent.wait(),
                parent.timeout(),
                parent.active(),
                parent.encryption_configuration(),
                #[cfg(not(target_arch = "wasm32"))]
                parent.named_session_dir(name),
                #[cfg(target_arch = "wasm32")]
                None::<std::path::PathBuf>,
            )
        };

        #[cfg(not(target_arch = "wasm32"))]
        let existing = dir.as_ref().is_some_and(|path| {
            !overwrite && path.join("oplog").metadata().is_ok_and(|m| m.len() > 0)
        });
        #[cfg(target_arch = "wasm32")]
        let existing = false;

        #[cfg(not(target_arch = "wasm32"))]
        let metadata_path = dir.as_ref().map(|path| path.join("session-base"));
        #[cfg(not(target_arch = "wasm32"))]
        let fork_metadata_path = dir.as_ref().map(|path| path.join("session-fork"));
        #[cfg(not(target_arch = "wasm32"))]
        let persisted_base = if existing {
            metadata_path.as_deref().and_then(read_session_u64_metadata)
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let persisted_base = None;
        #[cfg(not(target_arch = "wasm32"))]
        let persisted_fork = if existing {
            fork_metadata_path
                .as_deref()
                .and_then(read_session_u64_metadata)
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let persisted_fork = None;

        let mut core = if existing {
            #[cfg(not(target_arch = "wasm32"))]
            {
                // Reopening a persisted named state does not need to hold the
                // parent mutex while the filesystem and oplog are opened.
                let dir = dir
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Existing named session has no storage directory".into(),
                    })?;
                let storage = crate::Storage::new_disk(dir, false).await?;
                let mut builder = crate::HypercoreBuilder::new(storage)
                    .key(parent_key)
                    .open(true)
                    .wait(parent_wait)
                    .timeout(parent_timeout)
                    .active(parent_active);
                if let Some((key, block)) = parent_encryption {
                    builder = if block {
                        builder.block_encryption_key(key)
                    } else {
                        builder.encryption_key(key)
                    };
                }
                builder.build().await?
            }
            #[cfg(target_arch = "wasm32")]
            {
                return Err(HypercoreError::InvalidOperation {
                    context: "Persisted named sessions are unavailable on wasm32".into(),
                });
            }
        } else {
            // New named state creation still needs one consistent dependency
            // snapshot on the legacy seven-file backend. Re-read its head after
            // the filesystem probe so a concurrent parent mutation is not missed.
            let mut parent = self.state.lock().await;
            base_length = parent.length();
            base_fork = parent.fork();
            #[cfg(not(target_arch = "wasm32"))]
            let copy = parent.dependency_branch_copy(dir.as_ref()).await?;
            #[cfg(target_arch = "wasm32")]
            let copy = parent.dependency_branch_copy(None).await?;
            // Creating the sparse dependency flushes the parent first. Record
            // the generation after that flush; otherwise a brand-new session
            // immediately performs a pointless rebase against itself and can
            // discard the sparse root records it was just created with.
            parent_generation = parent.storage.generation();
            copy
        };
        if !existing {
            // Named SessionState user data belongs to the named data pointer. It
            // starts empty even though block/tree reads depend on the parent state.
            core.clear_user_data_namespace().await?;
        }
        if let Some(persisted_base) = persisted_base
            && persisted_base > core.length()
        {
            return Err(HypercoreError::CorruptStorage {
                store: crate::Store::Oplog,
                context: Some(format!(
                    "Named session dependency {persisted_base} exceeds branch length {}",
                    core.length(),
                )),
            });
        }
        if core
            .key_pair()
            .and_then(|pair| pair.secret.as_ref())
            .is_some()
        {
            core.make_read_only().await?;
        }
        core.storage.start_journal();
        let branch = Arc::new(BranchState {
            core: Arc::new(Mutex::new(core)),
            native_corestore: false,
            open_handles: AtomicUsize::new(1),
            atomic_default: false,
            // An existing named branch without readable dependency metadata must not
            // inherit the parent's current length. The parent may have advanced on a
            // different tail since the branch was created, and treating that newer
            // length as shared would skip the authenticated overlap check on commit.
            // Falling back to zero is conservative: it preserves the branch while
            // forcing any overlap to be verified before it can commit.
            base_length: AtomicU64::new(if existing {
                persisted_base.unwrap_or(0)
            } else {
                base_length
            }),
            base_fork: AtomicU64::new(persisted_fork.unwrap_or(base_fork)),
            parent_generation: AtomicU64::new(parent_generation),
            dependency_parent: Some(Arc::downgrade(&self.state)),
            pending_user_data: StdMutex::new(HashSet::new()),
            pending_tree_event: StdMutex::new(None),
            // Hypercore JS keeps dependency clears in the live SessionState,
            // but they are not part of the persisted named-session dependency.
            // Reopening resolves those dependency blocks from the parent again.
            cleared_ranges: StdMutex::new(Vec::new()),
            #[cfg(not(target_arch = "wasm32"))]
            metadata_path,
            #[cfg(not(target_arch = "wasm32"))]
            fork_metadata_path,
        });
        if existing {
            // `generation` is intentionally process-local, so a persisted named
            // state cannot use it to decide whether the default state changed
            // while this process was down. Hypercore JS resumes the named data
            // pointer against the *current* default-state dependency and adopts
            // the current parent fork while preserving the named sparse suffix.
            // Materialize that view unconditionally on disk reopen.
            let mut parent = self.state.lock().await;
            parent_generation = parent.storage.generation();
            base_fork = parent.fork();
            let rebased = parent.dependency_branch_copy(None).await?;
            drop(parent);

            let mut rebased = materialize_named_view(rebased, &branch, true).await?;
            let rebased_length = rebased.length();
            rebased
                .stage_dependency_checkout(rebased_length, base_fork)
                .await?;
            let mut branch_core = branch.core.lock().await;
            let named_user_data = branch_core.take_header_user_data_entries()?;
            rebased.replace_header_user_data_entries(named_user_data)?;
            if let Err(error) = rebased.flush().await {
                let named_user_data = rebased.take_header_user_data_entries()?;
                branch_core.replace_header_user_data_entries(named_user_data)?;
                return Err(error);
            }
            *branch_core = rebased;
            branch.set_base_fork(base_fork)?;
            branch
                .parent_generation
                .store(parent_generation, Ordering::Release);
        } else {
            branch.set_base_length(base_length)?;
            branch.set_base_fork(base_fork)?;
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(dir) = dir.as_ref() {
                let name_path = dir.join("session-name");
                let temporary = dir.join(format!(
                    "session-name.tmp-{}-{:016x}",
                    std::process::id(),
                    rand::random::<u64>()
                ));
                let mut temporary_created = false;
                let write_result = (|| -> Result<(), HypercoreError> {
                    use std::io::Write;
                    let mut file = std::fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&temporary)?;
                    temporary_created = true;
                    file.write_all(name.as_bytes())?;
                    file.sync_all()?;
                    drop(file);
                    std::fs::rename(&temporary, &name_path)?;
                    Ok(())
                })();
                if write_result.is_err() && temporary_created {
                    let _ = std::fs::remove_file(&temporary);
                }
                write_result?;
            }
        }
        {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.ensure_open()?;
            register_branch(&self.family, &branch);
            self.family
                .named
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(name.to_owned(), Arc::downgrade(&branch));
        }
        let reservation = NamedBranchReservation::new(self.family.clone(), name, branch.clone());
        Ok((branch, reservation))
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    async fn named_corestore_branch(
        &self,
        name: &str,
        overwrite: bool,
    ) -> Result<Arc<BranchState>, HypercoreError> {
        let (
            storage,
            base_fork,
            parent_generation,
            parent_key,
            parent_wait,
            parent_timeout,
            parent_active,
            parent_encryption,
        ) = {
            let mut parent = self.state.lock().await;
            let storage = if overwrite {
                parent.storage.create_corestore_named_session(name).await?
            } else if let Some(storage) =
                parent.storage.resume_corestore_named_session(name).await?
            {
                storage
            } else {
                parent.storage.create_corestore_named_session(name).await?
            };
            (
                storage,
                parent.fork(),
                parent.storage.generation(),
                *parent.key(),
                parent.wait(),
                parent.timeout(),
                parent.active(),
                parent.encryption_configuration(),
            )
        };

        let mut builder = crate::HypercoreBuilder::new(storage)
            .key(parent_key)
            .open(true)
            .wait(parent_wait)
            .timeout(parent_timeout)
            .active(parent_active);
        if let Some((key, block)) = parent_encryption {
            builder = if block {
                builder.block_encryption_key(key)
            } else {
                builder.encryption_key(key)
            };
        }
        let mut core = builder.build().await?;
        // A Corestore named session shares the default core's auth record.
        // `make_read_only()` would persist `header.key_pair = None` and strip
        // the writer secret from the whole core. Named SessionState itself is
        // unsigned, so detach only this in-memory branch capability instead.
        core.detach_dependency_signing_capability();
        let base_length = core.storage.corestore_dependency_length().unwrap_or(0);
        core.storage.start_journal();
        let branch = Arc::new(BranchState {
            core: Arc::new(Mutex::new(core)),
            native_corestore: true,
            open_handles: AtomicUsize::new(1),
            atomic_default: false,
            base_length: AtomicU64::new(base_length),
            base_fork: AtomicU64::new(base_fork),
            parent_generation: AtomicU64::new(parent_generation),
            dependency_parent: Some(Arc::downgrade(&self.state)),
            pending_user_data: StdMutex::new(HashSet::new()),
            pending_tree_event: StdMutex::new(None),
            cleared_ranges: StdMutex::new(Vec::new()),
            metadata_path: None,
            fork_metadata_path: None,
        });
        {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.ensure_open()?;
            register_branch(&self.family, &branch);
            self.family
                .named
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(name.to_owned(), Arc::downgrade(&branch));
        }
        Ok(branch)
    }

    /// Return the current session info.
    pub async fn info(&self) -> Result<Info, HypercoreError> {
        self.info_inner(false).await
    }

    /// Return session info including physical storage estimates when the backend supports them.
    ///
    /// This is the Rust equivalent of Hypercore JS `core.info({ storage: true })`.
    pub async fn info_with_storage(&self) -> Result<Info, HypercoreError> {
        self.info_inner(true).await
    }

    async fn info_inner(&self, include_storage: bool) -> Result<Info, HypercoreError> {
        // JS `Info.from(session)` reads logical fields from the calling session,
        // but `Info.storage(session)` measures the underlying shared Core. Keep
        // branch/snapshot heads session-local while rooting physical allocation.
        let mut info = self.state.lock().await.info();
        if include_storage {
            info.storage = self
                .family
                .root
                .lock()
                .await
                .info_with_storage_now()
                .storage;
        }
        if self.snapshotted() {
            // `_snapshot.length` is a public frozen-head value in JS.
            // `snapshotCompatLength` only limits sparse fallback reads after
            // truncation/reorg and must not leak into `info().length`.
            if let Some(length) = self.snapshot_length {
                info.length = length;
            }
            if let Some(byte_length) = self.snapshot_byte_length {
                info.byte_length = byte_length;
            }
        }
        if self.kind != SessionKind::Default && !self.closed() {
            info.contiguous_length = self.family.root.lock().await.info().contiguous_length;
        }
        info.padding = self.padding().await?;
        if self.closed() {
            // Hypercore JS checks `_snapshot` before `opened` for `length`,
            // but `byteLength`, fork, and contiguous getters collapse after close.
            if !self.snapshotted() {
                info.length = 0;
            }
            info.byte_length = 0;
            info.contiguous_length = 0;
            info.fork = 0;
        } else if !self.snapshotted() {
            let logical = i128::from(info.byte_length)
                + i128::from(self.state.lock().await.padding() as u64) * i128::from(info.length)
                - i128::from(info.padding) * i128::from(info.length);
            info.byte_length =
                i64::try_from(logical).unwrap_or(if logical < 0 { i64::MIN } else { i64::MAX });
        }
        Ok(info)
    }

    /// Return the current block length.
    pub async fn length(&self) -> Result<u64, HypercoreError> {
        // A Corestore/root shutdown invalidates the retained family. This differs
        // from closing only this JS session handle, whose readonly getters remain
        // queryable with their closed-session compatibility values.
        if self.family.closing.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            });
        }
        // JS returns the frozen `_snapshot.length` even after the session closes.
        if let Some(length) = self.snapshot_length {
            return Ok(length);
        }
        if self.closed() {
            return Ok(0);
        }
        Ok(self.state.lock().await.length())
    }

    /// Return the authenticated/base length for this session state.
    pub async fn signed_length(&self) -> Result<u64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        if let Some(branch) = self.branch.as_ref() {
            let state_length = self.state.lock().await.length();
            if self.kind == SessionKind::Atomic && branch.atomic_default {
                // SessionState.isAtomicDefault() participates in the same
                // `flushedLength() = this.length` path as the default state.
                // Do not cap it at the atom's creation-time dependency length.
                return Ok(state_length.min(self.family.root.lock().await.length()));
            }
            let dependency_length =
                if let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade) {
                    parent.lock().await.length()
                } else {
                    self.family.root.lock().await.length()
                };
            return Ok(branch
                .base_length()
                .min(state_length)
                .min(dependency_length));
        }
        if let Some(compat_length) = self.snapshot_compat_length() {
            let snapshot_length = self.state.lock().await.length();
            let root_length = self.family.root.lock().await.length();
            let reorg_limit = self
                .snapshot_reorg_limit
                .as_ref()
                .map_or(u64::MAX, |length| length.load(Ordering::Acquire));
            return Ok(snapshot_length
                .min(root_length)
                .min(compat_length)
                .min(reorg_limit));
        }
        Ok(self.state.lock().await.signed_length())
    }

    /// Return the persisted remote contiguous-length hint for this session.
    pub async fn remote_contiguous_length(&self) -> Result<u64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        Ok(self.family.root.lock().await.remote_contiguous_length())
    }

    /// Return the number of outstanding storage-recovery operations.
    pub async fn recovering(&self) -> Result<u64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        Ok(self.family.root.lock().await.recovering())
    }

    /// Wait until the configured recovery peers remain compatible with this
    /// session's current length for Hypercore JS's recovery stability window.
    ///
    /// The public JS `recover()` calls `SessionState.waitForRecovery()` even
    /// when the persisted `recovering` hint is already zero, so this remains a
    /// manual peer-stability barrier rather than an "if recovering" helper.
    pub async fn recover(&self) -> Result<(), HypercoreError> {
        let allow_closed_default = self.closed()
            && self.kind == SessionKind::Default
            && !self.family.closing.load(Ordering::Acquire);
        if self.closed() && !allow_closed_default {
            return Err(HypercoreError::SessionClosed {
                context: "Hypercore session is closed".into(),
            });
        }
        let original_length = self.state.lock().await.length();
        self.wait_for_recovery_length_inner(original_length, allow_closed_default)
            .await
    }

    /// Return the current logical byte length.
    pub async fn byte_length(&self) -> Result<i64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        if self.snapshotted()
            && let Some(byte_length) = self.snapshot_byte_length
        {
            // JS returns `_snapshot.byteLength` directly. Session-local
            // encryption changes after snapshot creation only affect `padding`.
            return Ok(byte_length);
        }
        let core = self.state.lock().await;
        let encoded = core.encoded_byte_length();
        let length = core.length();
        let builtin_padding = core.padding() as u64;
        drop(core);
        let padding = self.padding().await?;
        let logical = i128::from(encoded) - i128::from(length) * i128::from(padding);
        let _ = builtin_padding;
        Ok(i64::try_from(logical).unwrap_or(if logical < 0 { i64::MIN } else { i64::MAX }))
    }

    /// Return the authenticated stored byte length, including encryption padding.
    pub async fn encoded_byte_length(&self) -> Result<u64, HypercoreError> {
        if self.closed() {
            return Ok(0);
        }
        Ok(self.state.lock().await.encoded_byte_length())
    }

    /// Check whether a block is locally available.
    pub async fn has(&self, index: u64) -> Result<bool, HypercoreError> {
        if self.kind == SessionKind::Atomic
            && let Some(branch) = self.branch.as_ref()
            && let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade)
        {
            // HypercoreStorage atoms overlay block/tree writes but their in-memory
            // availability bitfield continues to reflect the underlying parent until
            // the atom is flushed. Consequently an atom can `get()` a freshly appended
            // overlay block while `has()` still reports false for it.
            return parent.lock().await.has_checked(index);
        }
        if self.kind == SessionKind::Named
            && let Some(branch) = self.branch.as_ref()
            && index < branch.base_length()
        {
            if branch.is_cleared(index) {
                return Ok(false);
            }
            if let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade) {
                return parent.lock().await.has_checked(index);
            }
        }
        self.state.lock().await.has_checked(index)
    }

    /// Check whether every block in `[start, end)` is locally available.
    ///
    /// Snapshot range checks only inspect the frozen snapshot storage. They intentionally do
    /// not consult the live-parent fallback used by [`SharedCore::get`], matching Hypercore JS.
    pub async fn has_range(&self, start: u64, end: u64) -> Result<bool, HypercoreError> {
        Box::pin(self.has_range_inner(start, end)).await
    }

    async fn has_range_inner(&self, start: u64, end: u64) -> Result<bool, HypercoreError> {
        if end < start && self.kind != SessionKind::Default {
            return Ok(false);
        }
        if self.kind == SessionKind::Atomic
            && let Some(parent) = self
                .branch
                .as_ref()
                .and_then(|branch| branch.dependency_parent.as_ref())
                .and_then(Weak::upgrade)
        {
            return parent.lock().await.has_range(start, end);
        }
        if self.kind == SessionKind::Named
            && let Some(branch) = self.branch.as_ref()
        {
            let base = branch.base_length();
            if start < base {
                let dependency_end = end.min(base);
                if branch.overlaps_clear(start, dependency_end) {
                    return Ok(false);
                }
                if let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade)
                    && !parent.lock().await.has_range(start, dependency_end)?
                {
                    return Ok(false);
                }
            }
            if end > base {
                return self.state.lock().await.has_range(start.max(base), end);
            }
            return Ok(true);
        }
        self.state.lock().await.has_range(start, end)
    }

    /// Create an active request context for get/seek operations.
    pub fn create_request_context(&self) -> RequestContext {
        RequestContext::new()
    }

    /// Detach all currently active requests in a context while keeping it reusable.
    pub fn clear_requests(context: &RequestContext) {
        context.clear();
    }

    /// Permanently cancel a request context. Future attempts to attach work to
    /// it fail with `REQUEST_CANCELLED`.
    pub fn destroy_requests(context: &RequestContext) {
        context.destroy();
    }

    /// Build one Hypercore wire proof from this session's authenticated state.
    ///
    /// Hypercore JS `proof()` reads `this.state.storage`; unlike `missingNodes()`,
    /// named, atomic, and snapshot sessions therefore prove their own view.
    pub async fn create_proof(
        &self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
    ) -> Result<Option<Proof>, HypercoreError> {
        if let Some(mut effective) = self.effective_branch_state().await? {
            return effective.create_proof(block, hash, seek, upgrade).await;
        }
        self.state
            .lock()
            .await
            .create_proof(block, hash, seek, upgrade)
            .await
    }

    /// Verify a proof without trusting local Merkle nodes, against this session view.
    ///
    /// This is the Rust facade for Hypercore JS `verifyFullyRemote(proof)`.
    pub async fn verify_fully_remote(&self, proof: &Proof) -> Result<VerifiedTree, HypercoreError> {
        if let Some(effective) = self.effective_branch_state().await? {
            return effective.verify_fully_remote(proof);
        }
        self.state.lock().await.verify_fully_remote(proof)
    }

    /// Generate Hypercore JS's serialized full-tree recovery proof for a tree node.
    ///
    /// Like JS `generateRemoteProofForTreeNode()`, this uses the calling session's
    /// state rather than silently switching to the default shared state.
    pub async fn generate_remote_proof_for_tree_node(
        &self,
        tree_node_index: u64,
    ) -> Result<Vec<u8>, HypercoreError> {
        if let Some(mut effective) = self.effective_branch_state().await? {
            return effective
                .generate_remote_proof_for_tree_node(tree_node_index)
                .await;
        }
        self.state
            .lock()
            .await
            .generate_remote_proof_for_tree_node(tree_node_index)
            .await
    }

    /// Return the number of Merkle nodes missing for a block proof at `index`.
    /// Hypercore JS exposes this as `missingNodes(index)` and computes it
    /// against the default authenticated state.
    pub async fn missing_nodes(&self, index: u64) -> Result<u64, HypercoreError> {
        self.family.root.lock().await.missing_nodes(index).await
    }

    /// Authenticate and apply one incoming proof to the default replicated state.
    pub async fn verify_and_apply_proof(&self, proof: &Proof) -> Result<bool, HypercoreError> {
        self.family
            .root
            .lock()
            .await
            .verify_and_apply_proof(proof)
            .await
    }

    /// Apply a serialized fully-remote recovery proof through Hypercore's
    /// dedicated repair path. The buffer includes the 32-byte discovery key,
    /// matching `Hypercore.recoverFromRemoteProof()`.
    pub async fn recover_from_remote_proof(&self, proof: &[u8]) -> Result<bool, HypercoreError> {
        self.family.replicator.lock().await.set_push_only(true);
        let recovered = self
            .family
            .root
            .lock()
            .await
            .recover_from_remote_proof(proof)
            .await?;
        if recovered {
            self.family.replicator.lock().await.set_push_only(false);
        }
        Ok(recovered)
    }

    /// Ask every opened replication peer for a full-tree request-0 proof, matching
    /// Hypercore JS `recoverTreeNodeFromPeers()`. The request is intentionally
    /// untracked and may be called manually even outside automatic repair mode.
    pub async fn recover_tree_node_from_peers(&self) -> Result<(), HypercoreError> {
        // Pinned JS builds request-0 from the public `this.fork`/`this.length`
        // getters. This matters after close: fork becomes zero while a snapshot
        // retains its frozen public length.
        let fork = self.fork().await?;
        let length = self.length().await?;
        let requests = self
            .family
            .replicator
            .lock()
            .await
            .repair_tree_node_requests(fork, length);
        self.enqueue_replication(requests).await;
        Ok(())
    }

    /// Read a block using this session's default wait and timeout policy.
    pub async fn get(&self, index: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        Box::pin(self.get_with_options(index, ReadOptions::default())).await
    }

    /// Read a block with per-call wait and timeout overrides.
    pub async fn get_with_options(
        &self,
        index: u64,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        Box::pin(self.get_with_options_inner(index, options)).await
    }

    async fn get_with_options_inner(
        &self,
        index: u64,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        self.rebase_branch_if_parent_changed().await?;
        let onseq = self
            .local
            .onseq
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(onseq) = onseq {
            onseq.call(index);
        }
        if options.raw {
            return self.get_raw_with_options_inner(index, options).await;
        }
        let value_encoding = options.value_encoding.clone().or_else(|| {
            self.local
                .value_encoding
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        });
        match self.encryption_mode() {
            SessionEncryption::Disabled => {
                return match self.get_raw_with_options_inner(index, options).await? {
                    Some(block) => Ok(Some(Self::decode_owned_value(
                        value_encoding.as_ref(),
                        block,
                    )?)),
                    None => Ok(None),
                };
            }
            SessionEncryption::Builtin(provider) => {
                let mut block = match self
                    .get_raw_with_options_inner(index, options.clone())
                    .await?
                {
                    Some(block) => block,
                    None => return Ok(None),
                };
                if block.len() < crate::crypto::DefaultEncryption::PADDING {
                    block.clear();
                    return Ok(Some(Self::decode_owned_value(
                        value_encoding.as_ref(),
                        block,
                    )?));
                }
                if options.decrypt != Some(false) {
                    let encryption = self.builtin_encryption_snapshot(&provider).await;
                    encryption.decrypt(index, &mut block)?;
                }
                let padding = crate::crypto::DefaultEncryption::PADDING.min(block.len());
                block.drain(..padding);
                return Ok(Some(Self::decode_owned_value(
                    value_encoding.as_ref(),
                    block,
                )?));
            }
            SessionEncryption::Custom(provider) => {
                let mut block = match self
                    .get_raw_with_options_inner(index, options.clone())
                    .await?
                {
                    Some(block) => block,
                    None => return Ok(None),
                };
                let context = self.encryption_context().await?;
                if options.decrypt != Some(false) {
                    provider.decrypt(index, &mut block, context).await?;
                }
                let padding = provider.padding(context, index).min(block.len());
                block.drain(..padding);
                return Ok(Some(Self::decode_owned_value(
                    value_encoding.as_ref(),
                    block,
                )?));
            }
            SessionEncryption::Inherit => {}
        }
        if options.decrypt == Some(false) {
            let mut block = match self.get_raw_with_options_inner(index, options).await? {
                Some(block) => block,
                None => return Ok(None),
            };
            if self.state.lock().await.encryption_configuration().is_some() {
                let padding = crate::crypto::DefaultEncryption::PADDING.min(block.len());
                block.drain(..padding);
            }
            return Ok(Some(Self::decode_owned_value(
                value_encoding.as_ref(),
                block,
            )?));
        }
        self.ensure_open()?;
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let dependency_parent = self.dependency_parent_for_index(index);
        let mut events = if self.kind == SessionKind::Snapshot {
            self.family.root.lock().await.event_subscribe()
        } else if let Some(parent) = dependency_parent.as_ref() {
            parent.lock().await.event_subscribe()
        } else {
            self.state.lock().await.event_subscribe()
        };
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(timeout_ms);
        let mut counted_wait = false;
        loop {
            self.ensure_open()?;
            if self.local.marking.load(Ordering::Acquire) {
                let end = index
                    .checked_add(1)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Marked block index overflows u64".into(),
                    })?;
                self.mark_block(index, end).await?;
            }
            if self.kind == SessionKind::Atomic {
                if let Some(branch) = self.branch.as_ref()
                    && branch.is_cleared(index)
                {
                    return Ok(None);
                }
                if let Some(value) = self.state.lock().await.get_local(index).await? {
                    return Ok(Some(Self::decode_owned_value(
                        value_encoding.as_ref(),
                        value,
                    )?));
                }
                if let Some(parent) = dependency_parent.as_ref()
                    && let Some(value) = parent.lock().await.get_local(index).await?
                {
                    return Ok(Some(Self::decode_owned_value(
                        value_encoding.as_ref(),
                        value,
                    )?));
                }
            } else if let Some(parent) = dependency_parent.as_ref() {
                if let Some(value) = parent.lock().await.get_local(index).await? {
                    return Ok(Some(Self::decode_owned_value(
                        value_encoding.as_ref(),
                        value,
                    )?));
                }
            } else if let Some(value) = self.state.lock().await.get_local(index).await? {
                return Ok(Some(Self::decode_owned_value(
                    value_encoding.as_ref(),
                    value,
                )?));
            }
            if self.kind == SessionKind::Snapshot {
                self.check_snapshot_index(index)?;
                let value = self.family.root.lock().await.get_local(index).await?;
                self.check_snapshot_index(index)?;
                if let Some(value) = value {
                    return Ok(Some(Self::decode_owned_value(
                        value_encoding.as_ref(),
                        value,
                    )?));
                }
            }
            if !wait {
                return Ok(None);
            }
            if !counted_wait {
                self.local.waits.fetch_add(1, Ordering::AcqRel);
                counted_wait = true;
            }
            if let Some(onwait) = options.onwait.as_ref() {
                onwait.call(index);
            }
            let onwait = self
                .local
                .onwait
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(onwait) = onwait {
                onwait.call(index);
            }
            if let Some(parent) = dependency_parent.as_ref() {
                parent.lock().await.emit_get_request(index);
            } else {
                self.state.lock().await.emit_get_request(index);
            }
            let request = self
                .family
                .replicator
                .lock()
                .await
                .request_get(index, options.force);
            options
                .context
                .as_ref()
                .unwrap_or(&self.local.active_requests)
                .track(&request)?;
            self.schedule_replication().await?;
            let waited = self
                .wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline)
                .await;
            drop(request);
            self.schedule_replication().await?;
            waited?;
        }
    }

    fn decode_owned_value(
        encoding: Option<&Arc<dyn ValueEncoding>>,
        value: Vec<u8>,
    ) -> Result<Vec<u8>, HypercoreError> {
        match encoding {
            Some(encoding) => {
                encoding
                    .decode(&value)
                    .map_err(|error| HypercoreError::DecodingError {
                        context: error.to_string(),
                    })
            }
            None => Ok(value),
        }
    }

    /// Read a raw authenticated block without decryption, using per-call wait policy.
    pub async fn get_raw_with_options(
        &self,
        index: u64,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        let onseq = self
            .local
            .onseq
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(onseq) = onseq {
            onseq.call(index);
        }
        Box::pin(self.get_raw_with_options_inner(index, options)).await
    }

    async fn get_raw_with_options_inner(
        &self,
        index: u64,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        self.rebase_branch_if_parent_changed().await?;
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let dependency_parent = self.dependency_parent_for_index(index);
        let mut events = if self.kind == SessionKind::Snapshot {
            self.family.root.lock().await.event_subscribe()
        } else if let Some(parent) = dependency_parent.as_ref() {
            parent.lock().await.event_subscribe()
        } else {
            self.state.lock().await.event_subscribe()
        };
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(timeout_ms);
        let mut counted_wait = false;
        loop {
            self.ensure_open()?;
            if self.local.marking.load(Ordering::Acquire) {
                let end = index
                    .checked_add(1)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Marked block index overflows u64".into(),
                    })?;
                self.mark_block(index, end).await?;
            }
            if self.kind == SessionKind::Atomic {
                if let Some(branch) = self.branch.as_ref()
                    && branch.is_cleared(index)
                {
                    return Ok(None);
                }
                if let Some(value) = self.state.lock().await.get_raw_local(index).await? {
                    return Ok(Some(value));
                }
                if let Some(parent) = dependency_parent.as_ref()
                    && let Some(value) = parent.lock().await.get_raw_local(index).await?
                {
                    return Ok(Some(value));
                }
            } else if let Some(parent) = dependency_parent.as_ref() {
                if let Some(value) = parent.lock().await.get_raw_local(index).await? {
                    return Ok(Some(value));
                }
            } else if let Some(value) = self.state.lock().await.get_raw_local(index).await? {
                return Ok(Some(value));
            }
            if self.kind == SessionKind::Snapshot {
                self.check_snapshot_index(index)?;
                let value = self.family.root.lock().await.get_raw_local(index).await?;
                self.check_snapshot_index(index)?;
                if value.is_some() {
                    return Ok(value);
                }
            }
            if !wait {
                return Ok(None);
            }
            if !counted_wait {
                self.local.waits.fetch_add(1, Ordering::AcqRel);
                counted_wait = true;
            }
            if let Some(onwait) = options.onwait.as_ref() {
                onwait.call(index);
            }
            let onwait = self
                .local
                .onwait
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(onwait) = onwait {
                onwait.call(index);
            }
            let request = self
                .family
                .replicator
                .lock()
                .await
                .request_get(index, options.force);
            options
                .context
                .as_ref()
                .unwrap_or(&self.local.active_requests)
                .track(&request)?;
            self.schedule_replication().await?;
            let waited = self
                .wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline)
                .await;
            drop(request);
            self.schedule_replication().await?;
            waited?;
        }
    }

    /// Return the authenticated tree hash at `length`.
    ///
    /// Hypercore JS first fetches `length - 1` on sparse cores. The block read
    /// drives replication so the Merkle nodes required by `getRoots()` are
    /// available before the hash is calculated.
    pub async fn tree_hash(&self, length: u64) -> Result<[u8; 32], HypercoreError> {
        if length > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::BadArgument {
                context: format!("Invalid tree length {length}"),
            });
        }
        if length > 0 && !self.has(length - 1).await? {
            let _ = self.get(length - 1).await?;
        }
        self.tree_hash_from_state(length).await
    }

    /// Return the authenticated tree hash using only the session's current storage view.
    ///
    /// This is Hypercore 11.35.4's static `Hypercore.treeHashFromStorage(session, length)`
    /// surface. Unlike [`SharedCore::tree_hash`], it does not fetch `length - 1` first and
    /// therefore never turns a sparse tree-hash query into a replication request.
    pub async fn tree_hash_from_storage(
        &self,
        length: Option<u64>,
    ) -> Result<[u8; 32], HypercoreError> {
        let length = match length {
            Some(length) => length,
            None => self.length().await?,
        };
        if length > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::BadArgument {
                context: format!("Invalid tree length {length}"),
            });
        }
        self.tree_hash_from_state(length).await
    }

    async fn tree_hash_from_state(&self, length: u64) -> Result<[u8; 32], HypercoreError> {
        if let Some(branch) = self.branch.as_ref()
            && let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade)
        {
            if length <= branch.base_length() {
                return parent.lock().await.tree_hash(length).await;
            }
            let parent_generation = parent.lock().await.storage.generation();
            if parent_generation == branch.parent_generation.load(Ordering::Acquire) {
                return self.state.lock().await.tree_hash(length).await;
            }
            if let Some(mut effective) = self.effective_branch_state().await? {
                return effective.tree_hash(length).await;
            }
        }
        self.state.lock().await.tree_hash(length).await
    }

    /// Return the exact bytes signed by Hypercore for the tree at `length`/`fork`.
    pub async fn signable(&self, length: u64, fork: u64) -> Result<Box<[u8]>, HypercoreError> {
        if let Some(branch) = self.branch.as_ref()
            && let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade)
        {
            if length <= branch.base_length() {
                return parent.lock().await.signable(length, fork).await;
            }
            let parent_generation = parent.lock().await.storage.generation();
            if parent_generation == branch.parent_generation.load(Ordering::Acquire) {
                return self.state.lock().await.signable(length, fork).await;
            }
            if let Some(mut effective) = self.effective_branch_state().await? {
                return effective.signable(length, fork).await;
            }
        }
        let _ = self.tree_hash(length).await?;
        self.state.lock().await.signable(length, fork).await
    }

    /// Seek a byte offset using this session's default wait and timeout policy.
    pub async fn seek(&self, bytes: u64) -> Result<Option<(u64, u64)>, HypercoreError> {
        self.seek_with_options(bytes, ReadOptions::default()).await
    }

    /// Seek a byte offset with per-call wait and timeout overrides.
    pub async fn seek_with_options(
        &self,
        bytes: u64,
        options: ReadOptions,
    ) -> Result<Option<(u64, u64)>, HypercoreError> {
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let mut events = self.state.lock().await.event_subscribe();
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(timeout_ms);

        // Hypercore JS first requests an upgrade when an encrypted key-addressed
        // session does not know its manifest yet. Padding must remain zero until
        // that authentication metadata arrives.
        loop {
            // Closed Hypercore JS sessions still answer seeks that can be
            // resolved from their retained local tree. Only an unresolved
            // seek observes SESSION_CLOSED.
            if self.closed() {
                break;
            }
            self.ensure_open()?;
            let encrypted = match self.encryption_mode() {
                SessionEncryption::Disabled => false,
                SessionEncryption::Builtin(_) | SessionEncryption::Custom(_) => true,
                SessionEncryption::Inherit => {
                    self.state.lock().await.encryption_configuration().is_some()
                }
            };
            let has_manifest = self.family.root.lock().await.manifest().is_some();
            let needs_manifest = encrypted && !has_manifest;
            if !needs_manifest {
                break;
            }
            let request = self.family.replicator.lock().await.request_upgrade();
            options
                .context
                .as_ref()
                .unwrap_or(&self.local.active_requests)
                .track(&request)?;
            self.schedule_replication().await?;
            let waited = self
                .wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline)
                .await;
            drop(request);
            self.schedule_replication().await?;
            waited?;
        }

        let mut remote_seek: Option<RequestRef> = None;
        loop {
            let padding = self.padding().await?;
            let (value, pending_seek) = {
                let mut core = self.state.lock().await;
                core.seek_with_padding_state(bytes, padding).await?
            };
            if let Some(value) = value {
                drop(remote_seek.take());
                self.schedule_replication().await?;
                return Ok(Some(value));
            }
            self.ensure_open()?;
            if !wait {
                return Ok(None);
            }
            let (start, end) = pending_seek.ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Unresolved seek is missing its remote span".into(),
            })?;
            if let Some(request) = remote_seek.as_ref() {
                if !request.update_seek(start, end) {
                    return Err(HypercoreError::RequestCancelled);
                }
            } else {
                let request = self.family.replicator.lock().await.request_seek(
                    bytes,
                    padding,
                    start,
                    end,
                    options.force,
                );
                options
                    .context
                    .as_ref()
                    .unwrap_or(&self.local.active_requests)
                    .track(&request)?;
                remote_seek = Some(request);
            }
            self.schedule_replication().await?;
            let waited = self
                .wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline)
                .await;
            if let Err(error) = waited {
                drop(remote_seek.take());
                self.schedule_replication().await?;
                return Err(error);
            }
        }
    }

    /// Wait for an authenticated remote head upgrade.
    pub async fn update(&self, options: UpdateOptions) -> Result<bool, HypercoreError> {
        if self.closed() {
            return Ok(false);
        }
        if self.snapshotted() {
            return Ok(false);
        }
        if self.writable() && !options.force {
            return Ok(false);
        }

        // Hypercore JS applies a fully-verified pending reorg before consulting
        // the update wait policy. In particular, `update({ wait: false })` still
        // returns true when a non-eager reorg was already staged by replication.
        let pending_reorg = {
            let mut root = self.family.root.lock().await;
            let mut replicator = self.family.replicator.lock().await;
            match replicator.apply_pending_reorg(&mut root).await? {
                Some((truncate, mut outgoing)) => {
                    outgoing.extend(replicator.schedule(&mut root).await?);
                    let fork = root.fork();
                    Some((truncate, fork, outgoing))
                }
                None => None,
            }
        };
        if let Some(((ancestors, _), fork, outgoing)) = pending_reorg {
            self.enqueue_replication(outgoing).await;
            self.family.broadcast_state(
                &self.family.root,
                HypercoreEvent::Truncate { ancestors, fork },
            );
            return Ok(true);
        }

        let wait = options
            .wait
            .unwrap_or_else(|| self.family.finding_peers.load(Ordering::Acquire) != 0);
        if !wait {
            return Ok(false);
        }

        let before = self.family.root.lock().await.info();
        let mut events = self.family.root.lock().await.event_subscribe();
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let mut finding_peers_changed = self.family.finding_peers_changed.new_receiver();
        let deadline = Self::deadline(options.timeout_ms.unwrap_or(self.timeout_ms));
        loop {
            let request = self.family.replicator.lock().await.request_upgrade();
            options
                .context
                .as_ref()
                .unwrap_or(&self.local.active_requests)
                .track(&request)?;
            self.schedule_replication().await?;
            let now = self.family.root.lock().await.info();
            if now.fork != before.fork || now.length != before.length {
                drop(request);
                self.schedule_replication().await?;
                return Ok(true);
            }
            let may_progress = {
                let root = self.family.root.lock().await;
                self.family.replicator.lock().await.upgrade_may_progress(
                    &root,
                    self.family.finding_peers.load(Ordering::Acquire) != 0,
                )
            };
            if !may_progress {
                drop(request);
                self.schedule_replication().await?;
                return Ok(false);
            }
            let waited = self
                .wait_for_update_replication(
                    &mut events,
                    &mut closed,
                    &mut shutdown,
                    &mut finding_peers_changed,
                    deadline,
                )
                .await;
            drop(request);
            self.schedule_replication().await?;
            waited?;
            let now = self.family.root.lock().await.info();
            if now.fork != before.fork || now.length != before.length {
                return Ok(true);
            }
        }
    }

    fn deadline(timeout_ms: u64) -> Option<Instant> {
        if timeout_ms == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(timeout_ms))
        }
    }

    async fn wait_for_update_replication(
        &self,
        events: &mut super::events::EventReceiver,
        closed: &mut Receiver<()>,
        shutdown: &mut Receiver<()>,
        finding_peers_changed: &mut Receiver<()>,
        deadline: Option<Instant>,
    ) -> Result<(), HypercoreError> {
        let wait_change = async {
            loop {
                let event = events.recv().fuse();
                let close = closed.recv().fuse();
                let family_close = shutdown.recv().fuse();
                let discovery = finding_peers_changed.recv().fuse();
                futures::pin_mut!(event, close, family_close, discovery);
                futures::select! {
                    event = event => match event {
                        Ok(Event::Have(_) | Event::DataUpgrade(_)) => return Ok(()),
                        Ok(_) => continue,
                        Err(_) => return Err(HypercoreError::SessionClosed { context: "Hypercore session closed while waiting".into() }),
                    },
                    _ = discovery => return Ok(()),
                    _ = close => return Err(HypercoreError::SessionClosed { context: "Hypercore session closed while waiting".into() }),
                    _ = family_close => return Err(HypercoreError::SessionClosed { context: "Hypercore session closed while waiting".into() }),
                }
            }
        };
        let Some(deadline) = deadline else {
            return wait_change.await;
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(HypercoreError::RequestTimeout);
        }
        futures::pin_mut!(wait_change);
        let timeout = Delay::new(deadline - now);
        futures::pin_mut!(timeout);
        match select(wait_change, timeout).await {
            Either::Left((result, _)) => result,
            Either::Right(((), _)) => Err(HypercoreError::RequestTimeout),
        }
    }

    async fn wait_for_replication(
        &self,
        events: &mut super::events::EventReceiver,
        closed: &mut Receiver<()>,
        shutdown: &mut Receiver<()>,
        deadline: Option<Instant>,
    ) -> Result<(), HypercoreError> {
        let wait_change = async {
            loop {
                let event = events.recv().fuse();
                let close = closed.recv().fuse();
                let family_close = shutdown.recv().fuse();
                futures::pin_mut!(event, close, family_close);
                futures::select! {
                    event = event => match event {
                        Ok(Event::Have(_) | Event::DataUpgrade(_)) => return Ok(()),
                        Ok(_) => continue,
                        Err(_) => return Err(HypercoreError::SessionClosed { context: "Hypercore session closed while waiting".into() }),
                    },
                    _ = close => return Err(HypercoreError::SessionClosed { context: "Hypercore session closed while waiting".into() }),
                    _ = family_close => return Err(HypercoreError::SessionClosed { context: "Hypercore session closed while waiting".into() }),
                }
            }
        };
        let Some(deadline) = deadline else {
            return wait_change.await;
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(HypercoreError::RequestTimeout);
        }
        futures::pin_mut!(wait_change);
        let timeout = Delay::new(deadline - now);
        futures::pin_mut!(timeout);
        match select(wait_change, timeout).await {
            Either::Left((result, _)) => result,
            Either::Right(((), _)) => Err(HypercoreError::RequestTimeout),
        }
    }

    /// Return whether automatic mark-on-read is enabled for this session.
    pub fn marking(&self) -> bool {
        self.local.marking.load(Ordering::Acquire)
    }

    /// Persist GC marks for `[start, end)` in this session's storage.
    /// Snapshot marks intentionally target the parent storage, matching Hypercore JS.
    pub async fn mark_block(&self, start: u64, end: u64) -> Result<(), HypercoreError> {
        // `markBlock()` awaits opening but does not reject merely because this
        // session handle has closed; retained live storage decides the outcome.
        if self.snapshotted() {
            self.family.root.lock().await.mark_block(start, end).await
        } else {
            self.state.lock().await.mark_block(start, end).await
        }
    }

    /// Clear persisted GC markings for this session's storage.
    pub async fn clear_markings(&self) -> Result<(), HypercoreError> {
        // Match JS `clearMarkings()` post-close behavior for shared live state.
        if self.snapshotted() {
            self.family.root.lock().await.clear_markings().await
        } else {
            self.state.lock().await.clear_markings().await
        }
    }

    /// Enable automatic mark-on-read for this session.
    pub async fn start_marking(&self) -> Result<(), HypercoreError> {
        // JS performs its named/atomic checks and then uses the retained storage;
        // closing one child does not by itself invalidate a still-live shared Core.
        if self.local.marking.load(Ordering::Acquire) {
            return Err(HypercoreError::InvalidOperation {
                context: "Hypercore cannot be gc'ed when already in gc mode".into(),
            });
        }
        match self.kind {
            SessionKind::Named => {
                return Err(HypercoreError::InvalidOperation {
                    context: "Hypercore cannot be gc'ed when a named session".into(),
                });
            }
            SessionKind::Atomic => {
                return Err(HypercoreError::InvalidOperation {
                    context: "Hypercore cannot be gc'ed when an atomic session".into(),
                });
            }
            SessionKind::Default | SessionKind::Snapshot => {}
        }
        self.clear_markings().await?;
        self.local.marking.store(true, Ordering::Release);
        Ok(())
    }

    /// Clear unmarked blocks and finish a mark-and-sweep pass.
    pub async fn sweep(&self) -> Result<crate::ClearOutcome, HypercoreError> {
        self.sweep_with_options(SweepOptions::default()).await
    }

    /// Sweep with Hypercore JS's `{ batchSize }` option.
    pub async fn sweep_with_options(
        &self,
        options: SweepOptions,
    ) -> Result<crate::ClearOutcome, HypercoreError> {
        // Hypercore JS does not reject batchSize=0. Its `clearing.length >=
        // batchSize` check simply flushes every queued clear immediately. The
        // Rust storage engine serializes the same mutations, so zero is a valid
        // compatibility value even though batching is otherwise an execution hint.
        let _batch_size = options.batch_size;

        // JS asserts snapshot status after awaiting the already-settled opening
        // promise, so a closed snapshot still fails as a snapshot rather than as a
        // generic closed session.
        if self.snapshotted() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot sweep a snapshot".into(),
            });
        }

        if self.closed() {
            if self.family.closing.load(Ordering::Acquire) {
                return Err(HypercoreError::SessionClosed {
                    context: "Hypercore session is closed".into(),
                });
            }
            // Pinned JS can finish a closed sweep when every logical block is
            // marked, because it never calls `clear()` in that case. Any mark gap
            // creates a `clear()` promise, which then rejects on `this.closing`.
            if self.state.lock().await.sweep_requires_clear()? {
                return Err(HypercoreError::SessionClosed {
                    context: "cannot clear on a closed session".into(),
                });
            }
        } else {
            self.ensure_open()?;
        }

        let outcome = self.state.lock().await.sweep().await?;
        self.local.marking.store(false, Ordering::Release);
        Ok(outcome)
    }

    /// Clear locally stored blocks in `[start, end)`.
    ///
    /// Ordinary sessions clear the shared parent storage; named and atomic sessions clear only
    /// their branch. Snapshots are read-only and reject clear operations, matching Hypercore JS.
    pub async fn clear(&self, start: u64, end: u64) -> Result<(), HypercoreError> {
        Box::pin(self.clear_inner(start, end)).await
    }

    async fn clear_inner(&self, start: u64, end: u64) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        // Hypercore returns before acquiring a snapshot write batch for empty, reversed, or
        // entirely out-of-range clears, so those no-ops also succeed on snapshots.
        let length = self.length().await?;
        if start >= end || start >= length {
            return Ok(());
        }
        if self.kind == SessionKind::Snapshot {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot clear a snapshot".into(),
            });
        }
        self.rebase_branch_if_parent_changed().await?;
        if let Some(branch) = self.branch.as_ref() {
            let end = end.min(length);
            if (self.kind == SessionKind::Atomic || self.kind == SessionKind::Named)
                && start < branch.base_length()
            {
                // The dependency portion is a logical COW tombstone. Do not
                // physically clear the detached branch copy because its packed
                // data offsets can be stale by the time the atom is published.
                let suffix_start = start.max(branch.base_length());
                if suffix_start < end {
                    self.state.lock().await.clear(suffix_start, end).await?;
                }
                branch.record_clear(start, end)?;
                return Ok(());
            }
            self.state.lock().await.clear(start, end).await?;
            branch.record_clear(start, end)?;
            return Ok(());
        }
        let end = end.min(length);
        self.state.lock().await.clear(start, end).await?;
        self.notify_default_clear(start, end - start).await;
        Ok(())
    }

    /// Clear locally stored blocks and return Hypercore 11's public `diff` result.
    ///
    /// Hypercore JS 11.35.4 currently leaves `cleared.blocks` at zero even when blocks are
    /// removed, so this public compatibility method deliberately preserves that observable quirk.
    pub async fn clear_with_diff(
        &self,
        start: u64,
        end: u64,
    ) -> Result<crate::ClearOutcome, HypercoreError> {
        Box::pin(self.clear(start, end)).await?;
        Ok(crate::ClearOutcome { blocks: 0 })
    }

    async fn wait_for_recovery_if_needed(&self) -> Result<(), HypercoreError> {
        if self.kind != SessionKind::Default {
            return Ok(());
        }
        let original_length = {
            let root = self.family.root.lock().await;
            if root.recovering() == 0 {
                return Ok(());
            }
            root.length()
        };

        self.wait_for_recovery_length(original_length).await
    }

    async fn wait_for_recovery_length(&self, original_length: u64) -> Result<(), HypercoreError> {
        self.wait_for_recovery_length_inner(original_length, false)
            .await
    }

    async fn wait_for_recovery_length_inner(
        &self,
        original_length: u64,
        allow_closed_default: bool,
    ) -> Result<(), HypercoreError> {
        loop {
            if allow_closed_default {
                if self.family.closing.load(Ordering::Acquire) {
                    return Err(HypercoreError::SessionClosed {
                        context: "Hypercore session is closed".into(),
                    });
                }
            } else {
                self.ensure_open()?;
            }
            let selected = self
                .family
                .recovery_peers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let selected_public_keys = recovery_peer_public_keys();
            let ready = self.family.replicator.lock().await.recovery_peers_ready(
                original_length,
                selected.as_ref(),
                selected_public_keys.as_ref(),
            );
            if !ready {
                Delay::new(RECOVERY_RETRY_DELAY).await;
                continue;
            }

            let mut stable = true;
            for _ in 0..RECOVERY_STABILITY_CHECKS {
                Delay::new(RECOVERY_STABILITY_DELAY).await;
                if allow_closed_default {
                    if self.family.closing.load(Ordering::Acquire) {
                        return Err(HypercoreError::SessionClosed {
                            context: "Hypercore session is closed".into(),
                        });
                    }
                } else {
                    self.ensure_open()?;
                }
                if self.state.lock().await.length() != original_length {
                    return Err(HypercoreError::NotWritable);
                }
                let selected = self
                    .family
                    .recovery_peers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                let selected_public_keys = recovery_peer_public_keys();
                if !self.family.replicator.lock().await.recovery_peers_ready(
                    original_length,
                    selected.as_ref(),
                    selected_public_keys.as_ref(),
                ) {
                    stable = false;
                    break;
                }
            }
            if !stable {
                continue;
            }

            if self.state.lock().await.length() != original_length {
                return Err(HypercoreError::NotWritable);
            }
            let mut root = self.family.root.lock().await;
            return root.finish_recovery().await;
        }
    }

    /// Append one block using this session's signing policy.
    pub async fn append(&self, data: &[u8]) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_with_options(data, AppendOptions::default())).await
    }

    /// Append one block with Hypercore's full append option surface.
    pub async fn append_with_options(
        &self,
        data: &[u8],
        options: AppendOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options([data], options)).await
    }

    /// Append a batch using this session's signing policy.
    pub async fn append_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &self,
        batch: B,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options(batch, AppendOptions::default())).await
    }

    /// Append a batch with max-length, signature, key-pair and writable
    /// overrides preserved through the shared-session facade.
    pub async fn append_batch_with_options<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &self,
        batch: B,
        options: AppendOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options_inner(batch, options, None)).await
    }

    /// Append one block with Hypercore JS's async `postappend` hook.
    pub async fn append_with_postappend(
        &self,
        data: &[u8],
        options: AppendOptions<'_>,
        postappend: PostAppendHook,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options_inner([data], options, Some(postappend))).await
    }

    /// Append a batch with Hypercore JS's async `postappend` hook.
    pub async fn append_batch_with_postappend<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &self,
        batch: B,
        options: AppendOptions<'_>,
        postappend: PostAppendHook,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options_inner(batch, options, Some(postappend))).await
    }

    async fn append_batch_with_options_inner<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &self,
        batch: B,
        options: AppendOptions<'_>,
        postappend: Option<PostAppendHook>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.readonly {
            return Err(HypercoreError::NotWritable);
        }
        self.wait_for_recovery_if_needed().await?;
        self.rebase_branch_if_parent_changed().await?;
        let session_key_pair = self
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        // Hypercore JS deliberately does not default named-session appends to
        // `this.keyPair`: named SessionState heads are local/unsigned unless the
        // append call explicitly supplies a key pair or signature.
        let key_pair = if self.kind == SessionKind::Named {
            options.key_pair
        } else {
            options.key_pair.or(session_key_pair.as_ref())
        };
        if self.kind == SessionKind::Default
            && key_pair.and_then(|pair| pair.secret.as_ref()).is_none()
            && options.signature.is_none()
            && !options.writable
        {
            return Err(HypercoreError::NotWritable);
        }
        let encryption_fork = if self.kind == SessionKind::Named || self.kind == SessionKind::Atomic
        {
            Some(self.family.root.lock().await.fork())
        } else {
            None
        };
        let unsigned = self.kind == SessionKind::Named;
        let core_options = AppendOptions {
            max_length: options.max_length,
            signature: options.signature,
            key_pair,
            writable: options.writable || unsigned,
        };
        let batch = batch.as_ref();
        let encoder = self
            .local
            .encode_batch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let value_encoding = self
            .local
            .value_encoding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mode = self.encryption_mode();
        let append_start = self.state.lock().await.length();
        let capture_postappend = postappend.is_some();
        let (outcome, postappend_values) = if let Some(encoder) = encoder {
            // Batch encoders own their API input, so this is the one path where
            // an input copy is unavoidable before application encoding.
            let values: Vec<Vec<u8>> = batch.iter().map(|value| value.as_ref().to_vec()).collect();
            let encoded = encoder.encode_batch(&values)?;
            self.append_prepared_batch(
                &encoded,
                core_options,
                encryption_fork,
                mode,
                append_start,
                false,
                capture_postappend,
            )
            .await?
        } else if let Some(encoding) = value_encoding {
            let mut encoded = Vec::with_capacity(batch.len());
            for value in batch {
                // `_encode()` reads `this.padding` before compact-encoding
                // preencode/encode. Preserve that callback/error ordering for
                // custom providers instead of encoding the whole batch first.
                let padding = usize::try_from(self.padding().await?).map_err(|_| {
                    HypercoreError::BadArgument {
                        context: "Session encryption padding does not fit in usize".into(),
                    }
                })?;
                let value = encoding.encode(value.as_ref())?;
                let length = padding.checked_add(value.len()).ok_or_else(|| {
                    HypercoreError::BadArgument {
                        context: "Encoded application block length overflow".into(),
                    }
                })?;
                let mut block = vec![0u8; length];
                block[padding..].copy_from_slice(&value);
                encoded.push(block);
            }
            self.append_prepared_batch(
                &encoded,
                core_options,
                encryption_fork,
                mode,
                append_start,
                false,
                capture_postappend,
            )
            .await?
        } else {
            // Preserve the caller's borrowed batch all the way into Hypercore.
            // Large Hyperblobs appends otherwise paid for a full duplicate batch.
            self.append_prepared_batch(
                batch,
                core_options,
                encryption_fork,
                mode,
                append_start,
                true,
                capture_postappend,
            )
            .await?
        };
        if let Some(branch) = self.branch.as_ref() {
            branch.record_available(append_start, outcome.length);
            if self.kind == SessionKind::Atomic {
                branch.record_atomic_append(append_start, outcome.length);
            }
        }
        if outcome.length > append_start {
            if let Some(postappend) = postappend {
                postappend
                    .call(postappend_values.unwrap_or_default())
                    .await?;
            }
            self.family
                .broadcast_state(&self.state, HypercoreEvent::Append);
        }
        self.notify_default_append(append_start, outcome.length.saturating_sub(append_start))
            .await;
        Ok(outcome)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters mirror distinct session encoding, encryption, padding, and hook stages"
    )]
    async fn append_prepared_batch<A: AsRef<[u8]>>(
        &self,
        encoded: &[A],
        core_options: AppendOptions<'_>,
        encryption_fork: Option<u64>,
        mode: SessionEncryption,
        append_start: u64,
        apply_session_padding: bool,
        capture_postappend: bool,
    ) -> Result<(AppendOutcome, Option<Vec<Vec<u8>>>), HypercoreError> {
        let manifest_known = self.family.root.lock().await.manifest().is_some();
        let inherited_encryption = match &mode {
            SessionEncryption::Inherit => {
                self.state.lock().await.encryption_configuration().is_some()
            }
            _ => false,
        };
        let needs_encryption = inherited_encryption
            || matches!(
                &mode,
                SessionEncryption::Builtin(_) | SessionEncryption::Custom(_)
            );

        // Hypercore._encode() applies session padding before the public 15 MiB
        // size check. `encodeBatch`, however, bypasses _encode entirely and owns
        // the exact buffers passed into SessionState.append/preappend.
        let padding_context = if apply_session_padding
            && manifest_known
            && matches!(&mode, SessionEncryption::Custom(_))
        {
            Some(self.encryption_context().await?)
        } else {
            None
        };

        let mut owned = if needs_encryption {
            Some(Vec::with_capacity(encoded.len()))
        } else {
            None
        };

        if let Some(blocks) = owned.as_mut() {
            for source in encoded {
                let source = source.as_ref();
                let padding = if !apply_session_padding {
                    0
                } else {
                    match &mode {
                        SessionEncryption::Inherit if inherited_encryption && manifest_known => {
                            crate::crypto::DefaultEncryption::PADDING
                        }
                        SessionEncryption::Builtin(_) if manifest_known => {
                            crate::crypto::DefaultEncryption::PADDING
                        }
                        SessionEncryption::Custom(provider) if manifest_known => provider.padding(
                            padding_context.ok_or_else(|| HypercoreError::InvalidOperation {
                                context: "Custom append padding lost its encryption context".into(),
                            })?,
                            append_start,
                        ),
                        SessionEncryption::Inherit
                        | SessionEncryption::Disabled
                        | SessionEncryption::Builtin(_)
                        | SessionEncryption::Custom(_) => 0,
                    }
                };
                let length = padding.checked_add(source.len()).ok_or_else(|| {
                    HypercoreError::BadArgument {
                        context: "Encoded application block length overflow".into(),
                    }
                })?;
                let mut block = vec![0u8; length];
                block[padding..].copy_from_slice(source);
                blocks.push(block);
            }
            // Hypercore.append finishes _encode for the complete input before
            // entering its separate suggested-size validation loop.
            for block in blocks.iter() {
                if block.len() > crate::MAX_SUGGESTED_BLOCK_SIZE {
                    return Err(HypercoreError::BadArgument {
                        context: format!(
                            "Appended block exceeds the maximum suggested block size ({} bytes)",
                            crate::MAX_SUGGESTED_BLOCK_SIZE
                        ),
                    });
                }
            }
        } else {
            for source in encoded {
                if source.as_ref().len() > crate::MAX_SUGGESTED_BLOCK_SIZE {
                    return Err(HypercoreError::BadArgument {
                        context: format!(
                            "Appended block exceeds the maximum suggested block size ({} bytes)",
                            crate::MAX_SUGGESTED_BLOCK_SIZE
                        ),
                    });
                }
            }
        }

        // SessionState.append checks maxLength only after Hypercore.append has
        // encoded and size-validated the entire batch, and before _setManifest or
        // the preappend encryption hook can have side effects.
        let batch_blocks =
            u64::try_from(encoded.len()).map_err(|_| HypercoreError::BadArgument {
                context: "Append batch length does not fit in u64".into(),
            })?;
        let new_length =
            append_start
                .checked_add(batch_blocks)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Hypercore length overflow".into(),
                })?;
        if core_options.max_length.is_some_and(|max| new_length > max) {
            return Ok((
                AppendOutcome {
                    length: append_start,
                    byte_length: self.state.lock().await.encoded_byte_length(),
                },
                None,
            ));
        }

        // JS stages auth on the single shared Core before preappend encryption.
        // Detached named/atomic SessionStates need the same verifier in memory,
        // but they must not become an independent source of authentication.
        let learned_manifest = if Arc::ptr_eq(&self.state, &self.family.root) {
            self.family
                .root
                .lock()
                .await
                .stage_append_manifest_for_key_pair_volatile(core_options.key_pair)?
        } else {
            let mut root = self.family.root.lock().await;
            let learned =
                root.stage_append_manifest_for_key_pair_volatile(core_options.key_pair)?;
            let mut state = self.state.lock().await;
            if self.kind == SessionKind::Atomic || (self.kind == SessionKind::Named && learned) {
                state.stage_manifest_from_parent(&root)?;
            } else {
                state.stage_manifest_from_parent_volatile(&root)?;
            }
            learned
        };
        if learned_manifest {
            // Core._setManifest emits synchronously before preappend encryption
            // and before the SessionState write batch flushes.
            self.family.broadcast_all(HypercoreEvent::Manifest);
        }

        // The default SessionState writes a newly learned auth record and its
        // append in one storage batch in Hypercore JS. Keep the Rust default
        // state recoverable until both the append and the staged-auth checkpoint
        // have committed.
        let default_auth_transaction = learned_manifest && self.kind == SessionKind::Default;
        if default_auth_transaction {
            self.state.lock().await.storage.begin_transaction()?;
        }

        // The named SessionState owns the one `_setManifest(tx, ...)` write that
        // installed shared auth for this append. Keep its entire append in one
        // recoverable storage transaction. Native Corestore branches can publish
        // auth/head/data together; the legacy seven-file emulation additionally
        // persists the shared root auth before releasing its branch undo log.
        let named_auth_transaction = learned_manifest && self.kind == SessionKind::Named;
        if named_auth_transaction {
            self.state.lock().await.storage.begin_transaction()?;
        }

        let append_options = AppendOptions {
            max_length: None,
            signature: core_options.signature,
            key_pair: core_options.key_pair,
            writable: core_options.writable,
        };

        let append_result = async {
            if let Some(blocks) = owned.as_mut() {
                let fork = encryption_fork.unwrap_or(self.state.lock().await.fork());
                match mode {
                    SessionEncryption::Inherit => {
                        if inherited_encryption {
                            let encryption = self
                                .state
                                .lock()
                                .await
                                .encryption_snapshot()
                                .ok_or_else(|| HypercoreError::InvalidOperation {
                                    context: "Inherited append lost its encryption provider during preappend".into(),
                                })?;
                            for (offset, block) in blocks.iter_mut().enumerate() {
                                encryption.encrypt(append_start + offset as u64, block, fork)?;
                            }
                        }
                    }
                    SessionEncryption::Disabled => {}
                    SessionEncryption::Builtin(provider) => {
                        let encryption = self.builtin_encryption_snapshot(&provider).await;
                        for (offset, block) in blocks.iter_mut().enumerate() {
                            encryption.encrypt(append_start + offset as u64, block, fork)?;
                        }
                    }
                    SessionEncryption::Custom(provider) => {
                        let context = self.encryption_context().await?;
                        for (offset, block) in blocks.iter_mut().enumerate() {
                            provider
                                .encrypt(append_start + offset as u64, block, fork, context)
                                .await?;
                        }
                    }
                }
                self.state
                    .lock()
                    .await
                    .append_session_encoded(blocks, append_options)
                    .await
            } else {
                self.state
                    .lock()
                    .await
                    .append_session_encoded(encoded, append_options)
                    .await
            }
        }
        .await;

        let outcome = match append_result {
            Ok(outcome) => outcome,
            Err(error) if default_auth_transaction => {
                return Err(self
                    .rollback_default_append_transaction(error, core_options.key_pair)
                    .await);
            }
            Err(error) if named_auth_transaction => {
                return Err(self.rollback_named_append_transaction(error).await);
            }
            Err(error) => return Err(error),
        };

        if default_auth_transaction {
            let checkpoint_result = async {
                let mut state = self.state.lock().await;
                state.write_staged_auth_checkpoint().await?;
                state.storage.commit_transaction()?;
                state.mark_staged_auth_checkpoint_durable();
                Ok::<(), HypercoreError>(())
            }
            .await;
            if let Err(error) = checkpoint_result {
                return Err(self
                    .rollback_default_append_transaction(error, core_options.key_pair)
                    .await);
            }
        }

        if named_auth_transaction {
            let native_corestore = self
                .branch
                .as_ref()
                .is_some_and(|branch| branch.native_corestore);

            // Force one final named-state header checkpoint into the same
            // transaction as the append. This is what makes Corestore publish
            // auth/head/data as one database batch instead of leaving the auth
            // only in the live branch header.
            if let Err(error) = self.state.lock().await.write_staged_auth_checkpoint().await {
                return Err(self.rollback_named_append_transaction(error).await);
            }

            if native_corestore {
                let commit = self.state.lock().await.storage.commit_transaction();
                if let Err(error) = commit {
                    return Err(self.rollback_named_append_transaction(error).await);
                }
                self.family
                    .root
                    .lock()
                    .await
                    .mark_staged_auth_checkpoint_durable();
            } else {
                let persist_result = self
                    .family
                    .root
                    .lock()
                    .await
                    .persist_staged_auth_checkpoint()
                    .await;
                if let Err(error) = persist_result {
                    return Err(self.rollback_named_append_transaction(error).await);
                }
                if let Err(error) = self.state.lock().await.storage.commit_transaction() {
                    return Err(self.rollback_named_append_transaction(error).await);
                }
            }
        }

        let postappend_values = if capture_postappend {
            Some(match owned.as_ref() {
                Some(blocks) => blocks.clone(),
                None => encoded
                    .iter()
                    .map(|block| block.as_ref().to_vec())
                    .collect(),
            })
        } else {
            None
        };

        Ok((outcome, postappend_values))
    }

    async fn rollback_default_append_transaction(
        &self,
        error: HypercoreError,
        key_pair: Option<&PartialKeypair>,
    ) -> HypercoreError {
        let (manifest, compat) = {
            let state = self.state.lock().await;
            (state.manifest().cloned(), state.compat())
        };
        {
            let mut state = self.state.lock().await;
            if state.storage.transaction_active()
                && let Err(rollback) = state.storage.rollback_transaction().await
            {
                return HypercoreError::InvalidOperation {
                    context: format!(
                        "Default append failed ({error}) and storage rollback failed ({rollback})"
                    ),
                };
            }
            if let Err(reload) = state.reload_from_storage().await {
                return HypercoreError::InvalidOperation {
                    context: format!(
                        "Default append failed ({error}); storage rolled back but live-state reload failed ({reload})"
                    ),
                };
            }
            let restage = match manifest {
                Some(manifest) => state.stage_manifest_volatile(manifest, compat),
                None => state.stage_append_manifest_for_key_pair_volatile(key_pair),
            };
            if let Err(restage) = restage {
                return HypercoreError::InvalidOperation {
                    context: format!(
                        "Default append failed ({error}); rollback succeeded but shared auth restaging failed ({restage})"
                    ),
                };
            }
        }
        error
    }

    async fn rollback_named_append_transaction(&self, error: HypercoreError) -> HypercoreError {
        {
            let mut state = self.state.lock().await;
            if let Err(rollback) = state.storage.rollback_transaction().await {
                return HypercoreError::InvalidOperation {
                    context: format!(
                        "Named append failed ({error}) and storage rollback failed ({rollback})"
                    ),
                };
            }
            if let Err(reload) = state.reload_from_storage().await {
                return HypercoreError::InvalidOperation {
                    context: format!(
                        "Named append failed ({error}); storage rolled back but live-state reload failed ({reload})"
                    ),
                };
            }
        }
        if !Arc::ptr_eq(&self.state, &self.family.root) {
            let root = self.family.root.lock().await;
            if let Err(sync) = self
                .state
                .lock()
                .await
                .stage_manifest_from_parent_volatile(&root)
            {
                return HypercoreError::InvalidOperation {
                    context: format!(
                        "Named append failed ({error}); rollback succeeded but shared auth restaging failed ({sync})"
                    ),
                };
            }
        }
        error
    }

    /// Truncate this session state.
    pub async fn truncate(
        &self,
        length: u64,
        fork: Option<u64>,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.truncate_with_options(
            length,
            TruncateOptions {
                fork,
                ..TruncateOptions::default()
            },
        ))
        .await
    }

    /// Truncate with external signature and key-pair overrides.
    pub async fn truncate_with_options(
        &self,
        length: u64,
        options: TruncateOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.truncate_with_options_inner(length, options)).await
    }

    async fn truncate_with_options_inner(
        &self,
        length: u64,
        options: TruncateOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.readonly {
            return Err(HypercoreError::NotWritable);
        }
        self.rebase_branch_if_parent_changed().await?;
        let session_key_pair = self
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let key_pair = options.key_pair.or(session_key_pair.as_ref());
        let mut core = self.state.lock().await;
        let old_length = core.length();
        let unsigned = self.kind == SessionKind::Named;
        let core_options = TruncateOptions {
            fork: options.fork,
            signature: options.signature,
            key_pair,
        };
        let outcome = core
            .truncate_session(length, core_options, unsigned)
            .await?;
        let new_fork = core.fork();
        drop(core);
        self.lower_snapshot_compatibility(&self.state, length);
        if let Some(branch) = self.branch.as_ref() {
            if self.kind == SessionKind::Atomic {
                branch.record_atomic_truncate(length, old_length);
            }
            if length < old_length {
                // A detached SessionState truncation shadows the removed tail;
                // otherwise atomic reads would incorrectly fall through to the
                // live parent's still-present blocks.
                branch.record_clear(length, old_length)?;
            }
            if length < branch.base_length() {
                branch.set_base_length(length)?;
                branch.set_base_fork(new_fork)?;
            }
        }
        self.family.broadcast_state(
            &self.state,
            HypercoreEvent::Truncate {
                ancestors: length,
                fork: new_fork,
            },
        );
        self.notify_default_truncate(length, old_length.saturating_sub(length))
            .await;
        Ok(outcome)
    }

    /// Read a user-data value from this session state.
    pub async fn user_data(&self, key: &str) -> Result<Option<Vec<u8>>, HypercoreError> {
        // JS `getUserData()` only waits for initial opening. A closed child that
        // still references an open shared SessionState can therefore keep reading it.
        if self.kind == SessionKind::Atomic
            && let Some(branch) = self.branch.as_ref()
        {
            let touched = branch
                .pending_user_data
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(key);
            if touched {
                return self.state.lock().await.get_user_data(key).await;
            }
            if let Some(parent) = branch.dependency_parent.as_ref().and_then(Weak::upgrade) {
                return parent.lock().await.get_user_data(key).await;
            }
        }
        self.state.lock().await.get_user_data(key).await
    }

    /// Set or remove a user-data value in this session state.
    pub async fn set_user_data(
        &self,
        key: impl Into<String>,
        value: Option<Vec<u8>>,
    ) -> Result<(), HypercoreError> {
        // As in JS `setUserData()`, close itself is not an admission check; the
        // retained session storage decides whether the write is still possible.
        if self.kind == SessionKind::Snapshot {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot set user data on a storage snapshot".into(),
            });
        }
        let key = key.into();
        // Hypercore JS avoids a write when both the existing and replacement
        // values are Buffers with identical bytes. Rust's user-data value type
        // is already byte-only, so the same fast path applies to `Some(Vec)`.
        if let Some(value) = value.as_ref()
            && self.user_data(&key).await?.as_deref() == Some(value.as_slice())
        {
            // An atom's explicit same-value write still owns ordering: a parent
            // change made before atom.flush() must be overwritten by this touch.
            if self.kind == SessionKind::Atomic
                && let Some(branch) = self.branch.as_ref()
            {
                branch
                    .pending_user_data
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(key);
            }
            return Ok(());
        }
        self.state
            .lock()
            .await
            .set_user_data(key.clone(), value)
            .await?;
        if self.kind == SessionKind::Atomic
            && let Some(branch) = self.branch.as_ref()
        {
            // Record only that the key was explicitly touched. The branch state
            // already owns the resulting value (or deletion), so retaining a
            // second potentially multi-megabyte copy here is unnecessary.
            branch
                .pending_user_data
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key);
        }
        Ok(())
    }

    /// Commit a named or atomic branch into this session's state.
    ///
    /// This wrapper preserves the older Rust `length` argument.
    pub async fn commit(
        &self,
        branch: &SharedCore,
        length: Option<u64>,
    ) -> Result<Option<AppendOutcome>, HypercoreError> {
        Box::pin(self.commit_with_options(
            branch,
            CommitOptions {
                length,
                ..CommitOptions::default()
            },
        ))
        .await
    }

    /// Commit with Hypercore 11's signature/keyPair/length/treeLength controls.
    pub async fn commit_with_options(
        &self,
        branch: &SharedCore,
        options: CommitOptions,
    ) -> Result<Option<AppendOutcome>, HypercoreError> {
        Box::pin(self.commit_with_options_inner(branch, options)).await
    }

    async fn commit_with_options_inner(
        &self,
        branch: &SharedCore,
        options: CommitOptions,
    ) -> Result<Option<AppendOutcome>, HypercoreError> {
        // Hypercore JS `commit()` only awaits each session's opening promise. A
        // closed ordinary destination still retains the shared default SessionState,
        // so it can commit while another strong session keeps that state alive.
        branch.ensure_open()?;
        if self.kind != SessionKind::Default {
            return Err(HypercoreError::InvalidOperation {
                context: "Can only commit into default state".into(),
            });
        }
        if !Arc::ptr_eq(&self.family, &branch.family) {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot commit a session from another Hypercore".into(),
            });
        }
        if branch.kind != SessionKind::Named && branch.kind != SessionKind::Atomic {
            return Err(HypercoreError::InvalidOperation {
                context: "Only named or atomic sessions can be committed".into(),
            });
        }
        if Arc::ptr_eq(&self.state, &branch.state) {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot commit a session into itself".into(),
            });
        }
        if self.readonly {
            return Err(HypercoreError::NotWritable);
        }
        self.wait_for_recovery_if_needed().await?;

        let branch_state =
            branch
                .branch
                .as_ref()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Branch session is missing branch state".into(),
                })?;
        let session_key_pair = self
            .local
            .key_pair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let key_pair = options.key_pair.as_ref().or(session_key_pair.as_ref());

        if branch.kind == SessionKind::Atomic {
            if options.signature.is_some() || options.tree_length.is_some() {
                return Err(HypercoreError::BadArgument {
                    context:
                        "signature/treeLength options are not valid for direct atomic publication"
                            .into(),
                });
            }
            let previous_length = self.state.lock().await.length();
            let pending = options
                .length
                .is_none()
                .then(|| branch_state.pending_atomic_tree_event())
                .flatten();
            let result =
                commit_atomic_state(&self.state, branch_state, key_pair, options.length).await?;
            if result.is_some() {
                let fork = self.state.lock().await.fork();
                if options.length.is_none() {
                    self.family.broadcast_atomic_publication(
                        &self.state,
                        pending,
                        previous_length,
                        fork,
                    );
                } else {
                    self.family
                        .broadcast_state(&self.state, HypercoreEvent::Append);
                }
            }
            return Ok(result);
        }

        let mut dst = self.state.lock().await;
        let mut src = branch_state.core.lock().await;
        let target = options.length.unwrap_or(src.length());
        if target > src.length() {
            return Err(HypercoreError::BadArgument {
                context: format!(
                    "Commit length {target} exceeds branch length {}",
                    src.length()
                ),
            });
        }
        let tree_length = options.tree_length.unwrap_or(branch_state.base_length());
        if tree_length > target || tree_length > src.length() {
            return Err(HypercoreError::BadArgument {
                context: format!(
                    "Commit treeLength {tree_length} is outside source prefix 0..={target}"
                ),
            });
        }

        if dst.length() > src.length() || dst.length() > target {
            return Ok(None);
        }
        if dst.length() > tree_length {
            let length = dst.length();
            if dst.tree_hash(length).await? != src.tree_hash(length).await? {
                return Ok(None);
            }
        }

        if dst.length() == target && tree_length >= dst.length() {
            let parent_generation = dst.storage.generation();
            let outcome = AppendOutcome {
                length: dst.length(),
                byte_length: dst.encoded_byte_length(),
            };
            drop(src);
            drop(dst);
            branch_state.finish_named_commit(target, parent_generation);
            self.family
                .broadcast_state(&self.state, HypercoreEvent::Append);
            return Ok(Some(outcome));
        }

        dst.storage.begin_transaction()?;
        let result = async {
            if dst.length() > tree_length {
                dst.truncate_branch(tree_length).await?;
            } else if dst.length() < tree_length {
                let fork = dst.fork();
                dst.stage_sparse_dependency_from(&mut src, tree_length, fork)
                    .await?;
            }

            let outcome = if tree_length < target {
                dst.commit_named_suffix_from(
                    &mut src,
                    tree_length,
                    target,
                    key_pair,
                    options.signature.as_deref(),
                )
                .await?
            } else {
                dst.persist_staged_session_head(key_pair, options.signature.as_deref())
                    .await?
            };
            Ok::<AppendOutcome, HypercoreError>(outcome)
        }
        .await;

        match result {
            Ok(outcome) => {
                dst.storage.commit_transaction()?;
                #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
                if branch_state.native_corestore {
                    src.storage
                        .advance_corestore_named_dependency(tree_length, target)?;
                }
                let parent_generation = dst.storage.generation();
                drop(src);
                drop(dst);
                branch_state.finish_named_commit(target, parent_generation);
                self.family
                    .broadcast_state(&self.state, HypercoreEvent::Append);
                Ok(Some(outcome))
            }
            Err(error) => Err(rollback_transaction_error(&mut dst, error, "Named commit").await),
        }
    }

    /// Read the logical Corestore head/auth source used by Corestore `staticify()`.
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) async fn corestore_staticify_source(
        &self,
    ) -> Result<(u64, u64, Option<(u64, [u8; 32])>), HypercoreError> {
        self.state.lock().await.corestore_staticify_source()
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) async fn audit_corestore_data(
        &self,
        options: crate::storage::CorestoreDataAuditOptions,
    ) -> Result<Option<crate::storage::CorestoreDataAuditStats>, HypercoreError> {
        let mut root = self.family.root.lock().await;
        let audit = root.audit_corestore_data(options)?;
        if !options.dry_run
            && let Some(stats) = audit.as_ref()
        {
            root.reconcile_corestore_audit_tree_ranges(&stats.dropped_tree_ranges)?;
            if stats.dropped_bits > 0 {
                root.reload_corestore_bitfield_after_audit()?;
            }
        }
        Ok(audit)
    }

    /// Compact retained storage for this shared Hypercore family.
    pub async fn compact(&self) -> Result<(), HypercoreError> {
        // `core.compact()` is routed directly to the underlying Core in JS.
        // Let the retained shared storage, rather than this handle's close bit,
        // determine whether compaction is still possible.
        self.family.root.lock().await.compact().await?;
        let branches: Vec<Arc<BranchState>> = {
            let mut registry = self
                .family
                .branches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut live = Vec::with_capacity(registry.len());
            registry.retain(|weak| {
                if let Some(branch) = weak.upgrade() {
                    live.push(branch);
                    true
                } else {
                    false
                }
            });
            live
        };
        for branch in branches {
            branch.core.lock().await.compact().await?;
        }
        Ok(())
    }

    /// Flush this session's persisted state.
    pub async fn flush(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.state.lock().await.flush().await
    }

    /// Destroy the root storage and close every session in this Hypercore family.
    pub async fn purge(&self) -> Result<(), HypercoreError> {
        {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.ensure_open()?;
            self.family.closing.store(true, Ordering::Release);
            self.family.finding_peers.store(0, Ordering::Release);
        }
        let branches: Vec<Arc<BranchState>> = self
            .family
            .branches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for branch in branches {
            let _ = branch.core.lock().await.close().await;
        }
        self.family
            .named
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.family
            .branches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.family
            .snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        for handle in self
            .family
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            if let Some(local) = handle.upgrade() {
                local.closed.store(true, Ordering::Release);
                local.counts_as_js_session.store(false, Ordering::Release);
                local
                    .exclusive_guard
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                local.active.store(false, Ordering::Release);
                local.finding_peers.store(0, Ordering::Release);
                local.active_requests.clear();
                local.fire_corestore_tracker_close();
                local.fire_ongc();
                local.close_event_streams();
                let _ = local.close_signal.try_broadcast(());
            }
        }
        self.family
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.family
            .extension_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.family.strong_sessions.store(0, Ordering::Release);
            self.family.js_active_sessions.store(0, Ordering::Release);
            self.family
                .replication_active_sessions
                .store(0, Ordering::Release);
        }
        let _ = self.family.shutdown.try_broadcast(());
        self.family.root.lock().await.purge().await
    }

    /// Close this session handle. Shared state remains open while non-weak sessions exist.
    pub async fn close(&self) -> Result<(), HypercoreError> {
        if self.local.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.family.retire_extension_local(&self.local);
        self.local
            .exclusive_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        self.local.active_requests.clear();
        self.local.fire_corestore_tracker_close();
        self.local.fire_ongc();
        self.local.close_event_streams();
        let _ = self.local.close_signal.try_broadcast(());
        let (update_root_active, last_strong) = {
            let _lifecycle = self
                .family
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let local_finding_peers = self.local.finding_peers.swap(0, Ordering::AcqRel);
            subtract_saturating(&self.family.finding_peers, local_finding_peers);
            let update_root_active = self.local.active.swap(false, Ordering::AcqRel);
            if update_root_active {
                let _ = decrement_nonzero(&self.family.replication_active_sessions);
            }
            if self
                .local
                .counts_as_js_session
                .swap(false, Ordering::AcqRel)
            {
                let _ = decrement_nonzero(&self.family.js_active_sessions);
            }
            let last_strong =
                !self.weak && decrement_nonzero(&self.family.strong_sessions) == Some(0);
            let mut handles = self
                .family
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            handles.retain(|handle| {
                handle
                    .upgrade()
                    .is_some_and(|local| !Arc::ptr_eq(&local, &self.local))
            });
            if last_strong {
                self.family.closing.store(true, Ordering::Release);
                self.family.finding_peers.store(0, Ordering::Release);
                self.family.js_active_sessions.store(0, Ordering::Release);
                self.family
                    .replication_active_sessions
                    .store(0, Ordering::Release);
                for handle in handles.iter() {
                    if let Some(local) = handle.upgrade() {
                        local.closed.store(true, Ordering::Release);
                        local.counts_as_js_session.store(false, Ordering::Release);
                        local
                            .exclusive_guard
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take();
                        local.active.store(false, Ordering::Release);
                        local.finding_peers.store(0, Ordering::Release);
                        local.active_requests.clear();
                        local.fire_corestore_tracker_close();
                        local.fire_ongc();
                        local.close_event_streams();
                        let _ = local.close_signal.try_broadcast(());
                    }
                }
                handles.clear();
            }
            (update_root_active || last_strong, last_strong)
        };
        if update_root_active {
            self.sync_root_active().await;
        }
        let mut first_error = {
            let mut state = self.state.lock().await;
            if state.corestore_storage_read_only() {
                None
            } else {
                state.flush().await.err()
            }
        };
        if self.kind == SessionKind::Named
            && let Some(branch) = self.branch.as_ref()
            && decrement_nonzero(&branch.open_handles) == Some(0)
        {
            let mut named = self
                .family
                .named
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            named.retain(|_, weak| {
                weak.upgrade()
                    .is_some_and(|candidate| !Arc::ptr_eq(&candidate, branch))
            });
        }
        if last_strong {
            self.family
                .extension_routes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            let branches: Vec<Arc<BranchState>> = self
                .family
                .branches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            for branch in branches {
                if let Err(error) = branch.core.lock().await.close().await
                    && first_error.is_none()
                {
                    first_error = Some(error);
                }
            }
            self.family
                .named
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            self.family
                .branches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            self.family
                .snapshots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            let _ = self.family.shutdown.try_broadcast(());
            if let Err(error) = self.family.root.lock().await.close().await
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
}

impl CoreInfo for SharedCore {
    // Replication in Hypercore JS is attached to the underlying Core, even when invoked from a
    // named, atomic, or snapshot session. Keep this trait view rooted; the inherent
    // `SharedCore::info` method remains session-local.
    async fn info(&self) -> Info {
        self.family.root.lock().await.info()
    }
    async fn key_pair(&self) -> Option<PartialKeypair> {
        self.family.root.lock().await.key_pair().cloned()
    }
}

impl ReplicationMethods for SharedCore {
    async fn verify_and_apply_proof(&self, proof: &Proof) -> Result<bool, ReplicationMethodsError> {
        Ok(self
            .family
            .root
            .lock()
            .await
            .verify_and_apply_proof(proof)
            .await?)
    }
    async fn missing_nodes(&self, index: u64) -> Result<u64, ReplicationMethodsError> {
        Ok(self.family.root.lock().await.missing_nodes(index).await?)
    }
    async fn create_proof(
        &self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
    ) -> Result<Option<Proof>, ReplicationMethodsError> {
        Ok(self
            .family
            .root
            .lock()
            .await
            .create_replication_proof_with_manifest(block, hash, seek, upgrade, false)
            .await?)
    }
    async fn event_subscribe(&self) -> super::events::EventReceiver {
        self.family.root.lock().await.event_subscribe()
    }
}

impl CoreMethods for SharedCore {
    async fn has(&self, index: u64) -> bool {
        SharedCore::has(self, index).await.unwrap_or(false)
    }
    async fn get(&self, index: u64) -> Result<Option<Vec<u8>>, CoreMethodsError> {
        Ok(SharedCore::get(self, index).await?)
    }
    async fn append(&self, data: &[u8]) -> Result<AppendOutcome, CoreMethodsError> {
        Ok(SharedCore::append(self, data).await?)
    }
    async fn append_batch<A: AsRef<[u8]> + Sync, B: AsRef<[A]> + Send>(
        &self,
        batch: B,
    ) -> Result<AppendOutcome, CoreMethodsError> {
        Ok(SharedCore::append_batch(self, batch).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HypercoreBuilder, Storage, crypto::generate_signing_key};

    async fn core_with(values: &[&[u8]]) -> Hypercore {
        let mut core = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap();
        core.append_batch(values).await.unwrap();
        core
    }

    #[async_std::test]
    async fn global_cache_is_shared_across_sessions_but_hidden_after_close() {
        let root: SharedCore = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .global_cache(String::from("shared-cache"))
            .build()
            .await
            .unwrap()
            .into();
        let child = root.session(SessionOptions::default()).await.unwrap();

        let root_cache = root.global_cache().unwrap();
        let child_cache = child.global_cache().unwrap();
        assert!(root_cache.ptr_eq(&child_cache));
        assert_eq!(
            child_cache.downcast_ref::<String>().map(String::as_str),
            Some("shared-cache")
        );

        child.close().await.unwrap();
        assert!(child.global_cache().is_none());
        assert_eq!(
            root.global_cache()
                .and_then(|cache| cache.downcast_ref::<String>().cloned())
                .as_deref(),
            Some("shared-cache")
        );
    }

    #[async_std::test]
    async fn ongc_is_inherited_overridden_and_fires_once_per_removed_session() {
        let inherited = Arc::new(AtomicUsize::new(0));
        let inherited_count = inherited.clone();
        let root: SharedCore = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .ongc(move || {
                inherited_count.fetch_add(1, Ordering::AcqRel);
            })
            .build()
            .await
            .unwrap()
            .into();

        let inherited_child = root.session(SessionOptions::default()).await.unwrap();
        inherited_child.close().await.unwrap();
        inherited_child.close().await.unwrap();
        assert_eq!(inherited.load(Ordering::Acquire), 1);

        let overridden = Arc::new(AtomicUsize::new(0));
        let overridden_count = overridden.clone();
        let overridden_child = root
            .session(SessionOptions {
                ongc: Some(SessionGcHook::new(move || {
                    overridden_count.fetch_add(1, Ordering::AcqRel);
                })),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        overridden_child.close().await.unwrap();
        assert_eq!(overridden.load(Ordering::Acquire), 1);
        assert_eq!(inherited.load(Ordering::Acquire), 1);

        root.close().await.unwrap();
        assert_eq!(inherited.load(Ordering::Acquire), 2);
    }

    #[derive(Debug)]
    struct IndexPaddingEncryption;

    #[async_trait::async_trait]
    impl EncryptionProvider for IndexPaddingEncryption {
        fn padding(&self, _context: EncryptionContext, index: u64) -> usize {
            index as usize
        }

        async fn encrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _fork: u64,
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            Ok(())
        }

        async fn decrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct CountingAppendEncryption {
        padding_calls: Arc<AtomicUsize>,
        encrypt_calls: Arc<AtomicUsize>,
        padding: usize,
    }

    #[async_trait::async_trait]
    impl EncryptionProvider for CountingAppendEncryption {
        fn padding(&self, _context: EncryptionContext, _index: u64) -> usize {
            self.padding_calls.fetch_add(1, Ordering::AcqRel);
            self.padding
        }

        async fn encrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _fork: u64,
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            self.encrypt_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        async fn decrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct IdentityBatchEncoding;

    impl BatchEncoding for IdentityBatchEncoding {
        fn encode_batch(&self, values: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, HypercoreError> {
            Ok(values.to_vec())
        }
    }

    #[derive(Debug)]
    struct FirstOnlyBatchEncoding;

    impl BatchEncoding for FirstOnlyBatchEncoding {
        fn encode_batch(&self, values: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, HypercoreError> {
            Ok(values.first().cloned().into_iter().collect())
        }
    }

    #[derive(Debug)]
    struct OrderedPaddingEncryption(Arc<StdMutex<Vec<&'static str>>>);

    #[async_trait::async_trait]
    impl EncryptionProvider for OrderedPaddingEncryption {
        fn padding(&self, _context: EncryptionContext, _index: u64) -> usize {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push("padding");
            0
        }

        async fn encrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _fork: u64,
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push("encrypt");
            Ok(())
        }

        async fn decrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct OrderedValueEncoding(Arc<StdMutex<Vec<&'static str>>>);

    impl ValueEncoding for OrderedValueEncoding {
        fn encode(&self, value: &[u8]) -> Result<Vec<u8>, HypercoreError> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push("encode");
            Ok(value.to_vec())
        }

        fn decode(&self, value: &[u8]) -> Result<Vec<u8>, HypercoreError> {
            Ok(value.to_vec())
        }
    }

    #[derive(Debug)]
    struct CountingPaddingEncryption(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EncryptionProvider for CountingPaddingEncryption {
        fn padding(&self, _context: EncryptionContext, _index: u64) -> usize {
            self.0.fetch_add(1, Ordering::AcqRel);
            0
        }

        async fn encrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _fork: u64,
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            Ok(())
        }

        async fn decrypt(
            &self,
            _index: u64,
            _block: &mut [u8],
            _context: EncryptionContext,
        ) -> Result<(), HypercoreError> {
            Ok(())
        }
    }

    #[async_std::test]
    async fn session_constructor_encryption_options_match_javascript_precedence() {
        let core = SharedCore::from(core_with(&[b"manifest"]).await);

        let custom_padding_calls = Arc::new(AtomicUsize::new(0));
        let custom = Arc::new(CountingAppendEncryption {
            padding_calls: Arc::clone(&custom_padding_calls),
            encrypt_calls: Arc::new(AtomicUsize::new(0)),
            padding: 3,
        });
        let custom_child = core
            .session(SessionOptions {
                encryption: Some(custom),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(custom_child.padding().await.unwrap(), 3);
        assert_eq!(custom_padding_calls.load(Ordering::Acquire), 1);

        let ignored_custom_calls = Arc::new(AtomicUsize::new(0));
        let ignored_custom = Arc::new(CountingAppendEncryption {
            padding_calls: Arc::clone(&ignored_custom_calls),
            encrypt_calls: Arc::new(AtomicUsize::new(0)),
            padding: 5,
        });
        let keyed_child = core
            .session(SessionOptions {
                encryption: Some(ignored_custom),
                encryption_key: Some([0x33; 32]),
                is_block_key: true,
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(
            keyed_child.padding().await.unwrap(),
            crate::crypto::DefaultEncryption::PADDING as u64
        );
        assert_eq!(ignored_custom_calls.load(Ordering::Acquire), 0);

        let parent_padding_calls = Arc::new(AtomicUsize::new(0));
        core.set_encryption(Some(Arc::new(CountingAppendEncryption {
            padding_calls: Arc::clone(&parent_padding_calls),
            encrypt_calls: Arc::new(AtomicUsize::new(0)),
            padding: 2,
        })))
        .unwrap();
        let child_option_calls = Arc::new(AtomicUsize::new(0));
        let child = core
            .session(SessionOptions {
                encryption: Some(Arc::new(CountingAppendEncryption {
                    padding_calls: Arc::clone(&child_option_calls),
                    encrypt_calls: Arc::new(AtomicUsize::new(0)),
                    padding: 7,
                })),
                encryption_key: Some([0x44; 32]),
                is_block_key: true,
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(child.padding().await.unwrap(), 2);
        assert_eq!(parent_padding_calls.load(Ordering::Acquire), 1);
        assert_eq!(child_option_calls.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn empty_append_skips_custom_encryption_hooks_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let padding_calls = Arc::new(AtomicUsize::new(0));
        core.set_encryption(Some(Arc::new(CountingPaddingEncryption(Arc::clone(
            &padding_calls,
        )))))
        .unwrap();

        let empty: Vec<Vec<u8>> = Vec::new();
        let before = core.length().await.unwrap();
        let outcome = core.append_batch(&empty).await.unwrap();
        assert_eq!(outcome.length, before);
        assert_eq!(padding_calls.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn postappend_runs_after_storage_but_before_append_event_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let events = Arc::new(StdMutex::new(core.subscribe_events()));
        let seen = Arc::new(StdMutex::new(Vec::<Vec<u8>>::new()));
        let callback_events = Arc::clone(&events);
        let callback_seen = Arc::clone(&seen);
        let hook = PostAppendHook::new(move |values| {
            assert!(
                callback_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .recv()
                    .now_or_never()
                    .is_none()
            );
            *callback_seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = values;
            async { Ok(()) }
        });

        let outcome = core
            .append_batch_with_postappend(
                [b"a".as_slice(), b"bc".as_slice()],
                AppendOptions::default(),
                hook,
            )
            .await
            .unwrap();
        assert_eq!(outcome.length, 2);
        assert_eq!(
            *seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec![b"a".to_vec(), b"bc".to_vec()]
        );
        assert_eq!(
            events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .recv()
                .now_or_never(),
            Some(Some(HypercoreEvent::Append))
        );
    }

    #[async_std::test]
    async fn postappend_error_rejects_after_commit_without_append_event_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let mut events = core.subscribe_events();
        let hook = PostAppendHook::new(|_| async {
            Err(HypercoreError::InvalidOperation {
                context: "postappend failed".into(),
            })
        });

        assert!(matches!(
            core.append_with_postappend(b"committed", AppendOptions::default(), hook)
                .await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        assert_eq!(core.length().await.unwrap(), 1);
        assert_eq!(core.get(0).await.unwrap(), Some(b"committed".to_vec()));
        assert!(events.recv().now_or_never().is_none());
    }

    #[async_std::test]
    async fn append_padding_precedes_max_length_but_encryption_does_not() {
        let core = SharedCore::from(core_with(&[]).await);
        let padding_calls = Arc::new(AtomicUsize::new(0));
        let encrypt_calls = Arc::new(AtomicUsize::new(0));
        core.set_encryption(Some(Arc::new(CountingAppendEncryption {
            padding_calls: Arc::clone(&padding_calls),
            encrypt_calls: Arc::clone(&encrypt_calls),
            padding: 0,
        })))
        .unwrap();

        let outcome = core
            .append_batch_with_options(
                [b"a".as_slice(), b"b".as_slice()],
                AppendOptions {
                    max_length: Some(1),
                    ..AppendOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(outcome.length, 0);
        assert_eq!(padding_calls.load(Ordering::Acquire), 2);
        assert_eq!(encrypt_calls.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn blocked_exclusive_session_publishes_push_only_before_lock_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let first = core
            .exclusive_session(SessionOptions::default())
            .await
            .unwrap();

        let contender_core = core.clone();
        let contender = async_std::task::spawn(async move {
            contender_core
                .exclusive_session(SessionOptions {
                    push_only: true,
                    ..SessionOptions::default()
                })
                .await
        });

        async_std::future::timeout(Duration::from_secs(1), async {
            loop {
                if core.family.replicator.lock().await.push_only() {
                    break;
                }
                async_std::task::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("blocked exclusive child must publish pushOnly before acquiring the lease");

        first.close().await.unwrap();
        let second = contender.await.unwrap();
        assert!(second.exclusive());
        second.close().await.unwrap();
    }

    #[async_std::test]
    async fn invalid_checkout_does_not_enable_push_only_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(!core.family.replicator.lock().await.push_only());

        let error = core
            .session(SessionOptions {
                checkout: Some(0),
                push_only: true,
                ..SessionOptions::default()
            })
            .await
            .expect_err("checkout without name/atom must fail before child opening");
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        assert!(
            !core.family.replicator.lock().await.push_only(),
            "rejected session must not leak the child pushOnly side effect"
        );
    }

    #[async_std::test]
    async fn child_sessions_do_not_inherit_parent_codecs_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let order = Arc::new(StdMutex::new(Vec::new()));
        core.set_value_encoding(Some(Arc::new(OrderedValueEncoding(Arc::clone(&order)))))
            .unwrap();
        core.set_batch_encoding(Some(Arc::new(FirstOnlyBatchEncoding)))
            .unwrap();

        let child = core.session(SessionOptions::default()).await.unwrap();
        let outcome = child
            .append_batch([b"a".as_slice(), b"b".as_slice()])
            .await
            .unwrap();
        assert_eq!(outcome.length, 2);
        assert!(
            order
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "parent valueEncoding must not be synthesized into child options"
        );

        let explicit = core
            .session(SessionOptions {
                value_encoding: Some(Arc::new(OrderedValueEncoding(Arc::clone(&order)))),
                encode_batch: Some(Arc::new(FirstOnlyBatchEncoding)),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let outcome = explicit
            .append_batch([b"c".as_slice(), b"d".as_slice()])
            .await
            .unwrap();
        assert_eq!(outcome.length, 3);
        // encodeBatch takes precedence over valueEncoding in pinned Hypercore.
        assert!(
            order
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );

        explicit.set_batch_encoding(None).unwrap();
        explicit.append(b"e").await.unwrap();
        assert_eq!(
            *order
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec!["encode"]
        );
    }

    #[async_std::test]
    async fn value_encoding_reads_padding_before_encoding_each_block() {
        let core = SharedCore::from(core_with(&[]).await);
        let order = Arc::new(StdMutex::new(Vec::new()));
        core.set_encryption(Some(Arc::new(OrderedPaddingEncryption(Arc::clone(&order)))))
            .unwrap();
        core.set_value_encoding(Some(Arc::new(OrderedValueEncoding(Arc::clone(&order)))))
            .unwrap();

        let outcome = core
            .append_batch_with_options(
                [b"a".as_slice(), b"b".as_slice()],
                AppendOptions {
                    max_length: Some(0),
                    ..AppendOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(outcome.length, 0);
        assert_eq!(
            *order
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec!["padding", "encode", "padding", "encode"]
        );
    }

    #[async_std::test]
    async fn encode_batch_bypasses_automatic_encryption_padding() {
        let core = SharedCore::from(core_with(&[]).await);
        let padding_calls = Arc::new(AtomicUsize::new(0));
        let encrypt_calls = Arc::new(AtomicUsize::new(0));
        core.set_encryption(Some(Arc::new(CountingAppendEncryption {
            padding_calls: Arc::clone(&padding_calls),
            encrypt_calls: Arc::clone(&encrypt_calls),
            padding: 4,
        })))
        .unwrap();
        core.set_batch_encoding(Some(Arc::new(IdentityBatchEncoding)))
            .unwrap();

        core.append_batch([b"a".as_slice(), b"bc".as_slice()])
            .await
            .unwrap();

        assert_eq!(padding_calls.load(Ordering::Acquire), 0);
        assert_eq!(encrypt_calls.load(Ordering::Acquire), 2);
        let first = core
            .get_raw_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    raw: true,
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.len(), 1);
    }

    #[async_std::test]
    async fn encode_batch_controls_output_cardinality_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_batch_encoding(Some(Arc::new(FirstOnlyBatchEncoding)))
            .unwrap();

        let outcome = core
            .append_batch([b"first".as_slice(), b"discarded".as_slice()])
            .await
            .unwrap();

        assert_eq!(outcome.length, 1);
        assert_eq!(core.get(0).await.unwrap(), Some(b"first".to_vec()));
        assert_eq!(
            core.get_with_options(
                1,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap(),
            None
        );
    }

    #[async_std::test]
    async fn named_append_does_not_default_to_session_key_pair() {
        let core = SharedCore::from(core_with(&[]).await);
        let named = core
            .session(SessionOptions {
                name: Some("unsigned-named-append".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        named.append(b"local").await.unwrap();
        let proof = named
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(proof.upgrade.unwrap().signature.is_none());
    }

    #[async_std::test]
    async fn authenticated_conflict_emits_before_close_and_freezes_family() {
        let signing_key = generate_signing_key();
        let pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair.clone())
            .build()
            .await
            .unwrap();
        let mut remote = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair)
            .build()
            .await
            .unwrap();
        local.append(b"local").await.unwrap();
        remote.append(b"remote").await.unwrap();
        let proof = remote
            .create_replication_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
                false,
            )
            .await
            .unwrap()
            .unwrap();

        let core = SharedCore::from(local);
        let sibling = core.session(SessionOptions::default()).await.unwrap();
        let handshake_hash = [7; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote_replicator = Replicator::new();
            let (_, handshake, _) = remote_replicator.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        // Hypercore's Peer._onconflict only returns a request-0 proof to peers
        // that have advertised a positive remoteLength on Sync. A bare
        // handshake is not yet a synchronized replication peer.
        core.replication_message(
            peer,
            WireMessage::Sync(crate::messages::WireSync {
                fork: 0,
                length: 1,
                remote_length: 1,
                can_upgrade: false,
                uploading: true,
                downloading: true,
                has_manifest: true,
                allow_push: false,
            }),
        )
        .await
        .unwrap();
        core.replication_outgoing();
        let mut root_events = core.subscribe_events();
        let mut sibling_events = sibling.subscribe_events();

        let observations = core
            .replication_message(
                peer,
                WireMessage::Data(WireData::from_proof(0, proof.clone())),
            )
            .await
            .unwrap();
        assert!(observations.iter().any(|event| matches!(
            event,
            PeerEvent::Conflict { length: 1, fork: 0, proof: seen } if seen == &proof
        )));
        assert!(core.family.root.lock().await.frozen());
        assert!(core.closed());
        assert!(sibling.closed());
        assert!(core.peers().await.is_empty());
        let final_outgoing = core.replication_outgoing_for(peer);
        assert_eq!(final_outgoing.len(), 1);
        match &final_outgoing[0] {
            WireMessage::Data(data) => {
                assert_eq!(data.request, 0);
                assert_eq!(data.fork, 0);
                assert_eq!(
                    data.upgrade
                        .as_ref()
                        .map(|upgrade| (upgrade.start, upgrade.length)),
                    Some((0, 1))
                );
            }
            message => panic!("expected final request-0 conflict proof, got {message:?}"),
        }

        let root_conflict = root_events.recv().await.unwrap();
        let sibling_conflict = sibling_events.recv().await.unwrap();
        let (root_proof, sibling_proof) = match (root_conflict, sibling_conflict) {
            (
                HypercoreEvent::Conflict {
                    length: 1,
                    fork: 0,
                    proof: a,
                },
                HypercoreEvent::Conflict {
                    length: 1,
                    fork: 0,
                    proof: b,
                },
            ) => (a, b),
            other => panic!("expected matching conflict events, got {other:?}"),
        };
        assert!(Arc::ptr_eq(&root_proof, &sibling_proof));
        assert_eq!(root_proof.as_ref(), &proof);
        assert_eq!(root_events.recv().await, Some(HypercoreEvent::Close));
        assert_eq!(sibling_events.recv().await, Some(HypercoreEvent::Close));
    }

    #[async_std::test]
    async fn conflict_header_barrier_failure_freezes_without_publishing_then_retries() {
        let signing_key = generate_signing_key();
        let pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair.clone())
            .build()
            .await
            .unwrap();
        let mut remote = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair)
            .build()
            .await
            .unwrap();
        local.append(b"local").await.unwrap();
        remote.append(b"remote").await.unwrap();
        let proof = remote
            .create_replication_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
                false,
            )
            .await
            .unwrap()
            .unwrap();

        let core = SharedCore::from(local);
        let sibling = core.session(SessionOptions::default()).await.unwrap();
        let handshake_hash = [17; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote_replicator = Replicator::new();
            let (_, handshake, _) = remote_replicator.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        // Hypercore's Peer._onconflict only returns a request-0 proof to peers
        // that have advertised a positive remoteLength on Sync. A bare
        // handshake is not yet a synchronized replication peer.
        core.replication_message(
            peer,
            WireMessage::Sync(crate::messages::WireSync {
                fork: 0,
                length: 1,
                remote_length: 1,
                can_upgrade: false,
                uploading: true,
                downloading: true,
                has_manifest: true,
                allow_push: false,
            }),
        )
        .await
        .unwrap();
        core.replication_outgoing();
        let mut root_events = core.subscribe_events();
        let mut sibling_events = sibling.subscribe_events();
        {
            let mut root = core.family.root.lock().await;
            root.storage.fail_flush_after_for_test(0);
        }

        assert!(
            core.replication_message(
                peer,
                WireMessage::Data(WireData::from_proof(0, proof.clone())),
            )
            .await
            .is_err()
        );
        assert!(core.family.root.lock().await.frozen());
        assert!(!core.closed());
        assert!(!sibling.closed());
        assert!(root_events.recv().now_or_never().is_none());
        assert!(sibling_events.recv().now_or_never().is_none());
        assert!(core.replication_outgoing_for(peer).is_empty());

        let observations = core
            .replication_message(
                peer,
                WireMessage::Data(WireData::from_proof(0, proof.clone())),
            )
            .await
            .unwrap();
        assert!(observations.iter().any(|event| matches!(
            event,
            PeerEvent::Conflict { length: 1, fork: 0, proof: seen } if seen == &proof
        )));
        assert!(core.closed());
        assert!(sibling.closed());
        assert!(matches!(
            root_events.recv().await,
            Some(HypercoreEvent::Conflict {
                length: 1,
                fork: 0,
                ..
            })
        ));
        assert!(matches!(
            sibling_events.recv().await,
            Some(HypercoreEvent::Conflict {
                length: 1,
                fork: 0,
                ..
            })
        ));
        assert_eq!(root_events.recv().await, Some(HypercoreEvent::Close));
        assert_eq!(sibling_events.recv().await, Some(HypercoreEvent::Close));
    }

    #[async_std::test]
    async fn invalid_remote_request_is_published_with_offending_wire_request() {
        let core = SharedCore::from(core_with(&[b"data"]).await);
        let mut events = core.subscribe_events();
        let (peer, _) = core.add_replication_peer(false, [8; 64]).await.unwrap();
        let request = WireRequest {
            id: 17,
            fork: 0,
            block: Some(RequestBlock { index: 0, nodes: 0 }),
            hash: None,
            seek: Some(RequestSeek {
                bytes: 1,
                padding: 1,
            }),
            upgrade: Some(RequestUpgrade {
                start: 0,
                length: 1,
            }),
            manifest: false,
            priority: 0,
        };

        let observations = core
            .replication_message(peer, WireMessage::Request(request.clone()))
            .await
            .unwrap();
        assert!(observations.iter().any(|event| matches!(
            event,
            PeerEvent::InvalidRequest { request: seen, .. } if seen == &request
        )));
        match events.recv().await.unwrap() {
            HypercoreEvent::InvalidRequest {
                request: seen,
                peer: source,
                ..
            } => {
                assert_eq!(seen, request);
                assert_eq!(source, peer);
            }
            event => panic!("expected invalid-request event, got {event:?}"),
        }
    }

    #[async_std::test]
    async fn threshold_invalid_request_is_published_before_terminal_error() {
        let core = SharedCore::from(core_with(&[b"data"]).await);
        let mut events = core.subscribe_events();
        let (peer, _) = core.add_replication_peer(false, [18; 64]).await.unwrap();
        core.replication_outgoing();
        {
            let mut replicator = core.family.replicator.lock().await;
            replicator
                .set_peer_invalid_requests_for_test(
                    peer,
                    crate::replication::replicator::MAX_INVALID_REQUESTS - 1,
                )
                .unwrap();
        }
        let request = WireRequest {
            id: 64,
            fork: 0,
            block: Some(RequestBlock { index: 0, nodes: 0 }),
            hash: None,
            seek: Some(RequestSeek {
                bytes: 1,
                padding: 1,
            }),
            upgrade: Some(RequestUpgrade {
                start: 0,
                length: 1,
            }),
            manifest: false,
            priority: 0,
        };

        assert!(
            core.replication_message(peer, WireMessage::Request(request.clone()))
                .await
                .is_err()
        );
        match events.recv().await.unwrap() {
            HypercoreEvent::InvalidRequest {
                request: seen,
                peer: source,
                ..
            } => {
                assert_eq!(seen, request);
                assert_eq!(source, peer);
            }
            event => panic!("expected threshold invalid-request event, got {event:?}"),
        }
        // `_getProof` throws at the threshold, so JS never reaches the
        // caller's INVALID_REQUEST noData fallback.
        assert!(core.replication_outgoing_for(peer).is_empty());
        assert!(!core.closed());
    }

    #[async_std::test]
    async fn invalid_request_zero_conflict_proof_is_silently_consumed_like_javascript() {
        let signing_key = generate_signing_key();
        let pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let local = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair.clone())
            .allow_push(true)
            .build()
            .await
            .unwrap();
        let mut remote = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair)
            .build()
            .await
            .unwrap();
        remote.append(b"remote").await.unwrap();
        let mut proof = remote
            .create_replication_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        let signature = proof
            .upgrade
            .as_mut()
            .and_then(|upgrade| upgrade.signature.as_mut())
            .expect("signed upgrade proof");
        signature[0] ^= 0xff;
        let response = WireData::from_proof(0, proof);

        let core = SharedCore::from(local);
        let mut events = core.subscribe_events();
        let (peer, _) = core.add_replication_peer(false, [9; 64]).await.unwrap();
        let observations = core
            .replication_message(peer, WireMessage::Data(response))
            .await
            .unwrap();
        assert!(
            observations.is_empty(),
            "request-0 conflict proofs are consumed by checkConflict before normal invalid-data handling: {observations:?}"
        );
        assert!(
            async_std::future::timeout(Duration::from_millis(5), events.recv())
                .await
                .is_err(),
            "pinned Hypercore does not emit verification-error for a rejected request-0 conflict proof"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(feature = "tokio", feature = "async-std"))]
    #[cfg_attr(feature = "tokio", tokio::test)]
    #[cfg_attr(all(not(feature = "tokio"), feature = "async-std"), async_std::test)]
    async fn shared_info_can_include_storage_estimates() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::new_disk(&temp.path().to_path_buf(), false)
            .await
            .unwrap();
        let mut raw = HypercoreBuilder::new(storage).build().await.unwrap();
        raw.append(b"storage-info").await.unwrap();
        let core = SharedCore::from(raw);

        assert!(core.info().await.unwrap().storage.is_none());
        let storage = core.info_with_storage().await.unwrap().storage.unwrap();
        assert!(storage.oplog + storage.tree + storage.blocks + storage.bitfield > 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(feature = "tokio", feature = "async-std"))]
    #[cfg_attr(feature = "tokio", tokio::test)]
    #[cfg_attr(all(not(feature = "tokio"), feature = "async-std"), async_std::test)]
    async fn closed_child_info_keeps_shared_storage_estimates() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::new_disk(&temp.path().to_path_buf(), false)
            .await
            .unwrap();
        let mut raw = HypercoreBuilder::new(storage).build().await.unwrap();
        raw.append(b"storage-info").await.unwrap();
        let core = SharedCore::from(raw);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        let info = child.info_with_storage().await.unwrap();
        assert_eq!(info.length, 0);
        assert_eq!(info.byte_length, 0);
        assert_eq!(info.contiguous_length, 0);
        assert_eq!(info.fork, 0);
        let storage = info.storage.expect("shared root storage remains open");
        assert!(storage.oplog + storage.tree + storage.blocks + storage.bitfield > 0);
    }

    #[async_std::test]
    async fn public_events_follow_session_state_scope() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let sibling = core.session(SessionOptions::default()).await.unwrap();
        let named = core
            .session(SessionOptions {
                name: Some("events-branch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        let mut root_events = core.subscribe_events();
        let mut sibling_events = sibling.subscribe_events();
        let mut named_events = named.subscribe_events();

        core.append(b"default").await.unwrap();
        assert_eq!(root_events.recv().await.unwrap(), HypercoreEvent::Append);
        assert_eq!(sibling_events.recv().await.unwrap(), HypercoreEvent::Append);
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), named_events.recv())
                .await
                .is_err()
        );

        named.append(b"named").await.unwrap();
        assert_eq!(named_events.recv().await.unwrap(), HypercoreEvent::Append);
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), root_events.recv())
                .await
                .is_err()
        );
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), sibling_events.recv())
                .await
                .is_err()
        );

        let fork = named.fork().await.unwrap() + 1;
        named
            .truncate_with_options(
                1,
                TruncateOptions {
                    fork: Some(fork),
                    ..TruncateOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            named_events.recv().await.unwrap(),
            HypercoreEvent::Truncate { ancestors: 1, fork }
        );
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), root_events.recv())
                .await
                .is_err()
        );

        sibling.close().await.unwrap();
        assert_eq!(sibling_events.recv().await.unwrap(), HypercoreEvent::Close);
        assert_eq!(sibling_events.recv().await, None);
        let mut late_events = sibling.subscribe_events();
        assert_eq!(late_events.recv().await, Some(HypercoreEvent::Close));
        assert_eq!(late_events.recv().await, None);
    }

    #[async_std::test]
    async fn closed_session_can_attach_to_retained_core_replicator_like_javascript() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        let handshake_hash = [0x63; 64];
        let (peer, _) = child
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&root, false, handshake_hash);
            handshake
        };
        child
            .accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        child
            .replication_message(
                peer,
                WireMessage::Range(crate::messages::WireRange {
                    drop: false,
                    start: 0,
                    length: 1,
                }),
            )
            .await
            .unwrap();
        assert_eq!(core.peers().await.len(), 1);

        core.close().await.unwrap();
        assert!(matches!(
            child.add_replication_peer(true, handshake_hash).await,
            Err(HypercoreError::SessionClosed { .. })
        ));
    }

    #[async_std::test]
    async fn protocol_channel_tracks_distinct_remote_channel_id() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let handshake_hash = [0x4d; 64];
        let (channel, local_open) = core
            .create_protocol_channel(7, true, handshake_hash)
            .await
            .unwrap();
        assert!(matches!(
            &Frame::decode(&local_open).unwrap()[0],
            Frame::Open { channel_id: 7, .. }
        ));

        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&root, false, handshake_hash);
            handshake
        };
        let discovery_key = core.discovery_key().await.unwrap();
        let remote_open = Frame::open(
            19,
            "hypercore/alpha",
            Some(&discovery_key),
            &remote_handshake,
        )
        .unwrap();
        channel.receive(&remote_open).await.unwrap();
        assert_eq!(channel.remote_channel_id(), Some(19));
        assert_eq!(core.peers().await.len(), 1);

        channel.receive(&Frame::close(19).unwrap()).await.unwrap();
        assert!(core.peers().await.is_empty());
    }

    #[async_std::test]
    async fn public_events_cover_opened_peer_lifecycle_and_remote_contiguous_length() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let mut events = core.subscribe_events();
        let handshake_hash = [0x31; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), events.recv())
                .await
                .is_err()
        );

        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        assert_eq!(
            events.recv().await.unwrap(),
            HypercoreEvent::PeerAdd { peer }
        );

        core.replication_message(
            peer,
            WireMessage::Range(crate::messages::WireRange {
                drop: false,
                start: 0,
                length: 3,
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            events.recv().await.unwrap(),
            HypercoreEvent::RemoteContiguousLength { length: 3 }
        );

        assert!(core.remove_replication_peer(peer).await.unwrap());
        assert_eq!(
            events.recv().await.unwrap(),
            HypercoreEvent::PeerRemove { peer }
        );
    }

    #[async_std::test]
    async fn public_recover_is_a_peer_stability_barrier_even_without_recovering_hint() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        assert_eq!(core.recovering().await.unwrap(), 0);

        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(5), core.recover())
                .await
                .is_err(),
            "JS recover() waits for at least one qualifying recovery peer"
        );

        let handshake_hash = [0x32; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        let (fork, length) = {
            let root = core.family.root.lock().await;
            (root.fork(), root.length())
        };
        core.replication_message(
            peer,
            WireMessage::Sync(crate::messages::WireSync {
                fork,
                length,
                remote_length: length,
                can_upgrade: false,
                uploading: true,
                downloading: true,
                has_manifest: true,
                allow_push: false,
            }),
        )
        .await
        .unwrap();

        async_std::future::timeout(std::time::Duration::from_millis(50), core.recover())
            .await
            .expect("stable peer should satisfy recover barrier")
            .unwrap();
        assert_eq!(core.recovering().await.unwrap(), 0);
    }

    #[async_std::test]
    async fn closed_default_session_recover_uses_live_shared_state() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let closed = core.session(SessionOptions::default()).await.unwrap();

        let handshake_hash = [0x33; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        let (fork, length) = {
            let root = core.family.root.lock().await;
            (root.fork(), root.length())
        };
        core.replication_message(
            peer,
            WireMessage::Sync(crate::messages::WireSync {
                fork,
                length,
                remote_length: length,
                can_upgrade: false,
                uploading: true,
                downloading: true,
                has_manifest: true,
                allow_push: false,
            }),
        )
        .await
        .unwrap();

        closed.close().await.unwrap();
        assert!(closed.closed());
        async_std::future::timeout(std::time::Duration::from_millis(50), closed.recover())
            .await
            .expect("live shared default state should satisfy closed-session recover")
            .unwrap();
    }

    #[async_std::test]
    async fn repair_events_start_before_persistence_and_reuse_the_same_proof() {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut writer = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(key_pair)
            .build()
            .await
            .unwrap();
        for index in 0..30 {
            writer.append(format!("i{index}").as_bytes()).await.unwrap();
        }

        let proof = writer
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: writer.length(),
                }),
                true,
            )
            .await
            .unwrap()
            .expect("full-tree repair proof");
        let mut receiver_core = writer.branch_copy(None).await.unwrap();

        // Delete every persisted head root before wrapping the core. `SharedCore::from`
        // snapshots repair mode to install JS's automatic peer-add recovery hook, so
        // enabling repair only after construction would create an impossible state.
        receiver_core.flush().await.unwrap();
        let roots = receiver_core.tree.roots.clone();
        let deletes = roots
            .iter()
            .map(|node| receiver_core.tree.clear_node(node.index, None))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        receiver_core.storage.flush_infos(&deletes).await.unwrap();
        receiver_core.tree.roots.clear();
        receiver_core.set_repair_mode_for_test(true);
        assert!(receiver_core.repair_mode());

        let receiver = SharedCore::from(receiver_core);

        let handshake_hash = [0x41; 64];
        let (peer, _) = receiver
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&writer, false, handshake_hash);
            handshake
        };
        receiver
            .accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();

        let mut events = receiver.subscribe_events();
        receiver
            .family
            .root
            .lock()
            .await
            .storage
            .fail_flush_after_for_test(0);
        let repair_data = WireData::from_proof(0, proof.clone());
        assert!(
            receiver
                .replication_message(peer, WireMessage::Data(repair_data.clone()))
                .await
                .is_err()
        );
        let failed_attempt_proof = match events.recv().await.unwrap() {
            HypercoreEvent::Repairing { proof } => proof,
            event => panic!("expected repairing before failed persistence, got {event:?}"),
        };
        assert_eq!(failed_attempt_proof.as_ref(), &proof);
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), events.recv())
                .await
                .is_err()
        );
        {
            let root = receiver.family.root.lock().await;
            assert!(!root.storage.transaction_active());
            assert!(root.repair_mode());
        }
        assert!(receiver.family.auto_repair_probes.load(Ordering::Acquire));

        receiver
            .replication_message(peer, WireMessage::Data(repair_data))
            .await
            .unwrap();
        let repairing = match events.recv().await.unwrap() {
            HypercoreEvent::Repairing { proof } => proof,
            event => panic!("expected repairing, got {event:?}"),
        };
        let repaired = match events.recv().await.unwrap() {
            HypercoreEvent::Repaired { proof } => proof,
            event => panic!("expected repaired, got {event:?}"),
        };
        assert!(Arc::ptr_eq(&repairing, &repaired));
        assert_eq!(repairing.as_ref(), &proof);
        assert!(receiver.family.root.lock().await.repair_mode());
        assert!(!receiver.family.auto_repair_probes.load(Ordering::Acquire));

        // The successful `repaired` event removes JS's automatic peer-add recovery
        // listener. Repair mode itself stays set, so this specifically catches the
        // subtle distinction between the safety guard and future auto-probing.
        receiver.replication_outgoing();
        let (later_peer, _) = receiver
            .add_replication_peer(true, [0x52; 64])
            .await
            .unwrap();
        let later_handshake = {
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&writer, false, [0x52; 64]);
            handshake
        };
        receiver
            .accept_replication_handshake(later_peer, &later_handshake)
            .await
            .unwrap();
        let later_outgoing = receiver.replication_outgoing_for(later_peer);
        assert!(!later_outgoing.iter().any(|message| {
            matches!(
                message,
                WireMessage::Request(request) if request.id == 0 && request.upgrade.is_some()
            )
        }));
    }

    #[async_std::test]
    async fn replication_trait_on_named_session_targets_default_core() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let named = core
            .session(SessionOptions {
                name: Some("branch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        named.append(b"branch").await.unwrap();

        assert_eq!(named.info().await.unwrap().length, 2);
        assert_eq!(CoreInfo::info(&named).await.length, 1);

        let proof = ReplicationMethods::create_proof(
            &named,
            Some(RequestBlock { index: 0, nodes: 0 }),
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .expect("root block proof");
        assert_eq!(proof.fork, 0);
        assert_eq!(
            proof
                .block
                .as_ref()
                .and_then(|block| block.value.as_deref()),
            Some(b"root".as_slice())
        );
        assert_eq!(named.get(1).await.unwrap(), Some(b"branch".to_vec()));
    }

    #[async_std::test]
    async fn shared_has_accepts_high_positive_indexes_like_javascript() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let unsafe_index = crate::encoding::JS_MAX_SAFE_UINT + 1;

        assert!(!core.has(unsafe_index).await.unwrap());
        assert!(core.has_range(unsafe_index, unsafe_index).await.unwrap());
        core.clear(unsafe_index, unsafe_index).await.unwrap();
        assert_eq!(
            core.seek_with_options(
                unsafe_index,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                }
            )
            .await
            .unwrap(),
            None
        );
    }

    #[async_std::test]
    async fn sparse_tree_hash_drives_missing_block_request_like_javascript() {
        let mut source = core_with(&[b"a"]).await;
        let expected = source.tree_hash(1).await.unwrap();
        let mut sparse_state = source.branch_copy(None).await.unwrap();
        sparse_state.clear(0, 1).await.unwrap();
        let sparse = SharedCore::from(sparse_state);
        let mut events = sparse.state.lock().await.event_subscribe();
        let pending = {
            let sparse = sparse.clone();
            async_std::task::spawn(async move { sparse.tree_hash(1).await })
        };

        assert!(matches!(
            events.recv().await.unwrap(),
            Event::Get(crate::replication::events::Get { index: 0, .. })
        ));
        let nodes = sparse
            .family
            .root
            .lock()
            .await
            .missing_nodes(0)
            .await
            .unwrap();
        let proof = source
            .create_proof(Some(RequestBlock { index: 0, nodes }), None, None, None)
            .await
            .unwrap()
            .expect("block proof");
        assert!(
            sparse
                .family
                .root
                .lock()
                .await
                .verify_and_apply_proof(&proof)
                .await
                .unwrap()
        );
        assert_eq!(pending.await.unwrap(), expected);
    }

    #[async_std::test]
    async fn tree_hash_from_storage_does_not_fetch_sparse_blocks() {
        let mut source = core_with(&[b"a"]).await;
        let expected = source.tree_hash(1).await.unwrap();
        let mut sparse_state = source.branch_copy(None).await.unwrap();
        sparse_state.clear(0, 1).await.unwrap();
        let sparse = SharedCore::from(sparse_state);

        assert_eq!(sparse.tree_hash_from_storage(None).await.unwrap(), expected);
        assert_eq!(sparse.waits(), 0);
    }

    #[async_std::test]
    async fn decrypt_false_strips_padding_without_decrypting_payload() {
        let key = [42u8; 32];
        let mut state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .encryption_key(key)
            .build()
            .await
            .unwrap();
        state.append(b"hello").await.unwrap();
        let core = SharedCore::from(state);

        let raw = core
            .get_raw_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    raw: true,
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        let encoded = core
            .get_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    decrypt: Some(false),
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            raw.len(),
            encoded.len() + crate::crypto::DefaultEncryption::PADDING
        );
        assert_eq!(
            encoded.as_slice(),
            &raw[crate::crypto::DefaultEncryption::PADDING..]
        );
        assert_ne!(encoded.as_slice(), b"hello");
        assert_eq!(core.get(0).await.unwrap(), Some(b"hello".to_vec()));
    }

    #[async_std::test]
    async fn set_encryption_key_is_session_local_and_inherited_by_children() {
        let core = SharedCore::from(core_with(&[]).await);
        let encrypted = core.session(SessionOptions::default()).await.unwrap();
        let sibling = core.session(SessionOptions::default()).await.unwrap();
        let key = [61u8; 32];

        encrypted.set_encryption_key(key).await.unwrap();
        encrypted.append(b"secret").await.unwrap();

        assert_eq!(encrypted.get(0).await.unwrap(), Some(b"secret".to_vec()));
        let child = encrypted.session(SessionOptions::default()).await.unwrap();
        assert_eq!(child.get(0).await.unwrap(), Some(b"secret".to_vec()));

        let sibling_value = sibling.get(0).await.unwrap().unwrap();
        assert_ne!(sibling_value, b"secret".to_vec());
        assert_eq!(
            sibling_value.len(),
            b"secret".len() + crate::crypto::DefaultEncryption::PADDING
        );
        assert_eq!(core.get(0).await.unwrap(), Some(sibling_value));
    }

    #[async_std::test]
    async fn set_block_encryption_key_uses_direct_block_key() {
        let core = SharedCore::from(core_with(&[]).await);
        let encrypted = core.session(SessionOptions::default()).await.unwrap();
        let block_key = [73u8; 32];
        encrypted.set_block_encryption_key(block_key).await.unwrap();
        encrypted.append(b"x").await.unwrap();

        let raw = encrypted
            .get_raw_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    raw: true,
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        let (hypercore_key, fork, compat) = {
            let state = core.state.lock().await;
            (*state.key(), state.fork(), state.compat())
        };
        let encryption = crate::crypto::DefaultEncryption::new_with_profile(
            block_key,
            &hypercore_key,
            true,
            compat,
            crate::CompatibilityProfile::Js11_35_2Strict,
        );
        let mut expected = vec![0u8; crate::crypto::DefaultEncryption::PADDING + 1];
        expected[crate::crypto::DefaultEncryption::PADDING] = b'x';
        encryption.encrypt(0, &mut expected, fork).unwrap();
        assert_eq!(raw, expected);
        assert_eq!(encrypted.get(0).await.unwrap(), Some(b"x".to_vec()));
    }

    #[async_std::test]
    async fn set_encryption_key_after_short_plaintext_matches_js_padding_slice() {
        let core = SharedCore::from(core_with(&[b"old"]).await);
        let encrypted = core.session(SessionOptions::default()).await.unwrap();
        encrypted.set_encryption_key([91u8; 32]).await.unwrap();

        assert_eq!(encrypted.get(0).await.unwrap(), Some(Vec::new()));
        encrypted.append(b"new").await.unwrap();
        assert_eq!(encrypted.get(1).await.unwrap(), Some(b"new".to_vec()));
    }

    #[async_std::test]
    async fn identical_user_data_buffer_skips_storage_write() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("same", Some(b"value".to_vec()))
            .await
            .unwrap();
        {
            let mut root = core.family.root.lock().await;
            root.storage.fail_flush_after_for_test(0);
        }

        core.set_user_data("same", Some(b"value".to_vec()))
            .await
            .unwrap();
        assert!(
            core.set_user_data("same", Some(b"different".to_vec()))
                .await
                .is_err()
        );
        assert_eq!(
            core.user_data("same").await.unwrap(),
            Some(b"value".to_vec())
        );
    }

    #[async_std::test]
    async fn session_user_data_option_uses_session_state_scope() {
        let core = SharedCore::from(core_with(&[]).await);
        let child = core
            .session(SessionOptions {
                user_data: vec![("shared".into(), b"child".to_vec())],
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(
            child.user_data("shared").await.unwrap().as_deref(),
            Some(b"child".as_slice())
        );
        assert_eq!(
            core.user_data("shared").await.unwrap().as_deref(),
            Some(b"child".as_slice())
        );

        let named = core
            .session(SessionOptions {
                name: Some("initial-user-data".into()),
                user_data: vec![("local".into(), b"named".to_vec())],
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(
            named.user_data("local").await.unwrap().as_deref(),
            Some(b"named".as_slice())
        );
        assert_eq!(core.user_data("local").await.unwrap(), None);
    }

    #[async_std::test]
    async fn rejected_snapshot_user_data_does_not_leak_session_lifecycle() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let before = core.active_sessions();
        let result = core
            .session(SessionOptions {
                snapshot: true,
                user_data: vec![("x".into(), b"nope".to_vec())],
                ..SessionOptions::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        assert_eq!(core.active_sessions(), before);
    }

    #[async_std::test]
    async fn readonly_session_can_write_local_user_data() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let readonly = core
            .session(SessionOptions {
                writable: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(!readonly.writable());

        readonly
            .set_user_data("local", Some(b"value".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            core.user_data("local").await.unwrap(),
            Some(b"value".to_vec())
        );
    }

    #[async_std::test]
    async fn snapshot_byte_length_stays_frozen_when_session_encryption_changes() {
        let core = SharedCore::from(core_with(&[b"abc"]).await);
        let snapshot = core.snapshot().await.unwrap();
        assert_eq!(snapshot.byte_length().await.unwrap(), 3);

        snapshot
            .set_encryption(Some(Arc::new(IndexPaddingEncryption)))
            .unwrap();

        assert_eq!(snapshot.padding().await.unwrap(), 1);
        assert_eq!(snapshot.byte_length().await.unwrap(), 3);
        let info = snapshot.info().await.unwrap();
        assert_eq!(info.byte_length, 3);
        assert_eq!(info.padding, 1);
    }

    #[async_std::test]
    async fn named_snapshot_custom_padding_uses_frozen_public_length() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let named = core
            .session(SessionOptions {
                name: Some("padding-snapshot".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let snapshot = named.snapshot().await.unwrap();
        snapshot
            .set_encryption(Some(Arc::new(IndexPaddingEncryption)))
            .unwrap();

        assert_eq!(snapshot.length().await.unwrap(), 1);
        assert_eq!(snapshot.padding().await.unwrap(), 1);

        named.append(b"b").await.unwrap();
        assert_eq!(named.length().await.unwrap(), 2);
        assert_eq!(snapshot.length().await.unwrap(), 1);
        assert_eq!(snapshot.padding().await.unwrap(), 1);
    }

    #[async_std::test]
    async fn default_manifest_write_is_atomic_with_first_append() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let pair = PartialKeypair {
            public,
            secret: Some(signing_key),
        };
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        core.set_encryption_key([91u8; 32]).await.unwrap();
        let mut events = core.subscribe_events();

        // The manifest becomes visible before preappend, but the short
        // manifestless encrypted buffer makes preappend fail. No auth or tree
        // mutation may become durable from the failed write batch.
        assert!(
            core.append_with_options(
                b"x",
                AppendOptions {
                    key_pair: Some(&pair),
                    ..AppendOptions::default()
                },
            )
            .await
            .is_err()
        );
        assert_eq!(events.recv().await, Some(HypercoreEvent::Manifest));
        let manifest = core.manifest().await.unwrap().expect("staged manifest");
        assert_eq!(core.length().await.unwrap(), 0);

        // An unrelated header mutation after the failure must not accidentally
        // publish the failed append's auth record.
        core.set_user_data("touch", Some(b"root".to_vec()))
            .await
            .unwrap();
        let durable_failed = core
            .family
            .root
            .lock()
            .await
            .storage
            .clone_memory()
            .await
            .unwrap();
        let reopened_failed = HypercoreBuilder::new(durable_failed)
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(reopened_failed.manifest().is_none());
        assert_eq!(reopened_failed.length(), 0);

        core.set_encryption(None).unwrap();
        core.append_with_options(
            b"ok",
            AppendOptions {
                key_pair: Some(&pair),
                ..AppendOptions::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(core.length().await.unwrap(), 1);

        let durable_success = core
            .family
            .root
            .lock()
            .await
            .storage
            .clone_memory()
            .await
            .unwrap();
        let reopened_success = HypercoreBuilder::new(durable_success)
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        // `_setManifest` is not retried after the failed first write batch: the
        // live Core still knows the manifest, but this later append only writes
        // its tree/data state. Reopening therefore still has no durable auth.
        assert_eq!(core.manifest().await.unwrap(), Some(manifest));
        assert!(reopened_success.manifest().is_none());
        assert_eq!(reopened_success.length(), 1);
    }

    #[async_std::test]
    async fn named_append_with_explicit_signer_promotes_shared_core_auth() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let pair = PartialKeypair {
            public,
            secret: Some(signing_key),
        };
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        let named = core
            .session(SessionOptions {
                name: Some("named-auth-promote".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let mut events = named.subscribe_events();

        named
            .append_with_options(
                b"branch",
                AppendOptions {
                    key_pair: Some(&pair),
                    ..AppendOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(events.recv().await, Some(HypercoreEvent::Manifest));
        assert_eq!(events.recv().await, Some(HypercoreEvent::Append));
        let root_manifest = core.manifest().await.unwrap();
        assert!(root_manifest.is_some());
        assert_eq!(named.manifest().await.unwrap(), root_manifest);
        assert_eq!(named.length().await.unwrap(), 1);

        // Legacy named-session storage persists the shared auth checkpoint on
        // the root, so rebuilding root indexes must retain the manifest.
        core.family
            .root
            .lock()
            .await
            .reload_from_storage()
            .await
            .unwrap();
        assert_eq!(core.manifest().await.unwrap(), root_manifest);
    }

    #[async_std::test]
    async fn named_manifest_stays_staged_when_preappend_encryption_fails() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let pair = PartialKeypair {
            public,
            secret: Some(signing_key),
        };
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        let named = core
            .session(SessionOptions {
                name: Some("named-auth-encryption-failure".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        named.set_encryption_key([77u8; 32]).await.unwrap();
        let mut events = named.subscribe_events();

        assert!(
            named
                .append_with_options(
                    b"x",
                    AppendOptions {
                        key_pair: Some(&pair),
                        ..AppendOptions::default()
                    },
                )
                .await
                .is_err()
        );

        assert_eq!(events.recv().await, Some(HypercoreEvent::Manifest));
        let manifest = core
            .family
            .root
            .lock()
            .await
            .manifest()
            .cloned()
            .expect("staged manifest");
        assert!(named.state.lock().await.manifest().is_some());
        assert_eq!(named.length().await.unwrap(), 0);
        assert!(!named.state.lock().await.storage.transaction_active());

        // Neither the shared root nor the detached named storage may turn the
        // abandoned `_setManifest` write into durable auth later.
        core.set_user_data("root-touch", Some(b"x".to_vec()))
            .await
            .unwrap();
        named
            .set_user_data("named-touch", Some(b"y".to_vec()))
            .await
            .unwrap();
        let durable_root = core
            .family
            .root
            .lock()
            .await
            .storage
            .clone_memory()
            .await
            .unwrap();
        let reopened_root = HypercoreBuilder::new(durable_root)
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(reopened_root.manifest().is_none());

        named.set_encryption(None).unwrap();
        named
            .append_with_options(
                b"retry",
                AppendOptions {
                    key_pair: Some(&pair),
                    ..AppendOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(core.manifest().await.unwrap(), Some(manifest));
        // `_setManifest` is one-shot: the retry does not manufacture a new auth
        // write after the first named write batch was abandoned.
        let durable_retry = core
            .family
            .root
            .lock()
            .await
            .storage
            .clone_memory()
            .await
            .unwrap();
        let reopened_retry = HypercoreBuilder::new(durable_retry)
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(reopened_retry.manifest().is_none());
    }

    #[async_std::test]
    async fn named_auth_persistence_failure_rolls_back_branch_and_retry_succeeds() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let pair = PartialKeypair {
            public,
            secret: Some(signing_key),
        };
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        let named = core
            .session(SessionOptions {
                name: Some("named-auth-root-failure".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        core.family
            .root
            .lock()
            .await
            .storage
            .fail_flush_after_for_test(0);

        let first = named
            .append_with_options(
                b"branch",
                AppendOptions {
                    key_pair: Some(&pair),
                    ..AppendOptions::default()
                },
            )
            .await;
        assert!(first.is_err());
        assert_eq!(named.length().await.unwrap(), 0);
        assert!(core.family.root.lock().await.manifest().is_some());
        assert!(named.state.lock().await.manifest().is_some());
        assert!(!core.family.root.lock().await.storage.transaction_active());
        assert!(!named.state.lock().await.storage.transaction_active());

        named
            .append_with_options(
                b"branch",
                AppendOptions {
                    key_pair: Some(&pair),
                    ..AppendOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(named.length().await.unwrap(), 1);
        assert_eq!(
            named.get(0).await.unwrap().as_deref(),
            Some(b"branch".as_slice())
        );
    }

    #[async_std::test]
    async fn session_constructor_manifest_installs_shared_auth_and_emits_manifest() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let manifest = crate::crypto::default_signer_manifest(public.to_bytes());
        let key = crate::crypto::manifest_hash(&manifest).unwrap();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(key)
            .build()
            .await
            .unwrap();
        assert!(state.manifest().is_none());
        let core = SharedCore::from(state);
        let mut events = core.subscribe_events();

        let child = core
            .session(SessionOptions {
                manifest: Some(manifest.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        assert_eq!(events.recv().await, Some(HypercoreEvent::Manifest));
        assert_eq!(core.manifest().await.unwrap(), Some(manifest.clone()));
        assert_eq!(child.manifest().await.unwrap(), Some(manifest));
    }

    #[async_std::test]
    async fn session_constructor_manifest_runs_after_user_data_like_javascript() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let manifest = crate::crypto::default_signer_manifest(public.to_bytes());
        let key = crate::crypto::manifest_hash(&manifest).unwrap();
        let wrong_manifest = crate::crypto::default_signer_manifest([41; 32]);
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(key)
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);

        let opened = core
            .session(SessionOptions {
                user_data: vec![("before-manifest".into(), b"persisted".to_vec())],
                manifest: Some(wrong_manifest),
                ..SessionOptions::default()
            })
            .await;

        assert!(opened.is_err());
        assert!(core.manifest().await.unwrap().is_none());
        assert_eq!(
            core.user_data("before-manifest").await.unwrap().as_deref(),
            Some(b"persisted".as_slice())
        );
    }

    #[async_std::test]
    async fn named_branch_syncs_noncompat_verifier_when_root_learns_manifest_late() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let manifest = crate::crypto::default_signer_manifest(public.to_bytes());
        let key = crate::crypto::manifest_hash(&manifest).unwrap();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(key)
            .build()
            .await
            .unwrap();
        assert!(state.manifest().is_none());
        let core = SharedCore::from(state);
        let named = core
            .session(SessionOptions {
                name: Some("late-auth".into()),
                key_pair: Some(PartialKeypair {
                    public,
                    secret: Some(signing_key),
                }),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(named.state.lock().await.manifest().is_none());

        core.family
            .root
            .lock()
            .await
            .set_manifest(manifest.clone())
            .await
            .unwrap();
        assert_eq!(named.manifest().await.unwrap(), Some(manifest));

        named.append(b"branch").await.unwrap();
        assert!(named.state.lock().await.manifest().is_some());
        assert_eq!(
            named.get(0).await.unwrap().as_deref(),
            Some(b"branch".as_slice())
        );
    }

    #[async_std::test]
    async fn named_session_late_manifest_exposes_pinned_default_encryption_reload_bug() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .encryption_key([7u8; 32])
            .build()
            .await
            .unwrap();
        assert!(state.manifest().is_none());
        let core = SharedCore::from(state);
        let named = core
            .session(SessionOptions {
                name: Some("manifest-late".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        assert!(named.manifest().await.unwrap().is_none());
        assert_eq!(named.padding().await.unwrap(), 0);

        core.set_key_pair(Some(PartialKeypair {
            public,
            secret: Some(signing_key),
        }))
        .unwrap();
        let error = core
            .append(b"root")
            .await
            .expect_err("pinned DefaultEncryption._reload uses nonexistent deriveKeys properties");
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));

        // Manifest publication precedes encryption, so the failed append still
        // updates the shared manifest exactly like pinned Hypercore.
        let manifest = core.manifest().await.unwrap();
        assert!(manifest.is_some());
        assert_eq!(named.manifest().await.unwrap(), manifest);
        assert_eq!(
            named.manifest_raw().await.unwrap(),
            core.manifest_raw().await.unwrap()
        );
        assert_eq!(core.length().await.unwrap(), 0);
    }

    #[async_std::test]
    async fn named_set_encryption_key_uses_shared_compat_after_late_manifest() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(!state.compat());
        let core = SharedCore::from(state);
        let named = core
            .session(SessionOptions {
                name: Some("late-encryption-compat".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(!named.state.lock().await.compat());

        core.set_key_pair(Some(PartialKeypair {
            public,
            secret: Some(signing_key),
        }))
        .unwrap();
        core.append(b"root").await.unwrap();
        assert!(core.family.root.lock().await.compat());
        assert!(!named.state.lock().await.compat());

        named.set_encryption_key([9u8; 32]).await.unwrap();
        let outcome = named.append(b"branch").await.unwrap();
        assert_eq!(outcome.length, 1);
        assert_eq!(
            named.get(0).await.unwrap().as_deref(),
            Some(b"branch".as_slice())
        );
    }

    #[async_std::test]
    async fn local_manifest_event_precedes_preappend_encryption_failure() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(state.manifest().is_none());
        let core = SharedCore::from(state);
        core.set_key_pair(Some(PartialKeypair {
            public,
            secret: Some(signing_key),
        }))
        .unwrap();
        core.set_encryption_key([93u8; 32]).await.unwrap();
        let mut events = core.subscribe_events();

        assert!(core.append(b"x").await.is_err());
        assert_eq!(events.recv().await, Some(HypercoreEvent::Manifest));
        assert!(core.family.root.lock().await.manifest().is_some());
        assert_eq!(core.length().await.unwrap(), 0);
    }

    #[async_std::test]
    async fn session_set_key_pair_promotes_manifestless_compat_core_on_append() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(state.manifest().is_none());
        let core = SharedCore::from(state);

        core.set_key_pair(Some(PartialKeypair {
            public,
            secret: Some(signing_key),
        }))
        .unwrap();
        assert!(!core.writable());
        core.append(b"compat").await.unwrap();

        assert!(core.state.lock().await.compat());
        assert!(core.state.lock().await.manifest().is_some());
        assert_eq!(core.get(0).await.unwrap(), Some(b"compat".to_vec()));
    }

    #[async_std::test]
    async fn session_key_pair_getter_uses_header_before_parent_override() {
        let core = SharedCore::from(core_with(&[]).await);
        let inherited = core.key_pair().expect("root key pair");
        let child = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(
            child.key_pair().as_ref().map(|pair| pair.public),
            Some(inherited.public)
        );

        child.set_key_pair(None).unwrap();
        assert!(child.key_pair().is_none());
        assert_eq!(
            core.key_pair().as_ref().map(|pair| pair.public),
            Some(inherited.public)
        );

        let grandchild = child.session(SessionOptions::default()).await.unwrap();
        assert_eq!(
            grandchild.key_pair().as_ref().map(|pair| pair.public),
            Some(inherited.public)
        );
    }

    #[async_std::test]
    async fn session_key_pair_falls_back_to_parent_when_core_header_has_none() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(state.key_pair().is_none());
        let core = SharedCore::from(state);
        core.set_key_pair(Some(PartialKeypair {
            public,
            secret: Some(signing_key),
        }))
        .unwrap();

        let child = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(
            child.key_pair().as_ref().map(|pair| pair.public),
            Some(public)
        );

        child.set_key_pair(None).unwrap();
        let grandchild = child.session(SessionOptions::default()).await.unwrap();
        assert!(grandchild.key_pair().is_none());
    }

    #[async_std::test]
    async fn public_only_session_key_pair_stays_non_writable_and_does_not_stage_manifest() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        core.set_key_pair(Some(PartialKeypair {
            public,
            secret: None,
        }))
        .unwrap();

        assert!(!core.writable());
        assert!(matches!(
            core.append(b"x").await,
            Err(HypercoreError::NotWritable)
        ));
        assert!(core.state.lock().await.manifest().is_none());
    }

    #[async_std::test]
    async fn session_set_key_pair_keeps_public_writable_snapshot_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(core.writable());

        core.set_key_pair(None).unwrap();
        assert!(core.writable());
        assert!(matches!(
            core.append(b"x").await,
            Err(HypercoreError::NotWritable)
        ));
    }

    #[async_std::test]
    async fn closed_session_set_key_pair_still_updates_javascript_property() {
        let core = SharedCore::from(core_with(&[]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();
        child.set_key_pair(None).unwrap();
        assert!(child.key_pair().is_none());

        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        child
            .set_key_pair(Some(PartialKeypair {
                public,
                secret: Some(signing_key),
            }))
            .unwrap();
        assert_eq!(
            child.key_pair().as_ref().map(|pair| pair.public),
            Some(public)
        );
    }

    #[async_std::test]
    async fn contiguous_length_uses_default_core_state_for_nondefault_sessions() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let named = core
            .session(SessionOptions {
                name: Some("contiguous".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        named.append(b"named-only").await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(named.length().await.unwrap(), 3);
        assert_eq!(core.contiguous_length().await.unwrap(), 2);
        assert_eq!(named.contiguous_length().await.unwrap(), 2);
        assert_eq!(named.info().await.unwrap().contiguous_length, 2);

        let snapshot = core.snapshot().await.unwrap();
        core.append(b"root-only").await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 2);
        assert_eq!(core.contiguous_length().await.unwrap(), 3);
        assert_eq!(snapshot.contiguous_length().await.unwrap(), 3);
    }

    #[async_std::test]
    async fn closed_session_encryption_setters_remain_mutable_like_javascript() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        child.set_encryption_key([7; 32]).await.unwrap();
        assert_eq!(
            child.padding().await.unwrap(),
            crate::crypto::DefaultEncryption::PADDING as u64
        );
        assert_eq!(
            child.info().await.unwrap().padding,
            crate::crypto::DefaultEncryption::PADDING as u64
        );

        child.set_encryption(None).unwrap();
        assert_eq!(child.padding().await.unwrap(), 0);
    }

    #[async_std::test]
    async fn closed_child_can_set_group_and_manage_marks_on_live_shared_core() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        let group = [0x42; 32];
        child.set_group(group).await.unwrap();
        assert_eq!(core.group().await.unwrap(), Some(group));

        child.mark_block(1, 2).await.unwrap();
        child.clear_markings().await.unwrap();
        child.start_marking().await.unwrap();
        assert!(child.marking());
        child.clear_markings().await.unwrap();
        child.compact().await.unwrap();
    }

    #[async_std::test]
    async fn set_active_is_a_noop_after_close_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        assert!(!child.active());
        child.set_active(true).await.unwrap();
        assert!(!child.active());
    }

    #[async_std::test]
    async fn closed_child_can_still_access_shared_user_data_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("before", Some(b"one".to_vec()))
            .await
            .unwrap();
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        assert_eq!(
            child.user_data("before").await.unwrap().as_deref(),
            Some(b"one".as_slice())
        );
        child
            .set_user_data("after", Some(b"two".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            core.user_data("after").await.unwrap().as_deref(),
            Some(b"two".as_slice())
        );
    }

    #[async_std::test]
    async fn closed_encrypted_session_keeps_provider_padding() {
        let mut state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .encryption_key([3u8; 32])
            .build()
            .await
            .unwrap();
        state.append(b"a").await.unwrap();
        let core = SharedCore::from(state);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();

        let info = child.info().await.unwrap();
        assert_eq!(info.length, 0);
        assert_eq!(info.byte_length, 0);
        assert_eq!(info.fork, 0);
        assert_eq!(
            info.padding,
            crate::crypto::DefaultEncryption::PADDING as u64
        );
    }

    #[async_std::test]
    async fn id_encodes_public_key_not_discovery_key() {
        let core = SharedCore::from(core_with(&[]).await);
        let key = core.key().await.unwrap();
        let discovery_key = core.discovery_key().await.unwrap();

        assert_eq!(core.id(), crate::encode_id(&key));
        assert_ne!(core.id(), crate::encode_id(&discovery_key));

        let child = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(child.id(), core.id());
        child.close().await.unwrap();
        assert_eq!(child.id(), core.id());
    }

    #[async_std::test]
    async fn closed_session_keeps_javascript_readonly_query_semantics() {
        let core = SharedCore::from(core_with(&[b"abc", b"de"]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        let expected_key = child.key().await.unwrap();
        let expected_discovery_key = child.discovery_key().await.unwrap();
        let expected_manifest = child.manifest().await.unwrap();
        let expected_key_pair = child.key_pair();
        let expected_tree_hash = child.tree_hash(2).await.unwrap();
        let expected_signable = child
            .signable(2, child.fork().await.unwrap())
            .await
            .unwrap();
        let proof = child
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 2,
                }),
            )
            .await
            .unwrap()
            .unwrap();
        let expected_verified = child.verify_fully_remote(&proof).await.unwrap();
        let expected_missing = child.missing_nodes(0).await.unwrap();
        child.close().await.unwrap();

        child.ready().await.unwrap();
        let info = child.info().await.unwrap();
        assert_eq!(info.length, 0);
        assert_eq!(info.byte_length, 0);
        assert_eq!(info.contiguous_length, 0);
        assert_eq!(info.fork, 0);
        assert_eq!(info.padding, 0);
        assert_eq!(child.length().await.unwrap(), 0);
        assert_eq!(child.signed_length().await.unwrap(), 0);
        assert_eq!(child.contiguous_length().await.unwrap(), 0);
        assert_eq!(child.fork().await.unwrap(), 0);
        assert!(child.peers().await.is_empty());
        assert_eq!(child.key().await.unwrap(), expected_key);
        assert_eq!(child.discovery_key().await.unwrap(), expected_discovery_key);
        assert_eq!(child.manifest().await.unwrap(), expected_manifest);
        assert_eq!(child.tree_hash(2).await.unwrap(), expected_tree_hash);
        assert_eq!(
            child.signable(2, 0).await.unwrap().as_ref(),
            expected_signable.as_ref()
        );
        let closed_proof = child
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 2,
                }),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed_proof, proof);
        assert_eq!(
            child.verify_fully_remote(&proof).await.unwrap(),
            expected_verified
        );
        assert_eq!(child.missing_nodes(0).await.unwrap(), expected_missing);
        assert_eq!(
            child.key_pair().as_ref().map(|pair| pair.public),
            expected_key_pair.as_ref().map(|pair| pair.public)
        );
        assert!(info.storage.is_none());
        assert_eq!(child.length().await.unwrap(), 0);
        assert_eq!(child.signed_length().await.unwrap(), 0);
        assert_eq!(child.byte_length().await.unwrap(), 0);

        assert!(child.has(0).await.unwrap());
        assert!(!child.has(9).await.unwrap());
        assert!(child.has_range(0, 2).await.unwrap());
        assert!(child.has_range(2, 1).await.unwrap());
        assert!(!child.has_range(0, 3).await.unwrap());
        assert_eq!(
            child
                .seek_with_options(
                    0,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            Some((0, 0))
        );
        assert_eq!(
            child
                .seek_with_options(
                    5,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            Some((2, 0))
        );
        assert!(matches!(
            child
                .seek_with_options(
                    6,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert!(
            !child
                .update(UpdateOptions {
                    wait: Some(false),
                    ..UpdateOptions::default()
                })
                .await
                .unwrap()
        );

        assert!(matches!(
            child.get(0).await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        core.close().await.unwrap();
    }

    #[async_std::test]
    async fn unrepresentable_timeout_does_not_panic() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let value = core
            .get_with_options(
                10,
                ReadOptions {
                    wait: Some(false),
                    timeout_ms: Some(u64::MAX),
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(value, None);
    }

    #[async_std::test]
    async fn extension_routes_match_javascript_single_owner_semantics() {
        let core = SharedCore::from(core_with(&[]).await);
        let sibling = core.session(SessionOptions::default()).await.unwrap();
        let root_calls = Arc::new(AtomicUsize::new(0));
        let sibling_calls = Arc::new(AtomicUsize::new(0));

        let root_handler = {
            let calls = Arc::clone(&root_calls);
            ExtensionHandler::new(move |_message, _peer| {
                calls.fetch_add(1, Ordering::AcqRel);
            })
        };
        let sibling_handler = {
            let calls = Arc::clone(&sibling_calls);
            ExtensionHandler::new(move |_message, _peer| {
                calls.fetch_add(1, Ordering::AcqRel);
            })
        };
        let _root_extension = core
            .register_extension("routing", Some(root_handler))
            .unwrap();
        let sibling_extension = sibling
            .register_extension("routing", Some(sibling_handler.clone()))
            .unwrap();

        let handshake_hash = [23; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote_replicator = Replicator::new();
            let (_, handshake, _) = remote_replicator.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        core.replication_outgoing();

        // A newly opened peer is populated by walking monitors newest-to-oldest;
        // repeated Map.set calls leave the oldest monitor as the owner.
        core.replication_message(
            peer,
            WireMessage::Extension(crate::messages::WireExtension {
                name: "routing".into(),
                message: b"first".to_vec(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(root_calls.load(Ordering::Acquire), 1);
        assert_eq!(sibling_calls.load(Ordering::Acquire), 0);

        // Registering on an already-open peer replaces that peer's mapping.
        sibling
            .register_extension("routing", Some(sibling_handler))
            .unwrap();
        core.replication_message(
            peer,
            WireMessage::Extension(crate::messages::WireExtension {
                name: "routing".into(),
                message: b"second".to_vec(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(root_calls.load(Ordering::Acquire), 1);
        assert_eq!(sibling_calls.load(Ordering::Acquire), 1);

        // Destroy removes the peer mapping only when it still points at this
        // extension; JS does not fall back to another session's same-name ext.
        sibling_extension.destroy();
        core.replication_message(
            peer,
            WireMessage::Extension(crate::messages::WireExtension {
                name: "routing".into(),
                message: b"third".to_vec(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(root_calls.load(Ordering::Acquire), 1);
        assert_eq!(sibling_calls.load(Ordering::Acquire), 1);
    }

    #[async_std::test]
    async fn empty_extension_name_routes_on_a_fresh_peer_like_javascript() {
        let core = SharedCore::from(core_with(&[]).await);
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = {
            let calls = Arc::clone(&calls);
            ExtensionHandler::new(move |message, _peer| {
                assert_eq!(message, b"empty".to_vec());
                calls.fetch_add(1, Ordering::AcqRel);
            })
        };
        let _extension = core.register_extension("", Some(handler)).unwrap();

        let handshake_hash = [29; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote_replicator = Replicator::new();
            let (_, handshake, _) = remote_replicator.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        core.replication_outgoing();

        core.replication_message(
            peer,
            WireMessage::Extension(crate::messages::WireExtension {
                name: String::new(),
                message: b"empty".to_vec(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    #[async_std::test]
    async fn opened_snapshotted_and_waits_match_javascript_properties() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(core.opened());
        assert!(!core.closed());
        assert!(!core.snapshotted());
        assert_eq!(core.waits(), 0);

        assert_eq!(
            core.get_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(core.waits(), 0);

        let error = core
            .get_with_options(
                0,
                ReadOptions {
                    wait: Some(true),
                    timeout_ms: Some(1),
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, HypercoreError::RequestTimeout));
        assert_eq!(core.waits(), 1);

        core.append(b"snapshot").await.unwrap();
        let snapshot = core.snapshot().await.unwrap();
        assert!(snapshot.opened());
        assert!(snapshot.snapshotted());
        assert_eq!(snapshot.length().await.unwrap(), 1);
        snapshot.close().await.unwrap();
        assert!(!snapshot.opened());
        assert!(snapshot.closed());
        assert!(snapshot.snapshotted());
        assert_eq!(snapshot.length().await.unwrap(), 1);
        assert_eq!(snapshot.fork().await.unwrap(), 0);
        let snapshot_info = snapshot.info().await.unwrap();
        assert_eq!(snapshot_info.length, 1);
        assert_eq!(snapshot_info.byte_length, 0);
        assert_eq!(snapshot_info.fork, 0);
        assert_eq!(snapshot_info.contiguous_length, 0);

        core.close().await.unwrap();
        assert!(!core.opened());
    }

    #[async_std::test]
    async fn closed_recovery_request_zero_uses_public_fork_and_length_getters() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let snapshot = core.snapshot().await.unwrap();
        let ordinary = core.session(SessionOptions::default()).await.unwrap();

        let handshake_hash = [0x71; 64];
        let (peer, _) = core
            .add_replication_peer(true, handshake_hash)
            .await
            .unwrap();
        let remote_handshake = {
            let root = core.family.root.lock().await;
            let mut remote = Replicator::new();
            let (_, handshake, _) = remote.add_peer(&root, false, handshake_hash);
            handshake
        };
        core.accept_replication_handshake(peer, &remote_handshake)
            .await
            .unwrap();
        core.replication_outgoing();

        snapshot.close().await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 2);
        assert_eq!(snapshot.fork().await.unwrap(), 0);
        snapshot.recover_tree_node_from_peers().await.unwrap();
        let snapshot_request = core
            .replication_outgoing_for(peer)
            .into_iter()
            .find_map(|message| match message {
                WireMessage::Request(request) if request.id == 0 => Some(request),
                _ => None,
            })
            .expect("closed snapshot should send request zero");
        assert_eq!(snapshot_request.fork, 0);
        assert_eq!(
            snapshot_request.upgrade.unwrap(),
            RequestUpgrade {
                start: 0,
                length: 2
            }
        );

        ordinary.close().await.unwrap();
        assert_eq!(ordinary.length().await.unwrap(), 0);
        assert_eq!(ordinary.fork().await.unwrap(), 0);
        ordinary.recover_tree_node_from_peers().await.unwrap();
        let ordinary_request = core
            .replication_outgoing_for(peer)
            .into_iter()
            .find_map(|message| match message {
                WireMessage::Request(request) if request.id == 0 => Some(request),
                _ => None,
            })
            .expect("closed ordinary session should send request zero");
        assert_eq!(ordinary_request.fork, 0);
        assert_eq!(
            ordinary_request.upgrade.unwrap(),
            RequestUpgrade {
                start: 0,
                length: 0
            }
        );
    }

    #[async_std::test]
    async fn transfer_session_preserves_event_stream_and_emits_migrate() {
        let source = SharedCore::from(core_with(&[]).await);
        let destination = SharedCore::from(core_with(&[]).await);
        let destination_key = destination.key().await.unwrap();
        let mut events = source.subscribe_events();

        let moved = source.transfer_session(&destination).await.unwrap();

        assert_eq!(moved.key().await.unwrap(), destination_key);
        assert_eq!(
            events.recv().await,
            Some(HypercoreEvent::Migrate {
                key: destination_key
            })
        );

        moved.close().await.unwrap();
        assert_eq!(events.recv().await, Some(HypercoreEvent::Close));
    }

    #[async_std::test]
    async fn transfer_session_preserves_exact_source_local_properties() {
        let source: SharedCore = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .wait(true)
            .timeout(777)
            .build()
            .await
            .unwrap()
            .into();
        // JS `setKeyPair()` does not recompute the public writable snapshot. Keep
        // this deliberately odd state across migration: keyPair=null, writable=true.
        source.set_key_pair(None).unwrap();
        assert!(source.key_pair().is_none());
        assert!(source.writable());
        source.local.waits.store(9, Ordering::Release);

        let destination_ongc = Arc::new(AtomicUsize::new(0));
        let destination_ongc_count = Arc::clone(&destination_ongc);
        let destination: SharedCore = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .wait(false)
            .timeout(123)
            .ongc(move || {
                destination_ongc_count.fetch_add(1, Ordering::AcqRel);
            })
            .build()
            .await
            .unwrap()
            .into();
        destination.set_onseq(Some(SessionHook::new(|_| {
            panic!("destination onseq must not leak into transferred session")
        })));
        destination.set_onwait(Some(SessionHook::new(|_| {
            panic!("destination onwait must not leak into transferred session")
        })));

        let moved = source.transfer_session(&destination).await.unwrap();

        assert!(moved.wait());
        assert_eq!(moved.timeout(), 777);
        assert!(moved.key_pair().is_none());
        assert!(moved.writable());
        assert_eq!(moved.waits(), 9);
        assert!(
            moved
                .local
                .ongc
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none()
        );
        assert!(
            moved
                .local
                .onseq
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none()
        );
        assert!(
            moved
                .local
                .onwait
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none()
        );

        moved.close().await.unwrap();
        assert_eq!(destination_ongc.load(Ordering::Acquire), 0);
        destination.close().await.unwrap();
        assert_eq!(destination_ongc.load(Ordering::Acquire), 1);
    }

    #[async_std::test]
    async fn transfer_session_keeps_registered_extension_handles_live() {
        let source = SharedCore::from(core_with(&[]).await);
        let extension = source.register_extension("migrated", None).unwrap();
        let original_id = extension.id;
        let destination = SharedCore::from(core_with(&[]).await);

        let moved = source.transfer_session(&destination).await.unwrap();
        let (family, local) = extension.live().unwrap();
        assert!(Arc::ptr_eq(&family, &moved.family));
        assert!(Arc::ptr_eq(&local, &moved.local));
        assert!(
            moved
                .local
                .extensions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key("migrated")
        );

        let later = moved.register_extension("later", None).unwrap();
        assert!(later.id > original_id);
        extension.destroy();
        assert!(
            !moved
                .local
                .extensions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key("migrated")
        );

        moved.close().await.unwrap();
        destination.close().await.unwrap();
    }

    #[async_std::test]
    async fn ordinary_sessions_share_state() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let session = core.session(SessionOptions::default()).await.unwrap();
        session.append(b"b").await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(1).await.unwrap(), Some(b"b".to_vec()));
        session.close().await.unwrap();
        assert!(!core.closed());
    }

    #[async_std::test]
    async fn exclusive_sessions_serialize_without_blocking_ordinary_sessions() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let first = core
            .exclusive_session(SessionOptions::default())
            .await
            .unwrap();
        assert!(first.exclusive());

        let acquired = Arc::new(AtomicBool::new(false));
        let acquired_second = acquired.clone();
        let second_core = core.clone();
        let second = async_std::task::spawn(async move {
            let session = second_core
                .exclusive_session(SessionOptions::default())
                .await
                .unwrap();
            acquired_second.store(true, Ordering::Release);
            session
        });

        async_std::task::sleep(Duration::from_millis(50)).await;
        assert!(!acquired.load(Ordering::Acquire));

        let ordinary = core.session(SessionOptions::default()).await.unwrap();
        assert!(!ordinary.exclusive());
        assert_eq!(ordinary.length().await.unwrap(), 1);
        ordinary.close().await.unwrap();

        first.close().await.unwrap();
        assert!(
            first.exclusive(),
            "JS retains the exclusive property after close"
        );
        let second = async_std::future::timeout(Duration::from_secs(1), second)
            .await
            .expect("second exclusive session should acquire after close");
        assert!(acquired.load(Ordering::Acquire));
        second.close().await.unwrap();
        core.close().await.unwrap();
    }

    #[async_std::test]
    async fn readonly_exclusive_sessions_do_not_enter_the_exclusive_queue() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let first = core
            .exclusive_session(SessionOptions::default())
            .await
            .unwrap();

        let readonly = async_std::future::timeout(
            Duration::from_secs(1),
            core.exclusive_session(SessionOptions {
                writable: Some(false),
                ..SessionOptions::default()
            }),
        )
        .await
        .expect("read-only exclusive session must not wait on writable exclusive sessions")
        .unwrap();
        assert!(!readonly.writable());
        assert!(!readonly.exclusive());

        readonly.close().await.unwrap();
        first.close().await.unwrap();
        core.close().await.unwrap();
    }

    #[async_std::test]
    async fn closing_exclusive_session_clone_releases_exclusive_queue() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let first = core
            .exclusive_session(SessionOptions::default())
            .await
            .unwrap();
        let first_clone = first.clone();

        let second_core = core.clone();
        let second = async_std::task::spawn(async move {
            second_core
                .exclusive_session(SessionOptions::default())
                .await
                .unwrap()
        });

        async_std::task::sleep(Duration::from_millis(50)).await;
        first_clone.close().await.unwrap();
        let second = async_std::future::timeout(Duration::from_secs(1), second)
            .await
            .expect("closing any clone should release the session-local exclusive guard");
        assert!(first.closed());
        second.close().await.unwrap();
        core.close().await.unwrap();
    }

    #[async_std::test]
    async fn snapshot_is_isolated_and_readonly() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let snapshot = core.snapshot().await.unwrap();
        core.append(b"c").await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 2);
        assert_eq!(snapshot.get(1).await.unwrap(), Some(b"b".to_vec()));
        assert!(matches!(
            snapshot.append(b"x").await,
            Err(HypercoreError::NotWritable)
        ));
    }

    #[async_std::test]
    async fn snapshot_with_options_forwards_session_options_and_forces_snapshot() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let snapshot = core
            .snapshot_with_options(SessionOptions {
                snapshot: false,
                wait: Some(false),
                timeout_ms: Some(17),
                weak: Some(true),
                active: Some(true),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        assert!(snapshot.snapshotted());
        assert!(!snapshot.wait);
        assert_eq!(snapshot.timeout_ms, 17);
        assert!(snapshot.weak);
        assert!(snapshot.active());
        assert!(matches!(
            snapshot.append(b"x").await,
            Err(HypercoreError::NotWritable)
        ));
    }

    #[async_std::test]
    async fn snapshot_signed_length_tracks_low_water_mark_after_source_truncate() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let snapshot = core.snapshot().await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 3);
        assert_eq!(snapshot.signed_length().await.unwrap(), 3);

        core.truncate(2, None).await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 3);
        assert_eq!(snapshot.info().await.unwrap().length, 3);
        assert_eq!(snapshot.signed_length().await.unwrap(), 2);
        assert_eq!(snapshot.get(2).await.unwrap(), Some(b"c".to_vec()));

        core.append(b"replacement").await.unwrap();
        assert_eq!(snapshot.signed_length().await.unwrap(), 2);
        assert_eq!(snapshot.get(2).await.unwrap(), Some(b"c".to_vec()));
    }

    #[async_std::test]
    async fn sparse_snapshot_can_read_later_parent_block_until_source_truncates() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let mut writer = core
            .family
            .root
            .lock()
            .await
            .branch_copy(None)
            .await
            .unwrap();
        core.family.root.lock().await.clear(1, 2).await.unwrap();
        assert!(!core.has(1).await.unwrap());

        let snapshot = core.snapshot().await.unwrap();
        assert!(!snapshot.has(1).await.unwrap());
        assert_eq!(
            snapshot
                .get_with_options(
                    1,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            None
        );

        let nodes = core
            .family
            .root
            .lock()
            .await
            .missing_nodes(1)
            .await
            .unwrap();
        let proof = writer
            .create_proof(Some(RequestBlock { index: 1, nodes }), None, None, None)
            .await
            .unwrap()
            .expect("block proof");
        assert!(
            core.family
                .root
                .lock()
                .await
                .verify_and_apply_proof(&proof)
                .await
                .unwrap()
        );
        assert_eq!(
            snapshot
                .get_with_options(
                    1,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            Some(b"b".to_vec())
        );

        core.truncate(1, None).await.unwrap();
        let error = snapshot
            .get_with_options(
                1,
                ReadOptions {
                    wait: Some(false),
                    timeout_ms: None,
                    ..ReadOptions::default()
                },
            )
            .await
            .expect_err("missing snapshot block beyond truncated compatible prefix");
        assert!(matches!(error, HypercoreError::SnapshotNotAvailable { .. }));
        assert!(error.to_string().contains(&snapshot.family.discovery_id));
    }

    #[async_std::test]
    async fn remote_reorg_limits_sparse_snapshot_fallback_but_keeps_frozen_blocks() {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut writer = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(key_pair)
            .build()
            .await
            .unwrap();
        writer
            .append_batch([b"a".as_slice(), b"b".as_slice(), b"c".as_slice()])
            .await
            .unwrap();

        let receiver_core = writer.branch_copy(None).await.unwrap();
        let receiver = SharedCore::from(receiver_core);
        receiver.family.root.lock().await.clear(0, 3).await.unwrap();
        let sparse = receiver.snapshot().await.unwrap();

        let nodes = receiver
            .family
            .root
            .lock()
            .await
            .missing_nodes(1)
            .await
            .unwrap();
        let old_block = writer
            .create_proof(Some(RequestBlock { index: 1, nodes }), None, None, None)
            .await
            .unwrap()
            .expect("old block proof");
        assert!(
            receiver
                .family
                .root
                .lock()
                .await
                .verify_and_apply_proof(&old_block)
                .await
                .unwrap()
        );
        assert_eq!(
            sparse
                .get_with_options(
                    1,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            Some(b"b".to_vec())
        );

        // A second snapshot captures block 1 locally. Hypercore JS preserves such
        // already-present snapshot data across a remote reorg, while sparse
        // fallback data becomes unavailable beyond the common ancestor.
        let frozen = receiver.snapshot().await.unwrap();
        assert_eq!(frozen.get(1).await.unwrap(), Some(b"b".to_vec()));

        writer.truncate(1).await.unwrap();
        writer
            .append_batch([b"B".as_slice(), b"C".as_slice()])
            .await
            .unwrap();
        let initial = writer
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: writer.length(),
                }),
                true,
            )
            .await
            .unwrap()
            .expect("reorg upgrade proof");

        let mut reorg = receiver
            .family
            .root
            .lock()
            .await
            .verify_reorg(&initial)
            .await
            .unwrap();
        while let Some(want) = reorg.want {
            let proof = writer
                .create_proof(
                    None,
                    Some(RequestBlock {
                        index: 2 * want.start,
                        nodes: want.nodes,
                    }),
                    None,
                    None,
                )
                .await
                .unwrap()
                .expect("reorg hash proof");
            assert!(
                receiver
                    .family
                    .root
                    .lock()
                    .await
                    .update_reorg(&mut reorg, &proof)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(reorg.changeset.ancestors, 1);
        assert!(
            receiver
                .family
                .root
                .lock()
                .await
                .apply_reorg(reorg)
                .await
                .unwrap()
        );

        assert_eq!(sparse.length().await.unwrap(), 3);
        assert_eq!(sparse.signed_length().await.unwrap(), 1);
        assert!(matches!(
            sparse
                .get_with_options(
                    1,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await,
            Err(HypercoreError::SnapshotNotAvailable { .. })
        ));
        assert_eq!(frozen.length().await.unwrap(), 3);
        assert_eq!(frozen.signed_length().await.unwrap(), 1);
        assert_eq!(frozen.get(1).await.unwrap(), Some(b"b".to_vec()));
    }

    #[async_std::test]
    async fn named_branch_isolated_until_commit() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let branch = core
            .session(SessionOptions {
                name: Some("batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let mut events = core.subscribe_events();
        branch.append(b"c").await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(branch.length().await.unwrap(), 3);
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), events.recv())
                .await
                .is_err()
        );
        assert!(core.commit(&branch, None).await.unwrap().is_some());
        assert_eq!(events.recv().await, Some(HypercoreEvent::Append));
        assert_eq!(core.get(2).await.unwrap(), Some(b"c".to_vec()));
    }

    #[async_std::test]
    async fn closed_default_session_can_commit_while_shared_state_is_live() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let destination = core.session(SessionOptions::default()).await.unwrap();
        let branch = core
            .session(SessionOptions {
                name: Some("closed-destination-commit".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        branch.append(b"branch").await.unwrap();

        destination.close().await.unwrap();
        assert!(destination.closed());
        assert!(destination.commit(&branch, None).await.unwrap().is_some());
        assert_eq!(core.get(1).await.unwrap(), Some(b"branch".to_vec()));
    }

    #[async_std::test]
    async fn conflicting_branch_does_not_commit() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let branch = core
            .session(SessionOptions {
                name: Some("batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        core.append(b"parent").await.unwrap();
        branch.append(b"branch").await.unwrap();
        assert!(core.commit(&branch, None).await.unwrap().is_none());
        assert_eq!(core.get(1).await.unwrap(), Some(b"parent".to_vec()));
    }

    #[async_std::test]
    async fn commit_accepts_identical_background_extension_without_reading_overlap() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let branch = core
            .session(SessionOptions {
                name: Some("batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        core.append_batch([b"b".as_slice(), b"c"]).await.unwrap();
        branch.append_batch([b"b".as_slice(), b"c"]).await.unwrap();
        assert!(core.commit(&branch, None).await.unwrap().is_some());
        assert_eq!(core.length().await.unwrap(), 3);
    }

    #[async_std::test]
    async fn partial_commit_advances_branch_base() {
        let core = SharedCore::from(core_with(&[]).await);
        let branch = core
            .session(SessionOptions {
                name: Some("batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        branch
            .append_batch([b"a".as_slice(), b"b", b"c", b"d"])
            .await
            .unwrap();
        core.commit(&branch, Some(2))
            .await
            .unwrap()
            .expect("first partial commit");
        assert_eq!(branch.signed_length().await.unwrap(), 2);
        core.commit(&branch, Some(4))
            .await
            .unwrap()
            .expect("second partial commit");
        assert_eq!(branch.signed_length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"d".to_vec()));
    }

    #[async_std::test]
    async fn truncating_below_branch_base_invalidates_commit() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let branch = core
            .session(SessionOptions {
                name: Some("batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        branch.truncate(2, None).await.unwrap();
        assert_eq!(branch.signed_length().await.unwrap(), 2);
        assert!(core.commit(&branch, None).await.unwrap().is_none());
    }

    #[async_std::test]
    async fn named_batch_truncate_above_dependency_commits_like_js() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let batch = core
            .session(SessionOptions {
                name: Some("batch-truncate".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        batch.append_batch([b"de".as_slice(), b"fg"]).await.unwrap();
        batch.truncate(4, Some(0)).await.unwrap();
        assert_eq!(batch.get(3).await.unwrap(), Some(b"de".to_vec()));
        assert_eq!(
            batch
                .get_with_options(
                    4,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            None
        );
        core.commit(&batch, None)
            .await
            .unwrap()
            .expect("compatible truncated batch commits");
        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"de".to_vec()));
    }

    #[async_std::test]
    async fn named_checkout_batch_rejects_conflict_then_accepts_matching_tail() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c", b"d"]).await);
        let batch = core
            .session(SessionOptions {
                name: Some("checkout-batch".into()),
                checkout: Some(2),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(batch.length().await.unwrap(), 2);
        batch.append_batch([b"c".as_slice(), b"z"]).await.unwrap();
        assert!(core.commit(&batch, None).await.unwrap().is_none());

        batch.truncate(3, Some(0)).await.unwrap();
        batch.append(b"d").await.unwrap();
        core.commit(&batch, None)
            .await
            .unwrap()
            .expect("matching checkout batch commits");
        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"d".to_vec()));
    }

    #[async_std::test]
    async fn simultaneous_named_batches_match_js_conflict_rules() {
        let core = SharedCore::from(core_with(&[]).await);
        let a = core
            .session(SessionOptions {
                name: Some("batch-a".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let b = core
            .session(SessionOptions {
                name: Some("batch-b".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let c = core
            .session(SessionOptions {
                name: Some("batch-c".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        a.append(b"a").await.unwrap();
        b.append_batch([b"a".as_slice(), b"c"]).await.unwrap();
        c.append(b"c").await.unwrap();
        core.commit(&a, None).await.unwrap().expect("first batch");
        core.commit(&b, None)
            .await
            .unwrap()
            .expect("compatible extension");
        assert!(core.commit(&c, None).await.unwrap().is_none());
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(0).await.unwrap(), Some(b"a".to_vec()));
        assert_eq!(core.get(1).await.unwrap(), Some(b"c".to_vec()));
    }

    #[async_std::test]
    async fn named_batch_partial_commits_leave_branch_tail_visible() {
        let core = SharedCore::from(core_with(&[]).await);
        let batch = core
            .session(SessionOptions {
                name: Some("partial-batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        batch
            .append_batch([b"a".as_slice(), b"b", b"c", b"d"])
            .await
            .unwrap();
        core.commit(&batch, Some(2)).await.unwrap().expect("2");
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(batch.length().await.unwrap(), 4);
        assert_eq!(batch.byte_length().await.unwrap(), 4);
        core.commit(&batch, Some(3)).await.unwrap().expect("3");
        core.commit(&batch, Some(4)).await.unwrap().expect("4");
        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(batch.get(3).await.unwrap(), Some(b"d".to_vec()));
    }

    #[async_std::test]
    async fn named_rebase_replays_suffix_when_parent_byte_offsets_change() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let batch = core
            .session(SessionOptions {
                name: Some("offset-rebase".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        batch.append(b"c").await.unwrap();

        core.truncate(1, None).await.unwrap();
        core.append(b"parent-is-much-longer").await.unwrap();

        assert_eq!(
            batch.get(1).await.unwrap().as_deref(),
            Some(b"parent-is-much-longer".as_slice())
        );
        batch.append(b"d").await.unwrap();
        assert_eq!(
            batch.get(2).await.unwrap().as_deref(),
            Some(b"c".as_slice())
        );
        assert_eq!(
            batch.get(3).await.unwrap().as_deref(),
            Some(b"d".as_slice())
        );
    }

    #[async_std::test]
    async fn partial_named_commit_advances_dependency_epoch_without_losing_tail() {
        let core = SharedCore::from(core_with(&[]).await);
        let batch = core
            .session(SessionOptions {
                name: Some("partial-epoch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        batch
            .append_batch([b"a".as_slice(), b"b", b"c", b"d"])
            .await
            .unwrap();
        core.commit(&batch, Some(2))
            .await
            .unwrap()
            .expect("first prefix");

        core.truncate(1, None).await.unwrap();
        core.append(b"parent-is-longer").await.unwrap();
        assert_eq!(
            batch.get(1).await.unwrap().as_deref(),
            Some(b"parent-is-longer".as_slice())
        );

        batch.append(b"e").await.unwrap();
        assert_eq!(
            batch.get(2).await.unwrap().as_deref(),
            Some(b"c".as_slice())
        );
        assert_eq!(
            batch.get(3).await.unwrap().as_deref(),
            Some(b"d".as_slice())
        );
        assert_eq!(
            batch.get(4).await.unwrap().as_deref(),
            Some(b"e".as_slice())
        );
    }

    #[async_std::test]
    async fn encrypted_named_batch_commits_same_tree_and_plaintext() {
        let key = [7u8; 32];
        let mut root = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .encryption_key(key)
            .build()
            .await
            .unwrap();
        root.append_batch([b"a".as_slice(), b"b"]).await.unwrap();
        let core = SharedCore::from(root);
        let batch = core
            .session(SessionOptions {
                name: Some("batch".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        batch
            .append_batch([b"c".as_slice(), b"d", b"e"])
            .await
            .unwrap();
        let branch_hash = batch.state.lock().await.tree_hash(5).await.unwrap();
        assert!(core.commit(&batch, None).await.unwrap().is_some());
        assert_eq!(core.length().await.unwrap(), 5);
        assert_eq!(core.get(4).await.unwrap().as_deref(), Some(b"e".as_slice()));
        assert_eq!(
            core.state.lock().await.tree_hash(5).await.unwrap(),
            branch_hash
        );
    }

    #[async_std::test]
    async fn encrypted_named_branch_uses_root_fork_after_branch_reorg() {
        let encryption_key = [11u8; 32];
        let mut root = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .encryption_key(encryption_key)
            .build()
            .await
            .unwrap();
        root.append_batch([b"a".as_slice(), b"b"]).await.unwrap();
        let core = SharedCore::from(root);
        let branch = core
            .session(SessionOptions {
                name: Some("forked".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        branch.truncate(1, None).await.unwrap();
        assert_ne!(
            branch.state.lock().await.fork(),
            core.state.lock().await.fork()
        );
        branch.append(b"x").await.unwrap();

        let raw = branch
            .get_raw_with_options(
                1,
                ReadOptions {
                    wait: Some(false),
                    raw: true,
                    ..ReadOptions::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        let (hypercore_key, root_fork, compat) = {
            let root = core.state.lock().await;
            (*root.key(), root.fork(), root.compat())
        };
        let encryption = crate::crypto::DefaultEncryption::new_with_profile(
            encryption_key,
            &hypercore_key,
            false,
            compat,
            crate::CompatibilityProfile::Corrected,
        );
        let mut expected = vec![0u8; crate::crypto::DefaultEncryption::PADDING + 1];
        expected[crate::crypto::DefaultEncryption::PADDING] = b'x';
        encryption.encrypt(1, &mut expected, root_fork).unwrap();
        assert_eq!(raw, expected);
    }

    #[async_std::test]
    async fn atomic_checkout_commit_overwrites_parent_tail_like_atom_flush() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atomic = core
            .session(SessionOptions {
                atomic: true,
                checkout: Some(1),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"edits!").await.unwrap();

        assert_eq!(core.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(core.get(1).await.unwrap(), Some(b"world".to_vec()));
        assert_eq!(atomic.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(atomic.get(1).await.unwrap(), Some(b"edits!".to_vec()));

        assert!(core.commit(&atomic, None).await.unwrap().is_some());
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(core.get(1).await.unwrap(), Some(b"edits!".to_vec()));
    }

    #[async_std::test]
    async fn atomic_manifest_is_shared_but_not_durable_until_atom_flush() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let pair = PartialKeypair {
            public,
            secret: Some(signing_key),
        };
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        atomic
            .append_with_options(
                b"atom-auth",
                AppendOptions {
                    key_pair: Some(&pair),
                    ..AppendOptions::default()
                },
            )
            .await
            .unwrap();

        // Authentication is Core-wide immediately, even while the atom's
        // storage write is still private.
        let manifest = core.manifest().await.unwrap().expect("staged manifest");
        assert_eq!(atomic.manifest().await.unwrap(), Some(manifest.clone()));
        assert_eq!(core.length().await.unwrap(), 0);
        assert_eq!(atomic.length().await.unwrap(), 1);

        // Force an unrelated default-state header write. It must not accidentally
        // make the atom-owned auth durable.
        core.set_user_data("touch", Some(b"root".to_vec()))
            .await
            .unwrap();
        let durable_before = core
            .family
            .root
            .lock()
            .await
            .storage
            .clone_memory()
            .await
            .unwrap();
        let reopened_before = HypercoreBuilder::new(durable_before)
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert!(reopened_before.manifest().is_none());
        assert_eq!(reopened_before.length(), 0);

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 1);
        assert_eq!(core.manifest().await.unwrap(), Some(manifest.clone()));

        let durable_after = core
            .family
            .root
            .lock()
            .await
            .storage
            .clone_memory()
            .await
            .unwrap();
        let reopened_after = HypercoreBuilder::new(durable_after)
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        assert_eq!(reopened_after.manifest(), Some(&manifest));
        assert_eq!(reopened_after.length(), 1);
    }

    #[async_std::test]
    async fn atomic_default_signed_length_tracks_shared_default_head_like_js() {
        let core = SharedCore::from(core_with(&[b"block 1"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        assert_eq!(atomic.signed_length().await.unwrap(), 1);
        atomic.append(b"atom block 2").await.unwrap();
        assert_eq!(atomic.length().await.unwrap(), 2);
        assert_eq!(atomic.signed_length().await.unwrap(), 1);

        core.append(b"ordinary block 2").await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(atomic.signed_length().await.unwrap(), 2);
    }

    #[async_std::test]
    async fn shared_atom_flushes_and_can_be_reused() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        atomic.append(b"edits!").await.unwrap();
        assert_eq!(atomic.length().await.unwrap(), 3);
        assert_eq!(core.length().await.unwrap(), 2);

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 3);
        assert_eq!(core.get(2).await.unwrap(), Some(b"edits!".to_vec()));

        atomic.append(b"more").await.unwrap();
        assert_eq!(core.length().await.unwrap(), 3);
        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"more".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_flush_replays_truncate_then_append_events_on_default_state() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let mut events = core.subscribe_events();

        atomic.truncate(1, None).await.unwrap();
        atomic.append(b"replacement").await.unwrap();
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), events.recv())
                .await
                .is_err()
        );

        atom.flush().await.unwrap();
        let fork = core.fork().await.unwrap();
        assert_eq!(
            events.recv().await,
            Some(HypercoreEvent::Truncate { ancestors: 1, fork })
        );
        assert_eq!(events.recv().await, Some(HypercoreEvent::Append));
    }

    #[async_std::test]
    async fn atomic_publication_over_concurrent_parent_tail_is_append_only() {
        let core = SharedCore::from(core_with(&[b"block 1"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let mut events = core.subscribe_events();

        atomic.append(b"atom block 2").await.unwrap();
        core.append(b"ordinary block 2").await.unwrap();
        assert_eq!(events.recv().await, Some(HypercoreEvent::Append));

        atom.flush().await.unwrap();
        assert_eq!(events.recv().await, Some(HypercoreEvent::Append));
        assert!(
            async_std::future::timeout(std::time::Duration::from_millis(1), events.recv())
                .await
                .is_err()
        );
        assert_eq!(
            core.get(1).await.unwrap().as_deref(),
            Some(b"atom block 2".as_slice())
        );
    }

    #[async_std::test]
    async fn shared_atom_flushes_multiple_cores() {
        let first = SharedCore::from(core_with(&[]).await);
        let second = SharedCore::from(core_with(&[]).await);
        let atom = SharedAtom::new();
        let a = first
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let b = second
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        a.append_batch([b"1.1".as_slice(), b"1.2"]).await.unwrap();
        b.append(b"2.1").await.unwrap();
        assert_eq!(first.length().await.unwrap(), 0);
        assert_eq!(second.length().await.unwrap(), 0);
        atom.flush().await.unwrap();
        assert_eq!(first.length().await.unwrap(), 2);
        assert_eq!(second.length().await.unwrap(), 1);
        assert_eq!(first.get(1).await.unwrap(), Some(b"1.2".to_vec()));
        assert_eq!(second.get(0).await.unwrap(), Some(b"2.1".to_vec()));
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    #[async_std::test]
    async fn corestore_atom_holds_root_lock_until_database_publication() {
        let directory = tempfile::tempdir().unwrap();
        let handle = crate::CorestoreHandle::open(directory.path()).unwrap();
        let storage = Storage::new_corestore(&handle, None).await.unwrap();
        let root = SharedCore::from(HypercoreBuilder::new(storage).build().await.unwrap());
        let atom = SharedAtom::new();
        let atomic = root
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"atomic").await.unwrap();

        CORESTORE_ATOM_TEST_STAGED.store(false, Ordering::Release);
        CORESTORE_ATOM_TEST_PAUSE.store(true, Ordering::Release);
        let flush = async {
            let result = atom.flush().await;
            CORESTORE_ATOM_TEST_PAUSE.store(false, Ordering::Release);
            result
        };
        let competing_write = async {
            let staged = async {
                while !CORESTORE_ATOM_TEST_STAGED.load(Ordering::Acquire) {
                    async_std::task::yield_now().await;
                }
            }
            .fuse();
            futures::pin_mut!(staged);
            if matches!(
                select(staged, Delay::new(Duration::from_secs(2))).await,
                Either::Right(_)
            ) {
                CORESTORE_ATOM_TEST_PAUSE.store(false, Ordering::Release);
                panic!("Corestore atom did not reach the staged publication boundary");
            }
            let append = root.append(b"ordinary").fuse();
            futures::pin_mut!(append);
            match select(append, Delay::new(Duration::from_millis(20))).await {
                Either::Left((_result, _timer)) => {
                    CORESTORE_ATOM_TEST_PAUSE.store(false, Ordering::Release);
                    panic!("ordinary mutation escaped the SharedAtom publication lock");
                }
                Either::Right((_elapsed, append)) => {
                    CORESTORE_ATOM_TEST_PAUSE.store(false, Ordering::Release);
                    append.await.unwrap();
                }
            }
        };
        let (flush_result, ()) = futures::join!(flush, competing_write);
        flush_result.unwrap();
        assert_eq!(root.length().await.unwrap(), 2);
        assert_eq!(root.get(0).await.unwrap(), Some(b"atomic".to_vec()));
        assert_eq!(root.get(1).await.unwrap(), Some(b"ordinary".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_flushes_checkout_and_user_data() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        core.set_user_data("hello", Some(b"world".to_vec()))
            .await
            .unwrap();
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                checkout: Some(1),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"edits!").await.unwrap();
        atomic
            .set_user_data("hello", Some(b"done".to_vec()))
            .await
            .unwrap();
        atomic
            .set_user_data("extra", Some(b"value".to_vec()))
            .await
            .unwrap();

        assert_eq!(core.get(1).await.unwrap(), Some(b"world".to_vec()));
        assert_eq!(
            core.user_data("hello").await.unwrap(),
            Some(b"world".to_vec())
        );
        atom.flush().await.unwrap();
        assert_eq!(core.get(1).await.unwrap(), Some(b"edits!".to_vec()));
        assert_eq!(
            core.user_data("hello").await.unwrap(),
            Some(b"done".to_vec())
        );
        assert_eq!(
            core.user_data("extra").await.unwrap(),
            Some(b"value".to_vec())
        );
    }

    #[async_std::test]
    async fn shared_atom_truncate_isolated_until_flush() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        atomic.truncate(1, None).await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.byte_length().await.unwrap(), 10);
        assert_eq!(atomic.length().await.unwrap(), 1);
        assert_eq!(atomic.byte_length().await.unwrap(), 5);
        assert_eq!(atomic.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(
            atomic
                .get_with_options(
                    1,
                    ReadOptions {
                        wait: Some(false),
                        timeout_ms: None,
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            None
        );

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 1);
        assert_eq!(core.byte_length().await.unwrap(), 5);
        assert_eq!(core.get(0).await.unwrap(), Some(b"hello".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_overwrites_parent_tail_appended_after_atom_creation() {
        let core = SharedCore::from(core_with(&[b"block 1"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        core.append(b"block 2").await.unwrap();
        atomic.append(b"atom block 2").await.unwrap();
        assert_eq!(core.get(1).await.unwrap(), Some(b"block 2".to_vec()));
        assert_eq!(atomic.get(1).await.unwrap(), Some(b"atom block 2".to_vec()));

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(1).await.unwrap(), Some(b"atom block 2".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_flush_keeps_parent_truncation_hole_below_dependency_base() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"x").await.unwrap();

        core.truncate(0, None).await.unwrap();
        assert_eq!(core.length().await.unwrap(), 0);
        atom.flush().await.unwrap();

        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(
            core.get_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                }
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(core.get(1).await.unwrap().as_deref(), Some(b"x".as_slice()));
    }

    #[async_std::test]
    async fn shared_atom_preserves_mixed_parent_prefix_and_authenticated_gap() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"d").await.unwrap();

        core.truncate(1, None).await.unwrap();
        core.append(b"Q").await.unwrap();
        atom.flush().await.unwrap();

        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
        assert_eq!(core.get(1).await.unwrap().as_deref(), Some(b"Q".as_slice()));
        assert_eq!(
            core.get_with_options(
                2,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                }
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(core.get(3).await.unwrap().as_deref(), Some(b"d".as_slice()));
        assert_eq!(core.info().await.unwrap().fork, 0);
    }

    #[async_std::test]
    async fn closed_atomized_session_prevents_later_atom_flush() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"x").await.unwrap();
        atomic.close().await.unwrap();

        assert!(matches!(
            atom.flush().await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert_eq!(core.length().await.unwrap(), 1);
        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
    }

    #[async_std::test]
    async fn successful_atom_flush_rotates_overlay_epoch() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"c").await.unwrap();
        atomic
            .set_user_data("x", Some(b"atom1".to_vec()))
            .await
            .unwrap();
        atom.flush().await.unwrap();

        core.truncate(2, None).await.unwrap();
        core.append(b"Q").await.unwrap();
        core.set_user_data("x", Some(b"root2".to_vec()))
            .await
            .unwrap();

        assert_eq!(
            atomic.get(2).await.unwrap().as_deref(),
            Some(b"Q".as_slice())
        );
        assert_eq!(
            atomic.user_data("x").await.unwrap().as_deref(),
            Some(b"root2".as_slice())
        );
        atom.flush().await.unwrap();
        assert_eq!(core.get(2).await.unwrap().as_deref(), Some(b"Q".as_slice()));
        assert_eq!(
            core.user_data("x").await.unwrap().as_deref(),
            Some(b"root2".as_slice())
        );
    }

    #[async_std::test]
    async fn shared_atom_flush_preserves_parent_prefix_but_restores_atom_fork() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"c").await.unwrap();
        assert!(!atomic.has(2).await.unwrap());
        assert_eq!(
            atomic.get(2).await.unwrap().as_deref(),
            Some(b"c".as_slice())
        );

        core.truncate(1, None).await.unwrap();
        core.append(b"Q").await.unwrap();
        assert_eq!(core.info().await.unwrap().fork, 1);
        // Storage atoms read untouched dependency blocks through the live parent.
        assert_eq!(
            atomic.get(1).await.unwrap().as_deref(),
            Some(b"Q".as_slice())
        );

        atom.flush().await.unwrap();
        assert_eq!(core.info().await.unwrap().fork, 0);
        assert_eq!(core.length().await.unwrap(), 3);
        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
        assert_eq!(core.get(1).await.unwrap().as_deref(), Some(b"Q".as_slice()));
        assert_eq!(core.get(2).await.unwrap().as_deref(), Some(b"c".as_slice()));
        // Reusable atom view is refreshed to the state it just published.
        assert_eq!(
            atomic.get(1).await.unwrap().as_deref(),
            Some(b"Q".as_slice())
        );
        assert_eq!(atomic.info().await.unwrap().fork, 0);
    }

    #[async_std::test]
    async fn atom_availability_follows_parent_while_reads_use_overlay() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        atomic.clear(1, 2).await.unwrap();
        assert!(atomic.has(1).await.unwrap());
        assert_eq!(
            atomic
                .get_with_options(
                    1,
                    ReadOptions {
                        wait: Some(false),
                        ..ReadOptions::default()
                    }
                )
                .await
                .unwrap(),
            None
        );

        atomic.append(b"overlay").await.unwrap();
        assert!(!atomic.has(2).await.unwrap());
        assert_eq!(
            atomic.get(2).await.unwrap().as_deref(),
            Some(b"overlay".as_slice())
        );
    }

    #[async_std::test]
    async fn branch_append_replaces_old_clear_tombstone_at_same_index() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        atomic.clear(1, 2).await.unwrap();
        atomic.truncate(1, None).await.unwrap();
        atomic.append(b"replacement").await.unwrap();

        assert_eq!(
            atomic.get(1).await.unwrap().as_deref(),
            Some(b"replacement".as_slice())
        );
    }

    #[async_std::test]
    async fn atom_reads_parent_blocks_beyond_its_logical_head() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        core.append(b"parent").await.unwrap();
        assert_eq!(atomic.length().await.unwrap(), 1);
        assert!(atomic.has(1).await.unwrap());
        assert_eq!(
            atomic.get(1).await.unwrap().as_deref(),
            Some(b"parent".as_slice())
        );
    }

    #[async_std::test]
    async fn named_has_range_spans_dependency_and_private_suffix() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let named = core
            .session(SessionOptions {
                name: Some("range".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        named.append(b"c").await.unwrap();

        assert!(named.has_range(0, 3).await.unwrap());
        core.clear(1, 2).await.unwrap();
        assert!(!named.has_range(0, 3).await.unwrap());
    }

    #[async_std::test]
    async fn atom_checkout_survives_parent_rewrite_before_flush() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                checkout: Some(1),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"x").await.unwrap();

        core.truncate(1, None).await.unwrap();
        core.append(b"Q").await.unwrap();
        atom.flush().await.unwrap();

        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
        assert_eq!(core.get(1).await.unwrap().as_deref(), Some(b"x".as_slice()));
    }

    #[async_std::test]
    async fn shared_atom_user_data_delete_isolated_until_flush() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("hello", Some(b"world".to_vec()))
            .await
            .unwrap();
        core.set_user_data("keep", Some(b"parent".to_vec()))
            .await
            .unwrap();
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        atomic.set_user_data("hello", None).await.unwrap();
        assert_eq!(atomic.user_data("hello").await.unwrap(), None);
        assert_eq!(
            core.user_data("hello").await.unwrap(),
            Some(b"world".to_vec())
        );

        atom.flush().await.unwrap();
        assert_eq!(core.user_data("hello").await.unwrap(), None);
        assert_eq!(
            core.user_data("keep").await.unwrap(),
            Some(b"parent".to_vec())
        );
    }

    #[async_std::test]
    async fn closing_unflushed_atom_session_leaves_parent_unchanged() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic.append(b"edits!").await.unwrap();
        atomic.close().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(1).await.unwrap(), Some(b"world".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_user_data_merges_only_touched_keys() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("a", Some(b"orig".to_vec()))
            .await
            .unwrap();
        core.set_user_data("b", Some(b"orig".to_vec()))
            .await
            .unwrap();

        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic
            .set_user_data("a", Some(b"atom".to_vec()))
            .await
            .unwrap();
        core.set_user_data("b", Some(b"parent2".to_vec()))
            .await
            .unwrap();
        core.set_user_data("c", Some(b"parent3".to_vec()))
            .await
            .unwrap();

        atom.flush().await.unwrap();
        assert_eq!(core.user_data("a").await.unwrap(), Some(b"atom".to_vec()));
        assert_eq!(
            core.user_data("b").await.unwrap(),
            Some(b"parent2".to_vec())
        );
        assert_eq!(
            core.user_data("c").await.unwrap(),
            Some(b"parent3".to_vec())
        );
    }

    #[async_std::test]
    async fn shared_atom_explicit_same_value_user_data_write_still_wins() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("a", Some(b"orig".to_vec()))
            .await
            .unwrap();
        let atom = SharedAtom::new();
        let atomic = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        atomic
            .set_user_data("a", Some(b"orig".to_vec()))
            .await
            .unwrap();
        core.set_user_data("a", Some(b"parent".to_vec()))
            .await
            .unwrap();
        atom.flush().await.unwrap();
        assert_eq!(core.user_data("a").await.unwrap(), Some(b"orig".to_vec()));
    }

    #[async_std::test]
    async fn writable_session_can_supply_keypair() {
        let signing = generate_signing_key();
        let pair = PartialKeypair {
            public: signing.verifying_key(),
            secret: Some(signing),
        };
        let writer = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key_pair(pair.clone())
            .build()
            .await
            .unwrap();
        let key = *writer.key();
        let manifest = writer.manifest().expect("writer manifest").clone();
        let reader = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(key)
            .manifest(manifest)
            .build()
            .await
            .unwrap();
        let reader = SharedCore::from(reader);
        let session = reader
            .session(SessionOptions {
                key_pair: Some(pair),
                writable: Some(true),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        session.append(b"hello").await.unwrap();
        assert_eq!(reader.length().await.unwrap(), 1);
    }

    #[async_std::test]
    async fn checkout_requires_branch() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let discovery_id = crate::encode_id(&core.state.lock().await.discovery_key());
        let error = core
            .session(SessionOptions {
                checkout: Some(0),
                ..SessionOptions::default()
            })
            .await
            .expect_err("checkout without atom/name");
        assert!(
            error
                .to_string()
                .contains("Checkouts are only supported on atoms or named sessions")
        );
        assert!(error.to_string().contains(&discovery_id));
    }

    #[async_std::test]
    async fn purge_closes_every_session() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let other = core.session(SessionOptions::default()).await.unwrap();
        let weak = core
            .session(SessionOptions {
                weak: Some(true),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        core.purge().await.unwrap();
        assert!(core.closed());
        assert!(other.closed());
        assert!(weak.closed());
        assert!(core.family.named.lock().unwrap().is_empty());
        assert!(core.family.branches.lock().unwrap().is_empty());
    }

    #[async_std::test]
    async fn session_clear_and_range_has_match_parent_while_snapshot_is_read_only() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c", b"d"]).await);
        let session = core.session(SessionOptions::default()).await.unwrap();
        let snapshot = core.snapshot().await.unwrap();

        assert!(session.has_range(0, 4).await.unwrap());
        assert!(snapshot.has_range(0, 4).await.unwrap());

        let diff = session.clear_with_diff(1, 3).await.unwrap();
        assert_eq!(diff.blocks, 0);
        assert!(core.has(0).await.unwrap());
        assert!(!core.has(1).await.unwrap());
        assert!(!core.has(2).await.unwrap());
        assert!(core.has(3).await.unwrap());
        assert!(!session.has_range(0, 4).await.unwrap());

        // A snapshot's own frozen storage is independent of later parent clears.
        assert!(snapshot.has_range(0, 4).await.unwrap());
        assert!(matches!(
            snapshot.clear(0, 1).await,
            Err(HypercoreError::InvalidOperation { .. })
        ));

        // JS short-circuits these before attempting the snapshot write batch.
        snapshot.clear(2, 1).await.unwrap();
        snapshot.clear(99, 100).await.unwrap();
        assert!(core.has_range(2, 1).await.unwrap());
        assert!(!snapshot.has_range(2, 1).await.unwrap());
        assert!(snapshot.has_range(1, 1).await.unwrap());
    }

    #[async_std::test]
    async fn marking_on_simple_session_clears_parent_blocks() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c", b"d"]).await);
        let session = core.session(SessionOptions::default()).await.unwrap();
        session.start_marking().await.unwrap();
        session.get(1).await.unwrap();
        session.get(3).await.unwrap();
        session.sweep().await.unwrap();
        assert!(!core.has(0).await.unwrap());
        assert!(core.has(1).await.unwrap());
        assert!(!core.has(2).await.unwrap());
        assert!(core.has(3).await.unwrap());
    }

    #[async_std::test]
    async fn marking_cannot_start_twice_and_immediate_sweep_clears_all() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        core.start_marking().await.unwrap();
        assert!(matches!(
            core.start_marking().await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        core.sweep().await.unwrap();
        assert!(!core.marking());
        assert!(!core.has(0).await.unwrap());
        assert!(!core.has(1).await.unwrap());
    }

    #[async_std::test]
    async fn closed_session_sweep_matches_javascript_clear_guard_ordering() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);

        let fully_marked = core.session(SessionOptions::default()).await.unwrap();
        fully_marked.start_marking().await.unwrap();
        fully_marked.mark_block(0, 2).await.unwrap();
        fully_marked.close().await.unwrap();
        let outcome = fully_marked.sweep().await.unwrap();
        assert_eq!(outcome.blocks, 0);
        assert!(!fully_marked.marking());
        assert!(core.has_range(0, 2).await.unwrap());

        let with_gap = core.session(SessionOptions::default()).await.unwrap();
        with_gap.start_marking().await.unwrap();
        with_gap.mark_block(0, 1).await.unwrap();
        with_gap.close().await.unwrap();
        assert!(matches!(
            with_gap.sweep().await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert!(with_gap.marking());
        assert!(core.has_range(0, 2).await.unwrap());

        let snapshot = core.snapshot().await.unwrap();
        snapshot.close().await.unwrap();
        assert!(matches!(
            snapshot.sweep().await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
    }

    #[async_std::test]
    async fn sweep_accepts_zero_batch_size_like_javascript() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        core.start_marking().await.unwrap();
        core.mark_block(1, 2).await.unwrap();
        core.sweep_with_options(SweepOptions { batch_size: 0 })
            .await
            .unwrap();

        assert!(!core.has(0).await.unwrap());
        assert!(core.has(1).await.unwrap());
        assert!(!core.has(2).await.unwrap());
    }

    #[async_std::test]
    async fn explicit_mark_range_keeps_half_open_interval() {
        let core = SharedCore::from(
            core_with(&[b"0", b"1", b"2", b"3", b"4", b"5", b"6", b"7", b"8", b"9"]).await,
        );
        core.start_marking().await.unwrap();
        core.mark_block(2, 7).await.unwrap();
        core.sweep().await.unwrap();
        assert!(!core.has_range(0, 2).await.unwrap());
        assert!(core.has_range(2, 7).await.unwrap());
        assert!(!core.has_range(7, 10).await.unwrap());
    }

    #[async_std::test]
    async fn named_and_atomic_sessions_cannot_start_marking() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let named = core
            .session(SessionOptions {
                name: Some("named".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let atomic = core
            .session(SessionOptions {
                atomic: true,
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            named.start_marking().await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        assert!(matches!(
            atomic.start_marking().await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
    }

    #[async_std::test]
    async fn snapshot_marks_parent_but_cannot_sweep() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c", b"d"]).await);
        let snapshot = core.snapshot().await.unwrap();
        snapshot.start_marking().await.unwrap();
        snapshot.get(1).await.unwrap();
        snapshot.get(3).await.unwrap();
        assert!(matches!(
            snapshot.sweep().await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        core.sweep().await.unwrap();
        assert!(!core.has(0).await.unwrap());
        assert!(core.has(1).await.unwrap());
        assert!(!core.has(2).await.unwrap());
        assert!(core.has(3).await.unwrap());
    }

    #[async_std::test]
    async fn contiguous_byte_length_matches_javascript_placeholder_getter() {
        let core = SharedCore::from(core_with(&[b"abc", b"def"]).await);
        assert_eq!(core.contiguous_byte_length().await.unwrap(), 0);

        let child = core.session(SessionOptions::default()).await.unwrap();
        child.close().await.unwrap();
        assert_eq!(child.contiguous_byte_length().await.unwrap(), 0);
    }

    #[async_std::test]
    async fn weak_sessions_default_inactive_and_activity_is_counted() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(core.active());
        let weak = core
            .session(SessionOptions {
                weak: Some(true),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(!weak.active());
        weak.set_active(true).await.unwrap();
        assert!(weak.active());
        core.set_active(false).await.unwrap();
        assert!(weak.active());
        weak.set_active(false).await.unwrap();
        assert!(!weak.active());
    }

    #[async_std::test]
    async fn root_session_hooks_are_configurable_and_inherited() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let seq_calls = Arc::new(AtomicUsize::new(0));
        let seq_indices = Arc::new(StdMutex::new(Vec::new()));
        let wait_calls = Arc::new(AtomicUsize::new(0));

        let seq_counter = Arc::clone(&seq_calls);
        let seen_indices = Arc::clone(&seq_indices);
        core.set_onseq(Some(SessionHook::new(move |index| {
            seen_indices
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(index);
            seq_counter.fetch_add(1, Ordering::AcqRel);
        })));
        let wait_counter = Arc::clone(&wait_calls);
        core.set_onwait(Some(SessionHook::new(move |index| {
            assert_eq!(index, 1);
            wait_counter.fetch_add(1, Ordering::AcqRel);
        })));

        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
        let child = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(
            child.get(0).await.unwrap().as_deref(),
            Some(b"a".as_slice())
        );
        let _ = child
            .get_with_options(
                1,
                ReadOptions {
                    wait: Some(true),
                    timeout_ms: Some(1),
                    ..ReadOptions::default()
                },
            )
            .await;

        assert_eq!(seq_calls.load(Ordering::Acquire), 3);
        assert_eq!(
            *seq_indices
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec![0, 0, 1]
        );
        assert_eq!(wait_calls.load(Ordering::Acquire), 1);

        core.set_onseq(None);
        core.set_onwait(None);
        let no_hooks = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(
            no_hooks.get(0).await.unwrap().as_deref(),
            Some(b"a".as_slice())
        );
        assert_eq!(seq_calls.load(Ordering::Acquire), 3);
    }

    #[async_std::test]
    async fn per_read_wait_override_can_disable_session_wait() {
        let core = SharedCore::from(core_with(&[]).await);
        assert_eq!(
            core.get_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    timeout_ms: None,
                    ..ReadOptions::default()
                }
            )
            .await
            .unwrap(),
            None
        );
    }

    #[async_std::test]
    async fn session_cannot_reenable_parent_wait_false() {
        let core = SharedCore::from(core_with(&[]).await);
        let non_waiting = core
            .session(SessionOptions {
                wait: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let child = non_waiting
            .session(SessionOptions {
                wait: Some(true),
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        assert!(!non_waiting.wait);
        assert!(!child.wait);
        assert_eq!(child.get(0).await.unwrap(), None);
    }

    #[async_std::test]
    async fn named_snapshot_freezes_public_head_without_freezing_named_state() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let snapshot = core
            .session(SessionOptions {
                name: Some("named-snapshot".into()),
                snapshot: true,
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        snapshot.append(b"b").await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 1);
        assert_eq!(snapshot.byte_length().await.unwrap(), 1);

        let live = snapshot.session(SessionOptions::default()).await.unwrap();
        assert_eq!(live.length().await.unwrap(), 2);
        assert_eq!(live.byte_length().await.unwrap(), 2);
        assert_eq!(live.get(1).await.unwrap().as_deref(), Some(b"b".as_slice()));

        assert!(matches!(
            snapshot.sweep().await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
    }

    #[async_std::test]
    async fn atom_snapshot_freezes_public_head_but_keeps_atom_state_live() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let atom = SharedAtom::new();
        let snapshot = core
            .session(SessionOptions {
                atom: Some(atom.clone()),
                snapshot: true,
                ..SessionOptions::default()
            })
            .await
            .unwrap();

        snapshot.append(b"b").await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 1);
        assert_eq!(snapshot.byte_length().await.unwrap(), 1);

        let live = snapshot.session(SessionOptions::default()).await.unwrap();
        assert_eq!(live.length().await.unwrap(), 2);
        assert_eq!(live.get(1).await.unwrap().as_deref(), Some(b"b".as_slice()));

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(snapshot.length().await.unwrap(), 1);
    }

    #[async_std::test]
    async fn standalone_snapshot_rejects_user_data_but_named_snapshot_can_write_it() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let snapshot = core.snapshot().await.unwrap();
        assert!(matches!(
            snapshot
                .set_user_data("x", Some(b"snapshot".to_vec()))
                .await,
            Err(HypercoreError::InvalidOperation { .. })
        ));

        let named = core
            .session(SessionOptions {
                name: Some("named-user-data-snapshot".into()),
                snapshot: true,
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        named
            .set_user_data("x", Some(b"named".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            named.user_data("x").await.unwrap().as_deref(),
            Some(b"named".as_slice())
        );
    }

    #[async_std::test]
    async fn update_wait_false_applies_already_staged_reorg() -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = HypercoreBuilder::new(Storage::new_memory().await?)
            .key_pair(key_pair.clone())
            .eager_upgrade(false)
            .build()
            .await?;
        let mut remote = HypercoreBuilder::new(Storage::new_memory().await?)
            .key_pair(key_pair)
            .build()
            .await?;
        for index in 0..5 {
            let value = format!("#{index}");
            local.append(value.as_bytes()).await?;
            remote.append(value.as_bytes()).await?;
        }
        remote.truncate(4).await?;
        remote.append(b"different").await?;

        let initial = remote
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: remote.length(),
                }),
                true,
            )
            .await?
            .expect("fork proof");
        let mut batch = local.verify_reorg(&initial).await?;
        while let Some(want) = batch.want {
            let proof = remote
                .create_proof(
                    None,
                    Some(RequestBlock {
                        index: 2 * want.start,
                        nodes: want.nodes,
                    }),
                    None,
                    None,
                )
                .await?
                .expect("reorg hash proof");
            assert!(local.update_reorg(&mut batch, &proof).await?);
        }

        let core = SharedCore::from(local);
        core.family
            .replicator
            .lock()
            .await
            .stage_completed_reorg(batch);
        assert_eq!(core.fork().await?, 0);
        assert!(
            core.update(UpdateOptions {
                force: true,
                wait: Some(false),
                timeout_ms: None,
                context: None,
            })
            .await?
        );
        assert_eq!(core.fork().await?, 1);
        Ok(())
    }

    #[async_std::test]
    async fn writable_update_is_skipped_without_force() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(
            !core
                .update(UpdateOptions {
                    force: false,
                    wait: Some(true),
                    timeout_ms: Some(1),
                    context: None
                })
                .await
                .unwrap()
        );
    }

    #[async_std::test]
    async fn encrypted_seek_wait_false_still_waits_for_shared_manifest() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let state = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .key(public.to_bytes())
            .build()
            .await
            .unwrap();
        let core = SharedCore::from(state);
        assert!(core.manifest().await.unwrap().is_none());
        core.set_encryption_key([33u8; 32]).await.unwrap();

        // Hypercore.seek() requests/awaits the manifest before consulting the
        // normal seek wait policy. With no peers this must therefore remain
        // pending even though the caller explicitly set wait=false.
        let pending = async_std::future::timeout(
            std::time::Duration::from_millis(5),
            core.seek_with_options(
                0,
                ReadOptions {
                    wait: Some(false),
                    ..ReadOptions::default()
                },
            ),
        )
        .await;
        assert!(pending.is_err());
    }

    #[async_std::test]
    async fn missing_get_respects_timeout() {
        let core = SharedCore::from(core_with(&[]).await);
        let timed = core
            .session(SessionOptions {
                timeout_ms: Some(10),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            timed.get(0).await,
            Err(HypercoreError::RequestTimeout)
        ));
    }

    #[async_std::test]
    async fn close_wakes_waiting_get() {
        let core = SharedCore::from(core_with(&[]).await);
        let waiting = core.clone();
        let task = async_std::task::spawn(async move { waiting.get(0).await });
        async_std::task::yield_now().await;
        core.close().await.unwrap();
        assert!(matches!(
            task.await,
            Err(HypercoreError::SessionClosed { .. })
        ));
    }

    #[async_std::test]
    async fn purge_wakes_waiters_in_other_sessions() {
        let core = SharedCore::from(core_with(&[]).await);
        let other = core.session(SessionOptions::default()).await.unwrap();
        let task = async_std::task::spawn(async move { other.get(0).await });
        async_std::task::yield_now().await;
        core.purge().await.unwrap();
        assert!(matches!(
            task.await,
            Err(HypercoreError::SessionClosed { .. })
        ));
    }

    #[async_std::test]
    async fn concurrent_close_and_purge_do_not_underflow_session_counts() {
        let core = SharedCore::from(core_with(&[]).await);
        let other = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 2);
        assert_eq!(
            core.family
                .replication_active_sessions
                .load(Ordering::Acquire),
            2
        );

        // Hold the root so close() stops after marking the child closed and decrementing its
        // activity count. purge() can then close the family and zero both counters before the
        // child resumes.
        let root_guard = core.family.root.lock().await;
        let closing = async_std::task::spawn({
            let other = other.clone();
            async move { other.close().await }
        });
        async_std::task::yield_now().await;

        let purging = async_std::task::spawn({
            let core = core.clone();
            async move { core.purge().await }
        });
        async_std::future::timeout(std::time::Duration::from_secs(1), async {
            while core.family.strong_sessions.load(Ordering::Acquire) != 0 {
                async_std::task::yield_now().await;
            }
        })
        .await
        .expect("purge should retire strong sessions");
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 0);
        assert_eq!(
            core.family
                .replication_active_sessions
                .load(Ordering::Acquire),
            0
        );
        drop(root_guard);

        let _ = closing.await;
        let _ = purging.await;
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 0);
        assert_eq!(
            core.family
                .replication_active_sessions
                .load(Ordering::Acquire),
            0
        );
    }

    #[async_std::test]
    async fn session_creation_cannot_resurrect_family_after_purge() {
        let core = SharedCore::from(core_with(&[b"a"]).await);

        // Snapshot creation passes ensure_open() before acquiring the state lock. Hold that lock
        // so purge() can close the family while creation is suspended.
        let root_guard = core.family.root.lock().await;
        let creating = async_std::task::spawn({
            let core = core.clone();
            async move {
                core.session(SessionOptions {
                    snapshot: true,
                    ..SessionOptions::default()
                })
                .await
            }
        });
        async_std::task::yield_now().await;

        let purging = async_std::task::spawn({
            let core = core.clone();
            async move { core.purge().await }
        });
        async_std::future::timeout(std::time::Duration::from_secs(1), async {
            while !core.family.closing.load(Ordering::Acquire) {
                async_std::task::yield_now().await;
            }
        })
        .await
        .expect("purge should enter the closing state");
        assert!(core.family.closing.load(Ordering::Acquire));
        drop(root_guard);

        let purge_result = purging.await;
        let created = creating.await;
        assert!(purge_result.is_ok());
        assert!(matches!(created, Err(HypercoreError::SessionClosed { .. })));
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 0);
        assert_eq!(
            core.family
                .replication_active_sessions
                .load(Ordering::Acquire),
            0
        );
    }

    #[async_std::test]
    async fn admitted_session_is_closed_if_purge_wins_before_creation_returns() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        core.set_active(false).await.unwrap();

        // A default active child has no async construction work before lifecycle admission. Hold
        // the root lock so it admits itself and increments the counters, then stalls before it can
        // return while setting root activity.
        let root_guard = core.family.root.lock().await;
        let creating = async_std::task::spawn({
            let core = core.clone();
            async move {
                core.session(SessionOptions {
                    active: Some(true),
                    ..SessionOptions::default()
                })
                .await
            }
        });
        async_std::future::timeout(std::time::Duration::from_secs(1), async {
            while core
                .family
                .replication_active_sessions
                .load(Ordering::Acquire)
                == 0
            {
                async_std::task::yield_now().await;
            }
        })
        .await
        .expect("child should reach lifecycle admission");

        let purging = async_std::task::spawn({
            let core = core.clone();
            async move { core.purge().await }
        });
        async_std::future::timeout(std::time::Duration::from_secs(1), async {
            while !core.family.closing.load(Ordering::Acquire) {
                async_std::task::yield_now().await;
            }
        })
        .await
        .expect("purge should enter closing state");
        drop(root_guard);

        assert!(purging.await.is_ok());
        assert!(matches!(
            creating.await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 0);
        assert_eq!(
            core.family
                .replication_active_sessions
                .load(Ordering::Acquire),
            0
        );
    }

    #[async_std::test]
    async fn concurrent_named_sessions_share_one_branch() {
        let core = SharedCore::from(core_with(&[b"a"]).await);

        // Force both creators to pass the initial named-registry lookup before either can clone
        // and publish a branch. They must still converge on one shared named state.
        let root_guard = core.family.root.lock().await;
        let first = async_std::task::spawn({
            let core = core.clone();
            async move {
                core.session(SessionOptions {
                    name: Some("same".into()),
                    ..SessionOptions::default()
                })
                .await
                .unwrap()
            }
        });
        let second = async_std::task::spawn({
            let core = core.clone();
            async move {
                core.session(SessionOptions {
                    name: Some("same".into()),
                    ..SessionOptions::default()
                })
                .await
                .unwrap()
            }
        });
        for _ in 0..32 {
            async_std::task::yield_now().await;
        }
        drop(root_guard);

        let first = first.await;
        let second = second.await;
        let first_branch = first.branch.as_ref().unwrap();
        let second_branch = second.branch.as_ref().unwrap();
        assert!(Arc::ptr_eq(first_branch, second_branch));

        first.append(b"shared").await.unwrap();
        assert_eq!(second.get(1).await.unwrap(), Some(b"shared".to_vec()));
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    #[async_std::test]
    async fn concurrent_corestore_named_sessions_share_one_branch() {
        let directory = tempfile::tempdir().unwrap();
        let handle = crate::CorestoreHandle::open(directory.path()).unwrap();
        let storage = Storage::new_corestore(&handle, None).await.unwrap();
        let core = SharedCore::from(HypercoreBuilder::new(storage).build().await.unwrap());

        let root_guard = core.family.root.lock().await;
        let create = |core: SharedCore| async move {
            core.session(SessionOptions {
                name: Some("same-corestore".into()),
                ..SessionOptions::default()
            })
            .await
            .unwrap()
        };
        let first = async_std::task::spawn(create(core.clone()));
        let second = async_std::task::spawn(create(core.clone()));
        for _ in 0..32 {
            async_std::task::yield_now().await;
        }
        drop(root_guard);

        let first = first.await;
        let second = second.await;
        assert!(Arc::ptr_eq(
            first.branch.as_ref().unwrap(),
            second.branch.as_ref().unwrap()
        ));
    }

    #[async_std::test]
    async fn weak_session_cannot_create_new_strong_session_while_last_strong_closes() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        core.set_active(false).await.unwrap();
        let weak = core
            .session(SessionOptions {
                weak: Some(true),
                active: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 1);

        // close() retires the final strong reference before flushing. Hold the root state so the
        // close pauses after that retirement, then try to admit a fresh strong child through the
        // still-open weak handle.
        let root_guard = core.family.root.lock().await;
        let closing = async_std::task::spawn({
            let core = core.clone();
            async move { core.close().await }
        });
        async_std::future::timeout(std::time::Duration::from_secs(1), async {
            while core.family.strong_sessions.load(Ordering::Acquire) != 0 {
                async_std::task::yield_now().await;
            }
        })
        .await
        .expect("close should retire the final strong session");
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 0);

        let created = weak
            .session(SessionOptions {
                weak: Some(false),
                active: Some(false),
                ..SessionOptions::default()
            })
            .await;
        assert!(matches!(created, Err(HypercoreError::SessionClosed { .. })));

        drop(root_guard);
        closing.await.unwrap();
        assert_eq!(core.family.strong_sessions.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn closed_session_cannot_mark_family_as_finding_peers() {
        let core = SharedCore::from(core_with(&[]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        assert!(child.writable());
        child.close().await.unwrap();
        assert!(!child.writable());
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 0);

        let mut finding = child.finding_peers();
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 0);
        finding.done();
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn finishing_last_finding_peers_guard_wakes_pending_update() {
        let core = SharedCore::from(core_with(&[]).await);
        let mut finding = core.finding_peers();

        let updated = async_std::future::timeout(std::time::Duration::from_secs(1), async {
            let update = core.update(UpdateOptions {
                force: true,
                ..UpdateOptions::default()
            });
            let finish_discovery = async {
                async_std::task::yield_now().await;
                finding.done();
            };
            let (updated, ()) = futures::join!(update, finish_discovery);
            updated
        })
        .await
        .expect("update should wake when peer discovery finishes")
        .unwrap();

        assert!(!updated);
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn transfer_monitors_are_range_scoped_and_constant_state() {
        let core = SharedCore::from(core_with(&[]).await);
        let monitor = core.monitor_replication_range(4, 6);

        core.family.record_transfer(false, 3, 10);
        core.family.record_transfer(false, 4, 11);
        core.family.record_transfer(true, 5, 12);
        core.family.record_transfer(true, 6, 13);

        assert_eq!(
            monitor.stats(),
            ReplicationTransferStats {
                uploaded_blocks: 1,
                uploaded_bytes: 12,
                downloaded_blocks: 1,
                downloaded_bytes: 11,
            }
        );
        assert_eq!(
            core.replication_transfer_stats(),
            ReplicationTransferStats {
                uploaded_blocks: 2,
                uploaded_bytes: 25,
                downloaded_blocks: 2,
                downloaded_bytes: 21,
            }
        );
    }

    #[async_std::test]
    async fn upload_transfer_is_counted_when_payload_is_queued_for_wire() {
        let core = SharedCore::from(core_with(&[]).await);
        core.enqueue_replication([(
            7,
            WireMessage::Data(crate::messages::WireData {
                request: 1,
                fork: 0,
                block: Some(crate::messages::DataBlock {
                    index: 9,
                    value: Some(vec![1, 2, 3]),
                    nodes: Vec::new(),
                }),
                hash: None,
                seek: None,
                upgrade: None,
                manifest: None,
            }),
        )])
        .await;
        let stats = core.replication_transfer_stats();
        assert_eq!(stats.uploaded_blocks, 1);
        assert_eq!(stats.uploaded_bytes, 3);

        let outgoing = core.replication_outgoing_for(7);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(core.replication_transfer_stats(), stats);
    }

    #[async_std::test]
    async fn transfer_events_subtract_each_session_padding() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        child
            .set_encryption(Some(Arc::new(IndexPaddingEncryption)))
            .unwrap();
        let mut root_events = core.subscribe_events();
        let mut child_events = child.subscribe_events();

        core.family.record_transfer(false, 5, 10);
        core.family.broadcast_transfer(false, 5, 10, 7).await;

        assert_eq!(
            root_events.recv().await,
            Some(HypercoreEvent::Download {
                index: 5,
                byte_length: 10,
                peer: 7,
            })
        );
        assert_eq!(
            child_events.recv().await,
            Some(HypercoreEvent::Download {
                index: 5,
                byte_length: 7,
                peer: 7,
            })
        );
        assert_eq!(core.replication_transfer_stats().downloaded_bytes, 10);
    }

    #[async_std::test]
    async fn closing_session_retires_its_outstanding_finding_peer_guards() {
        let core = SharedCore::from(core_with(&[]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        let mut first = child.finding_peers();
        let mut second = child.finding_peers();
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 2);

        child.close().await.unwrap();
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 0);

        // Guard cleanup after close must be harmless and must not underflow the family counter.
        first.done();
        second.done();
        assert_eq!(core.family.finding_peers.load(Ordering::Acquire), 0);
    }

    #[async_std::test]
    async fn closed_sessions_are_removed_from_family_handle_registry() {
        let core = SharedCore::from(core_with(&[]).await);
        let child = core.session(SessionOptions::default()).await.unwrap();
        assert_eq!(core.family.handles.lock().unwrap().len(), 2);

        child.close().await.unwrap();
        assert!(child.closed());
        // Keep `child` alive: the registry should track live open handles, not every handle object
        // that has ever existed in the family.
        assert_eq!(core.family.handles.lock().unwrap().len(), 1);
        assert!(!core.closed());
    }

    #[async_std::test]
    async fn last_strong_close_closes_weak_sessions_and_branch_states() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let weak_named = core
            .session(SessionOptions {
                name: Some("weak-branch".into()),
                weak: Some(true),
                active: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        let branch = weak_named.branch.as_ref().unwrap().clone();
        let mut weak_events = weak_named.subscribe_events();
        assert!(!weak_named.closed());
        assert!(!branch.core.lock().await.closed());

        core.close().await.unwrap();

        assert_eq!(weak_events.recv().await, Some(HypercoreEvent::Close));
        assert_eq!(weak_events.recv().await, None);
        assert!(weak_named.closed());
        assert!(branch.core.lock().await.closed());
        assert!(matches!(
            weak_named.get(0).await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert!(core.family.named.lock().unwrap().is_empty());
        assert!(core.family.branches.lock().unwrap().is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn failed_named_base_persistence_does_not_advance_in_memory_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let invalid_target = dir.path().join("session-base");
        std::fs::create_dir(&invalid_target).unwrap();
        let branch = BranchState {
            core: Arc::new(Mutex::new(async_std::task::block_on(core_with(&[])))),
            native_corestore: false,
            open_handles: AtomicUsize::new(0),
            atomic_default: false,
            base_length: AtomicU64::new(3),
            base_fork: AtomicU64::new(0),
            parent_generation: AtomicU64::new(0),
            dependency_parent: None,
            pending_user_data: StdMutex::new(HashSet::new()),
            pending_tree_event: StdMutex::new(None),
            cleared_ranges: StdMutex::new(Vec::new()),
            metadata_path: Some(invalid_target),
            fork_metadata_path: None,
        };

        assert!(branch.set_base_length(7).is_err());
        assert_eq!(branch.base_length(), 3);
    }

    #[async_std::test]
    async fn final_family_close_clears_snapshot_registry() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let snapshot = core
            .session(SessionOptions {
                snapshot: true,
                weak: Some(true),
                active: Some(false),
                ..SessionOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(core.family.snapshots.lock().unwrap().len(), 1);

        core.close().await.unwrap();
        assert!(snapshot.closed());
        assert!(core.family.snapshots.lock().unwrap().is_empty());
    }

    #[async_std::test]
    async fn closing_family_ignores_late_wire_work_like_javascript_11_35_2() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        core.family.closing.store(true, Ordering::Release);

        let events = core
            .replication_message(
                u64::MAX,
                WireMessage::Range(crate::messages::WireRange {
                    drop: false,
                    start: 0,
                    length: 1,
                }),
            )
            .await
            .unwrap();
        assert!(events.is_empty());
        assert!(core.replication_outgoing().is_empty());
    }

    #[async_std::test]
    async fn failed_atomic_checkout_does_not_leave_branch_registry_entry() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let before = core.family.branches.lock().unwrap().len();

        assert!(
            core.session(SessionOptions {
                atomic: true,
                checkout: Some(2),
                ..SessionOptions::default()
            })
            .await
            .is_err()
        );

        assert_eq!(core.family.branches.lock().unwrap().len(), before);
    }

    #[async_std::test]
    async fn failed_snapshot_checkout_does_not_leave_snapshot_registry_entry() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let before = core.family.snapshots.lock().unwrap().len();

        assert!(
            core.session(SessionOptions {
                snapshot: true,
                atomic: true,
                checkout: Some(2),
                ..SessionOptions::default()
            })
            .await
            .is_err()
        );

        assert_eq!(core.family.snapshots.lock().unwrap().len(), before);
    }
}
