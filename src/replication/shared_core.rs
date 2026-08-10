//! Shared Hypercore sessions with Hypercore 11-style branch, snapshot, and commit semantics.

use crate::messages::{Proof, RequestBlock, RequestSeek, RequestUpgrade};
use crate::{
    AppendOutcome, Hypercore, HypercoreError, Info, PartialKeypair,
};
use async_broadcast::{InactiveReceiver, Receiver, Sender, broadcast};
use futures::{FutureExt, future::{Either, select}};
use futures_timer::Delay;
use std::time::{Duration, Instant};
use async_lock::Mutex;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex as StdMutex, Weak,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use super::{
    CoreInfo, CoreMethods, CoreMethodsError, Event, ReplicationMethods, ReplicationMethodsError,
};

/// Options used to create a Hypercore session.
#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    /// Session-local signing key pair. It does not mutate the underlying core key pair.
    pub key_pair: Option<PartialKeypair>,
    /// Explicit writable policy. `None` inherits the parent session policy.
    pub writable: Option<bool>,
    /// Missing-data wait policy. `None` inherits the parent session policy.
    pub wait: Option<bool>,
    /// Missing-data timeout in milliseconds. `None` inherits the parent session timeout.
    pub timeout_ms: Option<u64>,
    /// Weak sessions do not keep the shared core alive.
    pub weak: Option<bool>,
    /// Replication activity state. `None` inherits the parent session state.
    pub active: Option<bool>,
    /// Create an isolated read-only snapshot.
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
    /// Checkout length for a named or atomic branch.
    pub checkout: Option<u64>,
}

/// Per-read wait and timeout overrides.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOptions {
    /// Override the session's missing-data wait policy.
    pub wait: Option<bool>,
    /// Override the session timeout in milliseconds. Zero disables the timeout.
    pub timeout_ms: Option<u64>,
}

/// Options for [`SharedCore::update`].
#[derive(Debug, Clone, Copy, Default)]
pub struct UpdateOptions {
    /// Allow a writable session to request a remote head update.
    pub force: bool,
    /// Override whether to wait for peers. By default this follows active `finding_peers` guards.
    pub wait: Option<bool>,
    /// Override the session timeout in milliseconds. Zero disables the timeout.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Default,
    Named,
    Atomic,
    Snapshot,
}

#[derive(Debug)]
struct BranchState {
    core: Arc<Mutex<Hypercore>>,
    base_length: AtomicU64,
    atomic_parent: Option<Weak<Mutex<Hypercore>>>,
    pending_user_data: StdMutex<HashMap<String, Option<Vec<u8>>>>,
    #[cfg(not(target_arch = "wasm32"))]
    metadata_path: Option<std::path::PathBuf>,
}

impl BranchState {
    fn base_length(&self) -> u64 { self.base_length.load(Ordering::Acquire) }

    fn set_base_length(&self, length: u64) -> Result<(), HypercoreError> {
        self.base_length.store(length, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = self.metadata_path.as_ref() {
            std::fs::write(path, length.to_le_bytes())?;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct SessionLocal {
    key_pair: StdMutex<Option<PartialKeypair>>,
    active: AtomicBool,
    marking: AtomicBool,
    closed: AtomicBool,
    close_signal: Sender<()>,
    _close_guard: InactiveReceiver<()>,
}

#[derive(Debug)]
struct SnapshotRegistration {
    source: Weak<Mutex<Hypercore>>,
    compat_length: Weak<AtomicU64>,
}

#[derive(Debug)]
struct SessionFamily {
    root: Arc<Mutex<Hypercore>>,
    discovery_id: String,
    named: StdMutex<HashMap<String, Arc<BranchState>>>,
    branches: StdMutex<Vec<Weak<BranchState>>>,
    snapshots: StdMutex<Vec<SnapshotRegistration>>,
    handles: StdMutex<Vec<Weak<SessionLocal>>>,
    shutdown: Sender<()>,
    _shutdown_guard: InactiveReceiver<()>,
    strong_sessions: AtomicUsize,
    active_sessions: AtomicUsize,
    finding_peers: AtomicUsize,
}

/// RAII guard returned by [`SharedCore::finding_peers`].
#[derive(Debug)]
pub struct FindingPeers {
    family: Weak<SessionFamily>,
    active: bool,
}

impl FindingPeers {
    /// End this peer-discovery interval early. Calling this more than once is harmless.
    pub fn done(&mut self) {
        if !self.active { return; }
        self.active = false;
        if let Some(family) = self.family.upgrade() {
            family.finding_peers.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for FindingPeers {
    fn drop(&mut self) { self.done(); }
}

#[derive(Debug, Clone)]
struct AtomEntry {
    target: Arc<Mutex<Hypercore>>,
    branch: Arc<BranchState>,
    key_pair: Option<PartialKeypair>,
    readonly: bool,
}

/// A reusable Hypercore-style storage atom.
///
/// Sessions created with the same atom remain isolated from their parent cores until
/// [`SharedAtom::flush`] publishes every registered branch. The atom can be flushed
/// repeatedly; each successful flush advances the dependency boundary for later edits.
#[derive(Debug, Clone, Default)]
pub struct SharedAtom {
    entries: Arc<StdMutex<Vec<AtomEntry>>>,
}

impl SharedAtom {
    /// Create an empty transaction.
    pub fn new() -> Self { Self::default() }

    fn register(&self, entry: AtomEntry) {
        let mut entries = self.entries.lock().expect("atom registry poisoned");
        if entries.iter().any(|existing| Arc::ptr_eq(&existing.branch, &entry.branch)) { return; }
        entries.push(entry);
    }

    /// Publish every atomic session registered with this transaction.
    pub async fn flush(&self) -> Result<(), HypercoreError> {
        let entries = self.entries.lock().expect("atom registry poisoned").clone();
        for entry in entries {
            if entry.readonly { return Err(HypercoreError::NotWritable); }
            if commit_atomic_state(&entry.target, &entry.branch, entry.key_pair.as_ref(), None).await?.is_none() {
                return Err(HypercoreError::InvalidOperation { context: "Atomic session no longer shares a compatible parent prefix".into() });
            }
        }
        Ok(())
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
    branch: Option<Arc<BranchState>>,
    snapshot_compat_length: Option<Arc<AtomicU64>>,
    snapshot_reorg_limit: Option<Arc<AtomicU64>>,
    readonly: bool,
    wait: bool,
    timeout_ms: u64,
    weak: bool,
    local: Arc<SessionLocal>,
}

impl From<Hypercore> for SharedCore {
    fn from(core: Hypercore) -> Self {
        let key_pair = core.key_pair().cloned();
        let readonly = core.readonly();
        let wait = core.wait();
        let timeout_ms = core.timeout();
        let active = core.active();
        let discovery_id = crate::encode_id(&core.discovery_key());
        let state = Arc::new(Mutex::new(core));
        let (mut close_signal, close_receiver) = broadcast(1);
        close_signal.set_await_active(false);
        let close_guard = close_receiver.deactivate();
        let local = Arc::new(SessionLocal {
            key_pair: StdMutex::new(key_pair),
            active: AtomicBool::new(active),
            marking: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_signal,
            _close_guard: close_guard,
        });
        let (mut shutdown, shutdown_receiver) = broadcast(1);
        shutdown.set_await_active(false);
        let shutdown_guard = shutdown_receiver.deactivate();
        let family = Arc::new(SessionFamily {
            root: state.clone(),
            discovery_id,
            named: StdMutex::new(HashMap::new()),
            branches: StdMutex::new(Vec::new()),
            snapshots: StdMutex::new(Vec::new()),
            handles: StdMutex::new(vec![Arc::downgrade(&local)]),
            shutdown,
            _shutdown_guard: shutdown_guard,
            strong_sessions: AtomicUsize::new(1),
            active_sessions: AtomicUsize::new(usize::from(active)),
            finding_peers: AtomicUsize::new(0),
        });
        Self {
            state,
            family,
            kind: SessionKind::Default,
            branch: None,
            snapshot_compat_length: None,
            snapshot_reorg_limit: None,
            readonly,
            wait,
            timeout_ms,
            weak: false,
            local,
        }
    }
}

async fn commit_atomic_state(
    target: &Arc<Mutex<Hypercore>>,
    branch: &Arc<BranchState>,
    key_pair: Option<&PartialKeypair>,
    length: Option<u64>,
) -> Result<Option<AppendOutcome>, HypercoreError> {
    let mut dst = target.lock().await;
    let mut src = branch.core.lock().await;
    let target_length = length.unwrap_or(src.length());
    if target_length > src.length() {
        return Err(HypercoreError::BadArgument {
            context: format!("Commit length {target_length} exceeds branch length {}", src.length()),
        });
    }

    let base_length = branch.base_length();
    if target_length < base_length { return Ok(None); }

    let source_fork = src.fork();
    let user_data_ops = branch.pending_user_data.lock().expect("atomic user-data journal poisoned").clone();

    // A storage atom is an overlay, not a conflict-checked named batch. Parent
    // mutations below the atom's dependency boundary remain visible, while the
    // atom authoritatively overwrites its own suffix. If the parent has been
    // truncated below that boundary, the atom restores the missing prefix from
    // its transaction view. This mirrors HypercoreStorage Atom.flush().
    let overwrite_start = base_length.min(dst.length());
    let mut blocks = Vec::with_capacity((target_length - overwrite_start) as usize);
    for index in overwrite_start..target_length {
        let Some(block) = src.get(index).await? else { return Ok(None); };
        blocks.push(block);
    }
    drop(src);

    if dst.length() != overwrite_start || dst.fork() != source_fork {
        dst.truncate_session(overwrite_start, Some(source_fork), key_pair, false).await?;
    }
    if !blocks.is_empty() {
        let refs: Vec<&[u8]> = blocks.iter().map(Vec::as_slice).collect();
        dst.append_session(refs, key_pair, false).await?;
    }
    for (key, value) in &user_data_ops {
        dst.set_user_data(key.clone(), value.clone()).await?;
    }
    {
        let mut pending = branch.pending_user_data.lock().expect("atomic user-data journal poisoned");
        for (key, value) in &user_data_ops {
            if pending.get(key) == Some(value) { pending.remove(key); }
        }
    }
    branch.set_base_length(target_length)?;

    // A reusable JS atom observes the state produced by its last flush. Refresh
    // the isolated Rust view so subsequent edits start from that exact head,
    // including parent-prefix changes that were visible through the atom overlay.
    let outcome = AppendOutcome { length: dst.length(), byte_length: dst.byte_length() };
    let refreshed = dst.branch_copy(None).await?;
    drop(dst);
    *branch.core.lock().await = refreshed;
    Ok(Some(outcome))
}

impl SharedCore {
    /// Create a shared session root from a [`Hypercore`].
    pub fn from_hypercore(core: Hypercore) -> Self { core.into() }

    /// Return whether this session handle has been closed.
    pub fn closed(&self) -> bool { self.local.closed.load(Ordering::Acquire) }

    /// Return whether this session is weak and therefore does not keep the core alive.
    pub const fn weak(&self) -> bool { self.weak }

    /// Return the session-local missing-data wait policy.
    pub const fn wait(&self) -> bool { self.wait }

    /// Return the session-local timeout in milliseconds.
    pub const fn timeout(&self) -> u64 { self.timeout_ms }

    /// Return the session-local active state.
    pub fn active(&self) -> bool { self.local.active.load(Ordering::Acquire) }

    /// Enable or disable this session's contribution to replication activity.
    pub async fn set_active(&self, active: bool) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let previous = self.local.active.swap(active, Ordering::AcqRel);
        if previous == active { return Ok(()); }
        let count = if active {
            self.family.active_sessions.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.family.active_sessions.fetch_sub(1, Ordering::AcqRel) - 1
        };
        self.family.root.lock().await.set_active(count != 0);
        Ok(())
    }

    /// Mark peer discovery as active until the returned guard is dropped.
    pub fn finding_peers(&self) -> FindingPeers {
        self.family.finding_peers.fetch_add(1, Ordering::AcqRel);
        FindingPeers { family: Arc::downgrade(&self.family), active: true }
    }

    /// Return whether this session permits mutation.
    pub fn writable(&self) -> bool {
        !self.readonly
            && (self.kind != SessionKind::Default
                || self.local.key_pair.lock().expect("session key pair poisoned").as_ref().and_then(|pair| pair.secret.as_ref()).is_some())
    }

    /// Number of non-weak ordinary/session handles keeping the shared core alive.
    pub fn active_sessions(&self) -> usize { self.family.strong_sessions.load(Ordering::Acquire) }

    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed() {
            Err(HypercoreError::SessionClosed { context: "Hypercore session is closed".into() })
        } else {
            Ok(())
        }
    }

    fn snapshot_compat_length(&self) -> Option<u64> {
        self.snapshot_compat_length.as_ref().map(|length| length.load(Ordering::Acquire))
    }

    fn atomic_parent_for_index(&self, index: u64) -> Option<Arc<Mutex<Hypercore>>> {
        let branch = self.branch.as_ref()?;
        if self.kind != SessionKind::Atomic || index >= branch.base_length() { return None; }
        branch.atomic_parent.as_ref()?.upgrade()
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
        let mut snapshots = self.family.snapshots.lock().expect("snapshot registry poisoned");
        snapshots.retain(|registration| {
            let Some(source) = registration.source.upgrade() else { return false; };
            let Some(compat_length) = registration.compat_length.upgrade() else { return false; };
            // Hypercore JS lowers every snapshot when the default state truncates,
            // and otherwise lowers snapshots belonging to the same session state.
            if truncating_default || Arc::ptr_eq(&source, state) {
                compat_length.fetch_min(length, Ordering::AcqRel);
            }
            true
        });
    }

    /// Create a child session.
    pub async fn session(&self, options: SessionOptions) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        let atom = options.atom.clone();
        let atomic = options.atomic || atom.is_some();
        if options.checkout.is_some() && options.name.is_none() && !atomic {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Checkouts are only supported on atoms or named sessions ({})", self.family.discovery_id),
            });
        }

        let weak = options.weak.unwrap_or(self.weak);
        let readonly = options.writable.map_or(self.readonly, |writable| !writable);
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let active = options.active.unwrap_or(!weak);
        let key_pair = options.key_pair.or_else(|| self.local.key_pair.lock().expect("session key pair poisoned").clone());
        let marking = self.local.marking.load(Ordering::Acquire);

        let (state, kind, branch, snapshot_compat_length, snapshot_reorg_limit) = if options.snapshot {
            if self.kind == SessionKind::Snapshot {
                (
                    self.state.clone(),
                    SessionKind::Snapshot,
                    None,
                    self.snapshot_compat_length.clone(),
                    self.snapshot_reorg_limit.clone(),
                )
            } else {
                let mut source = self.state.lock().await;
                let snapshot = source.snapshot().await?;
                let reorg_limit = Arc::new(AtomicU64::new(u64::MAX));
                source.register_snapshot_reorg_limit(&reorg_limit);
                drop(source);
                let root_length = self.family.root.lock().await.length();
                let compat_length = Arc::new(AtomicU64::new(snapshot.length().min(root_length)));
                self.family.snapshots.lock().expect("snapshot registry poisoned").push(SnapshotRegistration {
                    source: Arc::downgrade(&self.state),
                    compat_length: Arc::downgrade(&compat_length),
                });
                (
                    Arc::new(Mutex::new(snapshot)),
                    SessionKind::Snapshot,
                    None,
                    Some(compat_length),
                    Some(reorg_limit),
                )
            }
        } else if let Some(name) = options.name.as_deref() {
            let branch = self.named_branch(name, options.overwrite).await?;
            (branch.core.clone(), SessionKind::Named, Some(branch), None, None)
        } else if atomic {
            let mut parent = self.state.lock().await;
            let base_length = parent.length();
            let branch = Arc::new(BranchState {
                core: Arc::new(Mutex::new(parent.branch_copy(None).await?)),
                base_length: AtomicU64::new(base_length),
                atomic_parent: Some(Arc::downgrade(&self.state)),
                pending_user_data: StdMutex::new(HashMap::new()),
                #[cfg(not(target_arch = "wasm32"))]
                metadata_path: None,
            });
            self.family.branches.lock().expect("branch registry poisoned").push(Arc::downgrade(&branch));
            (branch.core.clone(), SessionKind::Atomic, Some(branch), None, None)
        } else {
            (self.state.clone(), SessionKind::Default, None, None, None)
        };

        if let Some(checkout) = options.checkout {
            let mut core = state.lock().await;
            if checkout > core.length() {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Invalid checkout {checkout}, length is {}", core.length()),
                });
            }
            if core.manifest().and_then(|manifest| manifest.prologue.as_ref()).is_some_and(|p| checkout < p.length) {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Invalid checkout {checkout}: checkout breaks manifest prologue"),
                });
            }
            if checkout < core.length() { core.truncate_branch(checkout).await?; }
            if let Some(branch) = branch.as_ref() {
                branch.set_base_length(branch.base_length().min(checkout))?;
            }
        }

        if !weak { self.family.strong_sessions.fetch_add(1, Ordering::AcqRel); }
        if active {
            if self.family.active_sessions.fetch_add(1, Ordering::AcqRel) == 0 {
                self.family.root.lock().await.set_active(true);
            }
        }
        let (mut close_signal, close_receiver) = broadcast(1);
        close_signal.set_await_active(false);
        let close_guard = close_receiver.deactivate();
        let local = Arc::new(SessionLocal {
            key_pair: StdMutex::new(key_pair),
            active: AtomicBool::new(active),
            marking: AtomicBool::new(marking),
            closed: AtomicBool::new(false),
            close_signal,
            _close_guard: close_guard,
        });
        self.family.handles.lock().expect("session handle registry poisoned").push(Arc::downgrade(&local));
        let session = Self {
            state,
            family: self.family.clone(),
            kind,
            branch,
            snapshot_compat_length,
            snapshot_reorg_limit,
            readonly: readonly || kind == SessionKind::Snapshot,
            wait,
            timeout_ms,
            weak,
            local,
        };
        if let Some(atom) = atom {
            let branch = session.branch.as_ref().expect("atom session has branch state").clone();
            atom.register(AtomEntry {
                target: self.state.clone(),
                branch,
                key_pair: self.local.key_pair.lock().expect("session key pair poisoned").clone(),
                readonly: self.readonly,
            });
        }
        Ok(session)
    }

    /// Create an isolated read-only snapshot session.
    pub async fn snapshot(&self) -> Result<Self, HypercoreError> {
        self.session(SessionOptions { snapshot: true, ..SessionOptions::default() }).await
    }

    async fn named_branch(&self, name: &str, overwrite: bool) -> Result<Arc<BranchState>, HypercoreError> {
        if !overwrite {
            if let Some(branch) = self.family.named.lock().expect("named session registry poisoned").get(name).cloned() {
                return Ok(branch);
            }
        }

        let mut parent = self.state.lock().await;
        let base_length = parent.length();
        #[cfg(not(target_arch = "wasm32"))]
        let dir = parent.named_session_dir(name);
        #[cfg(target_arch = "wasm32")]
        let dir: Option<std::path::PathBuf> = None;

        #[cfg(not(target_arch = "wasm32"))]
        let existing = dir.as_ref().is_some_and(|path| !overwrite && path.join("oplog").metadata().is_ok_and(|m| m.len() > 0));
        #[cfg(target_arch = "wasm32")]
        let existing = false;

        #[cfg(not(target_arch = "wasm32"))]
        let metadata_path = dir.as_ref().map(|path| path.join("session-base"));
        #[cfg(not(target_arch = "wasm32"))]
        let persisted_base = if existing {
            metadata_path.as_ref().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| {
                <[u8; 8]>::try_from(bytes.as_slice()).ok().map(u64::from_le_bytes)
            })
        } else { None };
        #[cfg(target_arch = "wasm32")]
        let persisted_base = None;

        let mut core = if existing {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let storage = crate::Storage::new_disk(dir.as_ref().expect("existing named directory"), false).await?;
                let mut builder = crate::HypercoreBuilder::new(storage)
                    .key(*parent.key())
                    .open(true)
                    .wait(parent.wait())
                    .timeout(parent.timeout())
                    .active(parent.active());
                if let Some((key, block)) = parent.encryption_configuration() {
                    builder = if block { builder.block_encryption_key(key) } else { builder.encryption_key(key) };
                }
                builder.build().await?
            }
            #[cfg(target_arch = "wasm32")]
            unreachable!()
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            let copy = parent.branch_copy(dir.as_ref()).await?;
            #[cfg(target_arch = "wasm32")]
            let copy = parent.branch_copy(None).await?;
            copy
        };
        if core.key_pair().and_then(|pair| pair.secret.as_ref()).is_some() { core.make_read_only().await?; }
        let branch = Arc::new(BranchState {
            core: Arc::new(Mutex::new(core)),
            base_length: AtomicU64::new(persisted_base.unwrap_or(base_length)),
            atomic_parent: None,
            pending_user_data: StdMutex::new(HashMap::new()),
            #[cfg(not(target_arch = "wasm32"))]
            metadata_path,
        });
        if !existing { branch.set_base_length(base_length)?; }
        self.family.branches.lock().expect("branch registry poisoned").push(Arc::downgrade(&branch));
        self.family.named.lock().expect("named session registry poisoned").insert(name.to_owned(), branch.clone());
        Ok(branch)
    }

    /// Return the current session info.
    pub async fn info(&self) -> Result<Info, HypercoreError> {
        self.ensure_open()?;
        Ok(self.state.lock().await.info())
    }

    /// Return the current block length.
    pub async fn length(&self) -> Result<u64, HypercoreError> {
        self.ensure_open()?;
        Ok(self.state.lock().await.length())
    }

    /// Return the authenticated/base length for this session state.
    pub async fn signed_length(&self) -> Result<u64, HypercoreError> {
        self.ensure_open()?;
        if let Some(branch) = self.branch.as_ref() { return Ok(branch.base_length()); }
        if let Some(compat_length) = self.snapshot_compat_length() {
            let snapshot_length = self.state.lock().await.length();
            let root_length = self.family.root.lock().await.length();
            let reorg_limit = self
                .snapshot_reorg_limit
                .as_ref()
                .map_or(u64::MAX, |length| length.load(Ordering::Acquire));
            return Ok(snapshot_length.min(root_length).min(compat_length).min(reorg_limit));
        }
        Ok(self.state.lock().await.signed_length())
    }

    /// Return the current logical byte length.
    pub async fn byte_length(&self) -> Result<u64, HypercoreError> {
        self.ensure_open()?;
        Ok(self.state.lock().await.byte_length())
    }

    /// Check whether a block is locally available.
    pub async fn has(&self, index: u64) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        if self.kind == SessionKind::Atomic
            && let Some(branch) = self.branch.as_ref()
            && let Some(parent) = branch.atomic_parent.as_ref().and_then(Weak::upgrade)
        {
            if index >= self.state.lock().await.length() { return Ok(false); }
            // HypercoreStorage atoms overlay block/tree writes but their in-memory
            // availability bitfield continues to reflect the underlying parent until
            // the atom is flushed. Consequently an atom can `get()` a freshly appended
            // overlay block while `has()` still reports false for it.
            return Ok(parent.lock().await.has(index));
        }
        Ok(self.state.lock().await.has(index))
    }

    /// Check whether every block in `[start, end)` is locally available.
    ///
    /// Snapshot range checks only inspect the frozen snapshot storage. They intentionally do
    /// not consult the live-parent fallback used by [`SharedCore::get`], matching Hypercore JS.
    pub async fn has_range(&self, start: u64, end: u64) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        if end < start && self.kind != SessionKind::Default { return Ok(false); }
        if self.kind == SessionKind::Atomic
            && let Some(branch) = self.branch.as_ref()
            && let Some(parent) = branch.atomic_parent.as_ref().and_then(Weak::upgrade)
        {
            let length = self.state.lock().await.length();
            if end > length { return Ok(false); }
            return parent.lock().await.has_range(start, end);
        }
        self.state.lock().await.has_range(start, end)
    }

    /// Read a block using this session's default wait and timeout policy.
    pub async fn get(&self, index: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.get_with_options(index, ReadOptions::default()).await
    }

    /// Read a block with per-call wait and timeout overrides.
    pub async fn get_with_options(&self, index: u64, options: ReadOptions) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let atomic_parent = self.atomic_parent_for_index(index);
        let mut events = if self.kind == SessionKind::Snapshot {
            self.family.root.lock().await.event_subscribe()
        } else if let Some(parent) = atomic_parent.as_ref() {
            parent.lock().await.event_subscribe()
        } else {
            self.state.lock().await.event_subscribe()
        };
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(timeout_ms);
        loop {
            self.ensure_open()?;
            if self.local.marking.load(Ordering::Acquire) {
                let end = index.checked_add(1).ok_or_else(|| HypercoreError::BadArgument {
                    context: "Marked block index overflows u64".into(),
                })?;
                self.mark_block(index, end).await?;
            }
            if let Some(parent) = atomic_parent.as_ref() {
                if let Some(value) = parent.lock().await.get(index).await? { return Ok(Some(value)); }
            } else if let Some(value) = self.state.lock().await.get(index).await? {
                return Ok(Some(value));
            }
            if self.kind == SessionKind::Snapshot {
                self.check_snapshot_index(index)?;
                let value = self.family.root.lock().await.get(index).await?;
                self.check_snapshot_index(index)?;
                if value.is_some() { return Ok(value); }
            }
            if !wait { return Ok(None); }
            self.wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline).await?;
        }
    }

    /// Read a raw authenticated block without decryption, using per-call wait policy.
    pub async fn get_raw_with_options(&self, index: u64, options: ReadOptions) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let atomic_parent = self.atomic_parent_for_index(index);
        let mut events = if self.kind == SessionKind::Snapshot {
            self.family.root.lock().await.event_subscribe()
        } else if let Some(parent) = atomic_parent.as_ref() {
            parent.lock().await.event_subscribe()
        } else {
            self.state.lock().await.event_subscribe()
        };
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(timeout_ms);
        loop {
            self.ensure_open()?;
            if self.local.marking.load(Ordering::Acquire) {
                let end = index.checked_add(1).ok_or_else(|| HypercoreError::BadArgument {
                    context: "Marked block index overflows u64".into(),
                })?;
                self.mark_block(index, end).await?;
            }
            if let Some(parent) = atomic_parent.as_ref() {
                if let Some(value) = parent.lock().await.get_raw(index).await? { return Ok(Some(value)); }
            } else if let Some(value) = self.state.lock().await.get_raw(index).await? {
                return Ok(Some(value));
            }
            if self.kind == SessionKind::Snapshot {
                self.check_snapshot_index(index)?;
                let value = self.family.root.lock().await.get_raw(index).await?;
                self.check_snapshot_index(index)?;
                if value.is_some() { return Ok(value); }
            }
            if !wait { return Ok(None); }
            self.wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline).await?;
        }
    }

    /// Seek a byte offset using this session's default wait and timeout policy.
    pub async fn seek(&self, bytes: u64) -> Result<Option<(u64, u64)>, HypercoreError> {
        self.seek_with_options(bytes, ReadOptions::default()).await
    }

    /// Seek a byte offset with per-call wait and timeout overrides.
    pub async fn seek_with_options(&self, bytes: u64, options: ReadOptions) -> Result<Option<(u64, u64)>, HypercoreError> {
        self.ensure_open()?;
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let mut events = self.state.lock().await.event_subscribe();
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(timeout_ms);
        loop {
            self.ensure_open()?;
            if let Some(value) = self.state.lock().await.seek(bytes).await? { return Ok(Some(value)); }
            if !wait { return Ok(None); }
            self.wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline).await?;
        }
    }

    /// Wait for an authenticated remote head upgrade.
    pub async fn update(&self, options: UpdateOptions) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        if self.kind == SessionKind::Snapshot { return Ok(false); }
        if self.writable() && !options.force { return Ok(false); }
        let wait = options.wait.unwrap_or_else(|| self.family.finding_peers.load(Ordering::Acquire) != 0);
        if !wait { return Ok(false); }

        let before = self.state.lock().await.info();
        let mut events = self.state.lock().await.event_subscribe();
        let mut closed = self.local.close_signal.new_receiver();
        let mut shutdown = self.family.shutdown.new_receiver();
        let deadline = Self::deadline(options.timeout_ms.unwrap_or(self.timeout_ms));
        loop {
            self.wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline).await?;
            let now = self.state.lock().await.info();
            if now.fork != before.fork || now.length != before.length { return Ok(true); }
        }
    }

    fn deadline(timeout_ms: u64) -> Option<Instant> {
        (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms))
    }

    async fn wait_for_replication(
        &self,
        events: &mut Receiver<Event>,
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
        let Some(deadline) = deadline else { return wait_change.await };
        let now = Instant::now();
        if now >= deadline { return Err(HypercoreError::RequestTimeout); }
        futures::pin_mut!(wait_change);
        let timeout = Delay::new(deadline - now);
        futures::pin_mut!(timeout);
        match select(wait_change, timeout).await {
            Either::Left((result, _)) => result,
            Either::Right(((), _)) => Err(HypercoreError::RequestTimeout),
        }
    }

    /// Return whether automatic mark-on-read is enabled for this session.
    pub fn marking(&self) -> bool { self.local.marking.load(Ordering::Acquire) }

    /// Persist GC marks for `[start, end)` in this session's storage.
    /// Snapshot marks intentionally target the parent storage, matching Hypercore JS.
    pub async fn mark_block(&self, start: u64, end: u64) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if self.kind == SessionKind::Snapshot {
            self.family.root.lock().await.mark_block(start, end).await
        } else {
            self.state.lock().await.mark_block(start, end).await
        }
    }

    /// Clear persisted GC markings for this session's storage.
    pub async fn clear_markings(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if self.kind == SessionKind::Snapshot {
            self.family.root.lock().await.clear_markings().await
        } else {
            self.state.lock().await.clear_markings().await
        }
    }

    /// Enable automatic mark-on-read for this session.
    pub async fn start_marking(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if self.local.marking.load(Ordering::Acquire) {
            return Err(HypercoreError::InvalidOperation { context: "Hypercore cannot be gc'ed when already in gc mode".into() });
        }
        match self.kind {
            SessionKind::Named => return Err(HypercoreError::InvalidOperation { context: "Hypercore cannot be gc'ed when a named session".into() }),
            SessionKind::Atomic => return Err(HypercoreError::InvalidOperation { context: "Hypercore cannot be gc'ed when an atomic session".into() }),
            SessionKind::Default | SessionKind::Snapshot => {}
        }
        self.clear_markings().await?;
        self.local.marking.store(true, Ordering::Release);
        Ok(())
    }

    /// Clear unmarked blocks and finish a mark-and-sweep pass.
    pub async fn sweep(&self) -> Result<crate::ClearOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.kind == SessionKind::Snapshot {
            return Err(HypercoreError::InvalidOperation { context: "Cannot sweep a snapshot".into() });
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
        self.ensure_open()?;
        // Hypercore returns before acquiring a snapshot write batch for empty, reversed, or
        // entirely out-of-range clears, so those no-ops also succeed on snapshots.
        let length = self.length().await?;
        if start >= end || start >= length { return Ok(()); }
        if self.kind == SessionKind::Snapshot {
            return Err(HypercoreError::InvalidOperation { context: "Cannot clear a snapshot".into() });
        }
        self.state.lock().await.clear(start, end).await
    }

    /// Clear locally stored blocks and return Hypercore 11's public `diff` result.
    ///
    /// Hypercore JS 11.35.1 currently leaves `cleared.blocks` at zero even when blocks are
    /// removed, so this public compatibility method deliberately preserves that observable quirk.
    pub async fn clear_with_diff(&self, start: u64, end: u64) -> Result<crate::ClearOutcome, HypercoreError> {
        self.clear(start, end).await?;
        Ok(crate::ClearOutcome { blocks: 0 })
    }

    /// Append one block using this session's signing policy.
    pub async fn append(&self, data: &[u8]) -> Result<AppendOutcome, HypercoreError> {
        self.append_batch([data]).await
    }

    /// Append a batch using this session's signing policy.
    pub async fn append_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(&self, batch: B) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.readonly { return Err(HypercoreError::NotWritable); }
        let key_pair = self.local.key_pair.lock().expect("session key pair poisoned").clone();
        let mut core = self.state.lock().await;
        let unsigned = self.kind == SessionKind::Named;
        core.append_session(batch, key_pair.as_ref(), unsigned).await
    }

    /// Truncate this session state.
    pub async fn truncate(&self, length: u64, fork: Option<u64>) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.readonly { return Err(HypercoreError::NotWritable); }
        let key_pair = self.local.key_pair.lock().expect("session key pair poisoned").clone();
        let mut core = self.state.lock().await;
        let unsigned = self.kind == SessionKind::Named;
        let outcome = core.truncate_session(length, fork, key_pair.as_ref(), unsigned).await?;
        drop(core);
        self.lower_snapshot_compatibility(&self.state, length);
        if let Some(branch) = self.branch.as_ref()
            && length < branch.base_length()
        {
            branch.set_base_length(length)?;
        }
        Ok(outcome)
    }

    /// Read a user-data value from this session state.
    pub async fn user_data(&self, key: &str) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        Ok(self.state.lock().await.get_user_data(key).map(<[u8]>::to_vec))
    }

    /// Set or remove a user-data value in this session state.
    pub async fn set_user_data(&self, key: impl Into<String>, value: Option<Vec<u8>>) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        if self.readonly { return Err(HypercoreError::NotWritable); }
        let key = key.into();
        let changed = self.state.lock().await.set_user_data(key.clone(), value.clone()).await?;
        if self.kind == SessionKind::Atomic
            && let Some(branch) = self.branch.as_ref()
        {
            // Record the explicit operation even when it leaves the isolated branch
            // unchanged. Hypercore storage atoms replay writes, not a full metadata
            // snapshot, so a same-value write must still win over a later parent edit.
            branch.pending_user_data.lock().expect("atomic user-data journal poisoned").insert(key, value);
        }
        Ok(changed)
    }

    /// Commit a named or atomic branch into this session's state.
    ///
    /// `length` limits a partial commit. `None` commits the branch's current length.
    /// A non-conflicting already-applied prefix is accepted by authenticated tree hash;
    /// conflicting history returns `Ok(None)` without mutating the destination.
    pub async fn commit(&self, branch: &SharedCore, length: Option<u64>) -> Result<Option<AppendOutcome>, HypercoreError> {
        self.ensure_open()?;
        branch.ensure_open()?;
        if !Arc::ptr_eq(&self.family, &branch.family) {
            return Err(HypercoreError::InvalidOperation { context: "Cannot commit a session from another Hypercore".into() });
        }
        if branch.kind != SessionKind::Named && branch.kind != SessionKind::Atomic {
            return Err(HypercoreError::InvalidOperation { context: "Only named or atomic sessions can be committed".into() });
        }
        if self.readonly { return Err(HypercoreError::NotWritable); }

        let branch_state = branch.branch.as_ref().expect("branch session has branch state");
        if branch.kind == SessionKind::Atomic {
            let key_pair = self.local.key_pair.lock().expect("session key pair poisoned").clone();
            return commit_atomic_state(&self.state, branch_state, key_pair.as_ref(), length).await;
        }

        let mut dst = self.state.lock().await;
        let mut src = branch_state.core.lock().await;
        let target = length.unwrap_or(src.length());
        if target > src.length() {
            return Err(HypercoreError::BadArgument { context: format!("Commit length {target} exceeds branch length {}", src.length()) });
        }

        let base_length = branch_state.base_length();
        if dst.length() > src.length() || dst.length() > target { return Ok(None); }
        if dst.length() > base_length {
            let length = dst.length();
            if dst.tree_hash(length).await? != src.tree_hash(length).await? { return Ok(None); }
        }
        if dst.length() == target {
            branch_state.set_base_length(target)?;
            return Ok(Some(AppendOutcome { length: dst.length(), byte_length: dst.byte_length() }));
        }

        let start = dst.length();
        let mut blocks = Vec::with_capacity((target - start) as usize);
        for index in start..target {
            let Some(block) = src.get(index).await? else { return Ok(None); };
            blocks.push(block);
        }
        let refs: Vec<&[u8]> = blocks.iter().map(Vec::as_slice).collect();
        let key_pair = self.local.key_pair.lock().expect("session key pair poisoned").clone();
        let outcome = dst.append_session(refs, key_pair.as_ref(), false).await?;
        branch_state.set_base_length(target)?;
        Ok(Some(outcome))
    }

    /// Compact the root and every live branch state in this Hypercore family.
    pub async fn compact(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.family.root.lock().await.compact().await?;
        let branches: Vec<Arc<BranchState>> = {
            let mut registry = self.family.branches.lock().expect("branch registry poisoned");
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
        for branch in branches { branch.core.lock().await.compact().await?; }
        Ok(())
    }

    /// Flush this session's persisted state.
    pub async fn flush(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.state.lock().await.flush().await
    }

    /// Destroy the root storage and close every session in this Hypercore family.
    pub async fn purge(&self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let branches: Vec<Arc<BranchState>> = self.family.branches.lock().expect("branch registry poisoned").iter().filter_map(Weak::upgrade).collect();
        for branch in branches { let _ = branch.core.lock().await.close().await; }
        for handle in self.family.handles.lock().expect("session handle registry poisoned").iter() {
            if let Some(local) = handle.upgrade() {
                local.closed.store(true, Ordering::Release);
                local.active.store(false, Ordering::Release);
                let _ = local.close_signal.try_broadcast(());
            }
        }
        self.family.strong_sessions.store(0, Ordering::Release);
        self.family.active_sessions.store(0, Ordering::Release);
        let _ = self.family.shutdown.try_broadcast(());
        self.family.root.lock().await.purge().await
    }

    /// Close this session handle. Shared state remains open while non-weak sessions exist.
    pub async fn close(&self) -> Result<(), HypercoreError> {
        if self.local.closed.swap(true, Ordering::AcqRel) { return Ok(()); }
        let _ = self.local.close_signal.try_broadcast(());
        if self.local.active.swap(false, Ordering::AcqRel) {
            let remaining = self.family.active_sessions.fetch_sub(1, Ordering::AcqRel) - 1;
            self.family.root.lock().await.set_active(remaining != 0);
        }
        self.state.lock().await.flush().await?;
        if !self.weak && self.family.strong_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _ = self.family.shutdown.try_broadcast(());
            self.family.root.lock().await.close().await?;
        }
        Ok(())
    }
}

impl CoreInfo for SharedCore {
    // Replication in Hypercore JS is attached to the underlying Core, even when invoked from a
    // named, atomic, or snapshot session. Keep this trait view rooted; the inherent
    // `SharedCore::info` method remains session-local.
    async fn info(&self) -> Info { self.family.root.lock().await.info() }
    async fn key_pair(&self) -> Option<PartialKeypair> { self.family.root.lock().await.key_pair().cloned() }
}

impl ReplicationMethods for SharedCore {
    async fn verify_and_apply_proof(&self, proof: &Proof) -> Result<bool, ReplicationMethodsError> {
        Ok(self.family.root.lock().await.verify_and_apply_proof(proof).await?)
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
        Ok(self.family.root.lock().await.create_proof(block, hash, seek, upgrade).await?)
    }
    async fn event_subscribe(&self) -> Receiver<Event> { self.family.root.lock().await.event_subscribe() }
}

impl CoreMethods for SharedCore {
    async fn has(&self, index: u64) -> bool { SharedCore::has(self, index).await.unwrap_or(false) }
    async fn get(&self, index: u64) -> Result<Option<Vec<u8>>, CoreMethodsError> {
        Ok(SharedCore::get(self, index).await?)
    }
    async fn append(&self, data: &[u8]) -> Result<AppendOutcome, CoreMethodsError> {
        Ok(SharedCore::append(self, data).await?)
    }
    async fn append_batch<A: AsRef<[u8]> + Sync, B: AsRef<[A]> + Send>(&self, batch: B) -> Result<AppendOutcome, CoreMethodsError> {
        Ok(SharedCore::append_batch(self, batch).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HypercoreBuilder, Storage, crypto::generate_signing_key};

    async fn core_with(values: &[&[u8]]) -> Hypercore {
        let mut core = HypercoreBuilder::new(Storage::new_memory().await.unwrap()).build().await.unwrap();
        core.append_batch(values).await.unwrap();
        core
    }

    #[async_std::test]
    async fn replication_trait_on_named_session_targets_default_core() {
        let core = SharedCore::from(core_with(&[b"root"]).await);
        let named = core.session(SessionOptions { name: Some("branch".into()), ..SessionOptions::default() }).await.unwrap();
        named.append(b"branch").await.unwrap();

        assert_eq!(named.info().await.unwrap().length, 2);
        assert_eq!(CoreInfo::info(&named).await.length, 1);

        let proof = ReplicationMethods::create_proof(
            &named,
            Some(RequestBlock { index: 0, nodes: 0 }),
            None,
            None,
            None,
        ).await.unwrap().expect("root block proof");
        assert_eq!(proof.fork, 0);
        assert_eq!(proof.block.as_ref().and_then(|block| block.value.as_deref()), Some(b"root".as_slice()));
        assert_eq!(named.get(1).await.unwrap(), Some(b"branch".to_vec()));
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
    async fn snapshot_is_isolated_and_readonly() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let snapshot = core.snapshot().await.unwrap();
        core.append(b"c").await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 2);
        assert_eq!(snapshot.get(1).await.unwrap(), Some(b"b".to_vec()));
        assert!(matches!(snapshot.append(b"x").await, Err(HypercoreError::NotWritable)));
    }

    #[async_std::test]
    async fn snapshot_signed_length_tracks_low_water_mark_after_source_truncate() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let snapshot = core.snapshot().await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 3);
        assert_eq!(snapshot.signed_length().await.unwrap(), 3);

        core.truncate(2, None).await.unwrap();
        assert_eq!(snapshot.length().await.unwrap(), 3);
        assert_eq!(snapshot.signed_length().await.unwrap(), 2);
        assert_eq!(snapshot.get(2).await.unwrap(), Some(b"c".to_vec()));

        core.append(b"replacement").await.unwrap();
        assert_eq!(snapshot.signed_length().await.unwrap(), 2);
        assert_eq!(snapshot.get(2).await.unwrap(), Some(b"c".to_vec()));
    }

    #[async_std::test]
    async fn sparse_snapshot_can_read_later_parent_block_until_source_truncates() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let mut writer = core.family.root.lock().await.branch_copy(None).await.unwrap();
        core.family.root.lock().await.clear(1, 2).await.unwrap();
        assert!(!core.has(1).await.unwrap());

        let snapshot = core.snapshot().await.unwrap();
        assert!(!snapshot.has(1).await.unwrap());
        assert_eq!(
            snapshot.get_with_options(1, ReadOptions { wait: Some(false), timeout_ms: None }).await.unwrap(),
            None
        );

        let nodes = core.family.root.lock().await.missing_nodes(1).await.unwrap();
        let proof = writer.create_proof(
            Some(RequestBlock { index: 1, nodes }),
            None,
            None,
            None,
        ).await.unwrap().expect("block proof");
        assert!(core.family.root.lock().await.verify_and_apply_proof(&proof).await.unwrap());
        assert_eq!(
            snapshot.get_with_options(1, ReadOptions { wait: Some(false), timeout_ms: None }).await.unwrap(),
            Some(b"b".to_vec())
        );

        core.truncate(1, None).await.unwrap();
        let error = snapshot
            .get_with_options(1, ReadOptions { wait: Some(false), timeout_ms: None })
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
        writer.append_batch([b"a".as_slice(), b"b".as_slice(), b"c".as_slice()]).await.unwrap();

        let receiver_core = writer.branch_copy(None).await.unwrap();
        let receiver = SharedCore::from(receiver_core);
        receiver.family.root.lock().await.clear(0, 3).await.unwrap();
        let sparse = receiver.snapshot().await.unwrap();

        let nodes = receiver.family.root.lock().await.missing_nodes(1).await.unwrap();
        let old_block = writer
            .create_proof(Some(RequestBlock { index: 1, nodes }), None, None, None)
            .await
            .unwrap()
            .expect("old block proof");
        assert!(receiver.family.root.lock().await.verify_and_apply_proof(&old_block).await.unwrap());
        assert_eq!(
            sparse.get_with_options(1, ReadOptions { wait: Some(false), timeout_ms: None }).await.unwrap(),
            Some(b"b".to_vec())
        );

        // A second snapshot captures block 1 locally. Hypercore JS preserves such
        // already-present snapshot data across a remote reorg, while sparse
        // fallback data becomes unavailable beyond the common ancestor.
        let frozen = receiver.snapshot().await.unwrap();
        assert_eq!(frozen.get(1).await.unwrap(), Some(b"b".to_vec()));

        writer.truncate(1).await.unwrap();
        writer.append_batch([b"B".as_slice(), b"C".as_slice()]).await.unwrap();
        let initial = writer
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade { start: 0, length: writer.length() }),
                true,
            )
            .await
            .unwrap()
            .expect("reorg upgrade proof");

        let mut reorg = receiver.family.root.lock().await.verify_reorg(&initial).await.unwrap();
        while let Some(want) = reorg.want {
            let proof = writer
                .create_proof(
                    None,
                    Some(RequestBlock { index: 2 * want.start, nodes: want.nodes }),
                    None,
                    None,
                )
                .await
                .unwrap()
                .expect("reorg hash proof");
            assert!(receiver.family.root.lock().await.update_reorg(&mut reorg, &proof).await.unwrap());
        }
        assert_eq!(reorg.changeset.ancestors, 1);
        assert!(receiver.family.root.lock().await.apply_reorg(reorg).await.unwrap());

        assert_eq!(sparse.length().await.unwrap(), 3);
        assert_eq!(sparse.signed_length().await.unwrap(), 1);
        assert!(matches!(
            sparse.get_with_options(1, ReadOptions { wait: Some(false), timeout_ms: None }).await,
            Err(HypercoreError::SnapshotNotAvailable { .. })
        ));
        assert_eq!(frozen.length().await.unwrap(), 3);
        assert_eq!(frozen.signed_length().await.unwrap(), 1);
        assert_eq!(frozen.get(1).await.unwrap(), Some(b"b".to_vec()));
    }

    #[async_std::test]
    async fn named_branch_isolated_until_commit() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let branch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await.unwrap();
        branch.append(b"c").await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(branch.length().await.unwrap(), 3);
        assert!(core.commit(&branch, None).await.unwrap().is_some());
        assert_eq!(core.get(2).await.unwrap(), Some(b"c".to_vec()));
    }

    #[async_std::test]
    async fn conflicting_branch_does_not_commit() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let branch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await.unwrap();
        core.append(b"parent").await.unwrap();
        branch.append(b"branch").await.unwrap();
        assert!(core.commit(&branch, None).await.unwrap().is_none());
        assert_eq!(core.get(1).await.unwrap(), Some(b"parent".to_vec()));
    }

    #[async_std::test]
    async fn commit_accepts_identical_background_extension_without_reading_overlap() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let branch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await.unwrap();
        core.append_batch([b"b".as_slice(), b"c"]).await.unwrap();
        branch.append_batch([b"b".as_slice(), b"c"]).await.unwrap();
        assert!(core.commit(&branch, None).await.unwrap().is_some());
        assert_eq!(core.length().await.unwrap(), 3);
    }

    #[async_std::test]
    async fn partial_commit_advances_branch_base() {
        let core = SharedCore::from(core_with(&[]).await);
        let branch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await.unwrap();
        branch.append_batch([b"a".as_slice(), b"b", b"c", b"d"]).await.unwrap();
        core.commit(&branch, Some(2)).await.unwrap().expect("first partial commit");
        assert_eq!(branch.signed_length().await.unwrap(), 2);
        core.commit(&branch, Some(4)).await.unwrap().expect("second partial commit");
        assert_eq!(branch.signed_length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"d".to_vec()));
    }

    #[async_std::test]
    async fn truncating_below_branch_base_invalidates_commit() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let branch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await.unwrap();
        branch.truncate(2, None).await.unwrap();
        assert_eq!(branch.signed_length().await.unwrap(), 2);
        assert!(core.commit(&branch, None).await.unwrap().is_none());
    }

    #[async_std::test]
    async fn named_batch_truncate_above_dependency_commits_like_js() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c"]).await);
        let batch = core.session(SessionOptions { name: Some("batch-truncate".into()), ..SessionOptions::default() }).await.unwrap();
        batch.append_batch([b"de".as_slice(), b"fg"]).await.unwrap();
        batch.truncate(4, Some(0)).await.unwrap();
        assert_eq!(batch.get(3).await.unwrap(), Some(b"de".to_vec()));
        assert_eq!(batch.get_with_options(4, ReadOptions { wait: Some(false), timeout_ms: None }).await.unwrap(), None);
        core.commit(&batch, None).await.unwrap().expect("compatible truncated batch commits");
        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"de".to_vec()));
    }

    #[async_std::test]
    async fn named_checkout_batch_rejects_conflict_then_accepts_matching_tail() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c", b"d"]).await);
        let batch = core.session(SessionOptions {
            name: Some("checkout-batch".into()),
            checkout: Some(2),
            ..SessionOptions::default()
        }).await.unwrap();
        assert_eq!(batch.length().await.unwrap(), 2);
        batch.append_batch([b"c".as_slice(), b"z"]).await.unwrap();
        assert!(core.commit(&batch, None).await.unwrap().is_none());

        batch.truncate(3, Some(0)).await.unwrap();
        batch.append(b"d").await.unwrap();
        core.commit(&batch, None).await.unwrap().expect("matching checkout batch commits");
        assert_eq!(core.length().await.unwrap(), 4);
        assert_eq!(core.get(3).await.unwrap(), Some(b"d".to_vec()));
    }

    #[async_std::test]
    async fn simultaneous_named_batches_match_js_conflict_rules() {
        let core = SharedCore::from(core_with(&[]).await);
        let a = core.session(SessionOptions { name: Some("batch-a".into()), ..SessionOptions::default() }).await.unwrap();
        let b = core.session(SessionOptions { name: Some("batch-b".into()), ..SessionOptions::default() }).await.unwrap();
        let c = core.session(SessionOptions { name: Some("batch-c".into()), ..SessionOptions::default() }).await.unwrap();
        a.append(b"a").await.unwrap();
        b.append_batch([b"a".as_slice(), b"c"]).await.unwrap();
        c.append(b"c").await.unwrap();
        core.commit(&a, None).await.unwrap().expect("first batch");
        core.commit(&b, None).await.unwrap().expect("compatible extension");
        assert!(core.commit(&c, None).await.unwrap().is_none());
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(0).await.unwrap(), Some(b"a".to_vec()));
        assert_eq!(core.get(1).await.unwrap(), Some(b"c".to_vec()));
    }

    #[async_std::test]
    async fn named_batch_partial_commits_leave_branch_tail_visible() {
        let core = SharedCore::from(core_with(&[]).await);
        let batch = core.session(SessionOptions { name: Some("partial-batch".into()), ..SessionOptions::default() }).await.unwrap();
        batch.append_batch([b"a".as_slice(), b"b", b"c", b"d"]).await.unwrap();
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
    async fn encrypted_named_batch_commits_same_tree_and_plaintext() {
        let key = [7u8; 32];
        let mut root = HypercoreBuilder::new(Storage::new_memory().await.unwrap()).encryption_key(key).build().await.unwrap();
        root.append_batch([b"a".as_slice(), b"b"]).await.unwrap();
        let core = SharedCore::from(root);
        let batch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await.unwrap();
        batch.append_batch([b"c".as_slice(), b"d", b"e"]).await.unwrap();
        let branch_hash = batch.state.lock().await.tree_hash(5).await.unwrap();
        assert!(core.commit(&batch, None).await.unwrap().is_some());
        assert_eq!(core.length().await.unwrap(), 5);
        assert_eq!(core.get(4).await.unwrap().as_deref(), Some(b"e".as_slice()));
        assert_eq!(core.state.lock().await.tree_hash(5).await.unwrap(), branch_hash);
    }

    #[async_std::test]
    async fn atomic_checkout_commit_overwrites_parent_tail_like_atom_flush() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atomic = core.session(SessionOptions { atomic: true, checkout: Some(1), ..SessionOptions::default() }).await.unwrap();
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
    async fn shared_atom_flushes_and_can_be_reused() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();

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
    async fn shared_atom_flushes_multiple_cores() {
        let first = SharedCore::from(core_with(&[]).await);
        let second = SharedCore::from(core_with(&[]).await);
        let atom = SharedAtom::new();
        let a = first.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();
        let b = second.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();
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

    #[async_std::test]
    async fn shared_atom_flushes_checkout_and_user_data() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        core.set_user_data("hello", Some(b"world".to_vec())).await.unwrap();
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions {
            atom: Some(atom.clone()),
            checkout: Some(1),
            ..SessionOptions::default()
        }).await.unwrap();
        atomic.append(b"edits!").await.unwrap();
        atomic.set_user_data("hello", Some(b"done".to_vec())).await.unwrap();
        atomic.set_user_data("extra", Some(b"value".to_vec())).await.unwrap();

        assert_eq!(core.get(1).await.unwrap(), Some(b"world".to_vec()));
        assert_eq!(core.user_data("hello").await.unwrap(), Some(b"world".to_vec()));
        atom.flush().await.unwrap();
        assert_eq!(core.get(1).await.unwrap(), Some(b"edits!".to_vec()));
        assert_eq!(core.user_data("hello").await.unwrap(), Some(b"done".to_vec()));
        assert_eq!(core.user_data("extra").await.unwrap(), Some(b"value".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_truncate_isolated_until_flush() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();

        atomic.truncate(1, None).await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.byte_length().await.unwrap(), 10);
        assert_eq!(atomic.length().await.unwrap(), 1);
        assert_eq!(atomic.byte_length().await.unwrap(), 5);
        assert_eq!(atomic.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(atomic.get_with_options(1, ReadOptions { wait: Some(false), timeout_ms: None }).await.unwrap(), None);

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 1);
        assert_eq!(core.byte_length().await.unwrap(), 5);
        assert_eq!(core.get(0).await.unwrap(), Some(b"hello".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_overwrites_parent_tail_appended_after_atom_creation() {
        let core = SharedCore::from(core_with(&[b"block 1"]).await);
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();

        core.append(b"block 2").await.unwrap();
        atomic.append(b"atom block 2").await.unwrap();
        assert_eq!(core.get(1).await.unwrap(), Some(b"block 2".to_vec()));
        assert_eq!(atomic.get(1).await.unwrap(), Some(b"atom block 2".to_vec()));

        atom.flush().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(1).await.unwrap(), Some(b"atom block 2".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_flush_restores_tree_after_parent_truncates_below_base() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();
        atomic.append(b"x").await.unwrap();

        core.truncate(0, None).await.unwrap();
        assert_eq!(core.length().await.unwrap(), 0);
        atom.flush().await.unwrap();

        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
        assert_eq!(core.get(1).await.unwrap().as_deref(), Some(b"x".as_slice()));
    }

    #[async_std::test]
    async fn shared_atom_flush_preserves_parent_prefix_but_restores_atom_fork() {
        let core = SharedCore::from(core_with(&[b"a", b"b"]).await);
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();
        atomic.append(b"c").await.unwrap();
        assert!(!atomic.has(2).await.unwrap());
        assert_eq!(atomic.get(2).await.unwrap().as_deref(), Some(b"c".as_slice()));

        core.truncate(1, None).await.unwrap();
        core.append(b"Q").await.unwrap();
        assert_eq!(core.info().await.unwrap().fork, 1);
        // Storage atoms read untouched dependency blocks through the live parent.
        assert_eq!(atomic.get(1).await.unwrap().as_deref(), Some(b"Q".as_slice()));

        atom.flush().await.unwrap();
        assert_eq!(core.info().await.unwrap().fork, 0);
        assert_eq!(core.length().await.unwrap(), 3);
        assert_eq!(core.get(0).await.unwrap().as_deref(), Some(b"a".as_slice()));
        assert_eq!(core.get(1).await.unwrap().as_deref(), Some(b"Q".as_slice()));
        assert_eq!(core.get(2).await.unwrap().as_deref(), Some(b"c".as_slice()));
        // Reusable atom view is refreshed to the state it just published.
        assert_eq!(atomic.get(1).await.unwrap().as_deref(), Some(b"Q".as_slice()));
        assert_eq!(atomic.info().await.unwrap().fork, 0);
    }

    #[async_std::test]
    async fn shared_atom_user_data_delete_isolated_until_flush() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("hello", Some(b"world".to_vec())).await.unwrap();
        core.set_user_data("keep", Some(b"parent".to_vec())).await.unwrap();
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();

        atomic.set_user_data("hello", None).await.unwrap();
        assert_eq!(atomic.user_data("hello").await.unwrap(), None);
        assert_eq!(core.user_data("hello").await.unwrap(), Some(b"world".to_vec()));

        atom.flush().await.unwrap();
        assert_eq!(core.user_data("hello").await.unwrap(), None);
        assert_eq!(core.user_data("keep").await.unwrap(), Some(b"parent".to_vec()));
    }

    #[async_std::test]
    async fn closing_unflushed_atom_session_leaves_parent_unchanged() {
        let core = SharedCore::from(core_with(&[b"hello", b"world"]).await);
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom), ..SessionOptions::default() }).await.unwrap();
        atomic.append(b"edits!").await.unwrap();
        atomic.close().await.unwrap();
        assert_eq!(core.length().await.unwrap(), 2);
        assert_eq!(core.get(1).await.unwrap(), Some(b"world".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_user_data_merges_only_touched_keys() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("a", Some(b"orig".to_vec())).await.unwrap();
        core.set_user_data("b", Some(b"orig".to_vec())).await.unwrap();

        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();
        atomic.set_user_data("a", Some(b"atom".to_vec())).await.unwrap();
        core.set_user_data("b", Some(b"parent2".to_vec())).await.unwrap();
        core.set_user_data("c", Some(b"parent3".to_vec())).await.unwrap();

        atom.flush().await.unwrap();
        assert_eq!(core.user_data("a").await.unwrap(), Some(b"atom".to_vec()));
        assert_eq!(core.user_data("b").await.unwrap(), Some(b"parent2".to_vec()));
        assert_eq!(core.user_data("c").await.unwrap(), Some(b"parent3".to_vec()));
    }

    #[async_std::test]
    async fn shared_atom_explicit_same_value_user_data_write_still_wins() {
        let core = SharedCore::from(core_with(&[]).await);
        core.set_user_data("a", Some(b"orig".to_vec())).await.unwrap();
        let atom = SharedAtom::new();
        let atomic = core.session(SessionOptions { atom: Some(atom.clone()), ..SessionOptions::default() }).await.unwrap();
        assert!(!atomic.set_user_data("a", Some(b"orig".to_vec())).await.unwrap());
        core.set_user_data("a", Some(b"parent".to_vec())).await.unwrap();
        atom.flush().await.unwrap();
        assert_eq!(core.user_data("a").await.unwrap(), Some(b"orig".to_vec()));
    }

    #[async_std::test]
    async fn writable_session_can_supply_keypair() {
        let signing = generate_signing_key();
        let pair = PartialKeypair { public: signing.verifying_key(), secret: Some(signing) };
        let writer = HypercoreBuilder::new(Storage::new_memory().await.unwrap()).key_pair(pair.clone()).build().await.unwrap();
        let key = *writer.key();
        let manifest = writer.manifest().expect("writer manifest").clone();
        let reader = HypercoreBuilder::new(Storage::new_memory().await.unwrap()).key(key).manifest(manifest).build().await.unwrap();
        let reader = SharedCore::from(reader);
        let session = reader.session(SessionOptions { key_pair: Some(pair), writable: Some(true), ..SessionOptions::default() }).await.unwrap();
        session.append(b"hello").await.unwrap();
        assert_eq!(reader.length().await.unwrap(), 1);
    }

    #[async_std::test]
    async fn checkout_requires_branch() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let discovery_id = crate::encode_id(&core.state.lock().await.discovery_key());
        let error = core.session(SessionOptions { checkout: Some(0), ..SessionOptions::default() }).await.expect_err("checkout without atom/name");
        assert!(error.to_string().contains("Checkouts are only supported on atoms or named sessions"));
        assert!(error.to_string().contains(&discovery_id));
    }

    #[async_std::test]
    async fn purge_closes_every_session() {
        let core = SharedCore::from(core_with(&[b"a"]).await);
        let other = core.session(SessionOptions::default()).await.unwrap();
        let weak = core.session(SessionOptions { weak: Some(true), ..SessionOptions::default() }).await.unwrap();
        core.purge().await.unwrap();
        assert!(core.closed());
        assert!(other.closed());
        assert!(weak.closed());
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
        assert!(matches!(snapshot.clear(0, 1).await, Err(HypercoreError::InvalidOperation { .. })));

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
        assert!(matches!(core.start_marking().await, Err(HypercoreError::InvalidOperation { .. })));
        core.sweep().await.unwrap();
        assert!(!core.marking());
        assert!(!core.has(0).await.unwrap());
        assert!(!core.has(1).await.unwrap());
    }

    #[async_std::test]
    async fn explicit_mark_range_keeps_half_open_interval() {
        let core = SharedCore::from(core_with(&[b"0", b"1", b"2", b"3", b"4", b"5", b"6", b"7", b"8", b"9"]).await);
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
        let named = core.session(SessionOptions { name: Some("named".into()), ..SessionOptions::default() }).await.unwrap();
        let atomic = core.session(SessionOptions { atomic: true, ..SessionOptions::default() }).await.unwrap();
        assert!(matches!(named.start_marking().await, Err(HypercoreError::InvalidOperation { .. })));
        assert!(matches!(atomic.start_marking().await, Err(HypercoreError::InvalidOperation { .. })));
    }

    #[async_std::test]
    async fn snapshot_marks_parent_but_cannot_sweep() {
        let core = SharedCore::from(core_with(&[b"a", b"b", b"c", b"d"]).await);
        let snapshot = core.snapshot().await.unwrap();
        snapshot.start_marking().await.unwrap();
        snapshot.get(1).await.unwrap();
        snapshot.get(3).await.unwrap();
        assert!(matches!(snapshot.sweep().await, Err(HypercoreError::InvalidOperation { .. })));
        core.sweep().await.unwrap();
        assert!(!core.has(0).await.unwrap());
        assert!(core.has(1).await.unwrap());
        assert!(!core.has(2).await.unwrap());
        assert!(core.has(3).await.unwrap());
    }

    #[async_std::test]
    async fn weak_sessions_default_inactive_and_activity_is_counted() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(core.active());
        let weak = core.session(SessionOptions { weak: Some(true), ..SessionOptions::default() }).await.unwrap();
        assert!(!weak.active());
        weak.set_active(true).await.unwrap();
        assert!(weak.active());
        core.set_active(false).await.unwrap();
        assert!(weak.active());
        weak.set_active(false).await.unwrap();
        assert!(!weak.active());
    }

    #[async_std::test]
    async fn per_read_wait_override_can_disable_session_wait() {
        let core = SharedCore::from(core_with(&[]).await);
        assert_eq!(core.get_with_options(0, ReadOptions { wait: Some(false), timeout_ms: None }).await.unwrap(), None);
    }

    #[async_std::test]
    async fn writable_update_is_skipped_without_force() {
        let core = SharedCore::from(core_with(&[]).await);
        assert!(!core.update(UpdateOptions { force: false, wait: Some(true), timeout_ms: Some(1) }).await.unwrap());
    }

    #[async_std::test]
    async fn missing_get_respects_timeout() {
        let core = SharedCore::from(core_with(&[]).await);
        let timed = core.session(SessionOptions { timeout_ms: Some(10), ..SessionOptions::default() }).await.unwrap();
        assert!(matches!(timed.get(0).await, Err(HypercoreError::RequestTimeout)));
    }

    #[async_std::test]
    async fn close_wakes_waiting_get() {
        let core = SharedCore::from(core_with(&[]).await);
        let waiting = core.clone();
        let task = async_std::task::spawn(async move { waiting.get(0).await });
        async_std::task::yield_now().await;
        core.close().await.unwrap();
        assert!(matches!(task.await, Err(HypercoreError::SessionClosed { .. })));
    }

    #[async_std::test]
    async fn purge_wakes_waiters_in_other_sessions() {
        let core = SharedCore::from(core_with(&[]).await);
        let other = core.session(SessionOptions::default()).await.unwrap();
        let task = async_std::task::spawn(async move { other.get(0).await });
        async_std::task::yield_now().await;
        core.purge().await.unwrap();
        assert!(matches!(task.await, Err(HypercoreError::SessionClosed { .. })));
    }
}
