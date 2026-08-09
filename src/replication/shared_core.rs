//! Shared Hypercore sessions with Hypercore 11-style branch, snapshot, and commit semantics.

use crate::messages::{Proof, RequestBlock, RequestSeek, RequestUpgrade};
use crate::{
    AppendOutcome, Hypercore, HypercoreError, Info, PartialKeypair,
};
use async_broadcast::{Receiver, Sender, broadcast};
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
    /// Create an isolated atomic branch.
    pub atomic: bool,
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
}

#[derive(Debug)]
struct SessionFamily {
    root: Arc<Mutex<Hypercore>>,
    named: StdMutex<HashMap<String, Arc<BranchState>>>,
    branches: StdMutex<Vec<Weak<BranchState>>>,
    handles: StdMutex<Vec<Weak<SessionLocal>>>,
    shutdown: Sender<()>,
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
        let state = Arc::new(Mutex::new(core));
        let (mut close_signal, _) = broadcast(1);
        close_signal.set_await_active(false);
        let local = Arc::new(SessionLocal {
            key_pair: StdMutex::new(key_pair),
            active: AtomicBool::new(active),
            marking: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_signal,
        });
        let (mut shutdown, _) = broadcast(1);
        shutdown.set_await_active(false);
        let family = Arc::new(SessionFamily {
            root: state.clone(),
            named: StdMutex::new(HashMap::new()),
            branches: StdMutex::new(Vec::new()),
            handles: StdMutex::new(vec![Arc::downgrade(&local)]),
            shutdown,
            strong_sessions: AtomicUsize::new(1),
            active_sessions: AtomicUsize::new(usize::from(active)),
            finding_peers: AtomicUsize::new(0),
        });
        Self {
            state,
            family,
            kind: SessionKind::Default,
            branch: None,
            readonly,
            wait,
            timeout_ms,
            weak: false,
            local,
        }
    }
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

    /// Create a child session.
    pub async fn session(&self, options: SessionOptions) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        if options.checkout.is_some() && options.name.is_none() && !options.atomic {
            return Err(HypercoreError::InvalidOperation {
                context: "Checkouts are only supported on atoms or named sessions".into(),
            });
        }

        let weak = options.weak.unwrap_or(self.weak);
        let readonly = options.writable.map_or(self.readonly, |writable| !writable);
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let active = options.active.unwrap_or(!weak);
        let key_pair = options.key_pair.or_else(|| self.local.key_pair.lock().expect("session key pair poisoned").clone());
        let marking = self.local.marking.load(Ordering::Acquire);

        let (state, kind, branch) = if options.snapshot {
            let snapshot = self.state.lock().await.snapshot().await?;
            (Arc::new(Mutex::new(snapshot)), SessionKind::Snapshot, None)
        } else if let Some(name) = options.name.as_deref() {
            let branch = self.named_branch(name, options.overwrite).await?;
            (branch.core.clone(), SessionKind::Named, Some(branch))
        } else if options.atomic {
            let mut parent = self.state.lock().await;
            let base_length = parent.length();
            let branch = Arc::new(BranchState {
                core: Arc::new(Mutex::new(parent.branch_copy(None).await?)),
                base_length: AtomicU64::new(base_length),
                #[cfg(not(target_arch = "wasm32"))]
                metadata_path: None,
            });
            self.family.branches.lock().expect("branch registry poisoned").push(Arc::downgrade(&branch));
            (branch.core.clone(), SessionKind::Atomic, Some(branch))
        } else {
            (self.state.clone(), SessionKind::Default, None)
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
        let (mut close_signal, _) = broadcast(1);
        close_signal.set_await_active(false);
        let local = Arc::new(SessionLocal {
            key_pair: StdMutex::new(key_pair),
            active: AtomicBool::new(active),
            marking: AtomicBool::new(marking),
            closed: AtomicBool::new(false),
            close_signal,
        });
        self.family.handles.lock().expect("session handle registry poisoned").push(Arc::downgrade(&local));
        Ok(Self {
            state,
            family: self.family.clone(),
            kind,
            branch,
            readonly: readonly || kind == SessionKind::Snapshot,
            wait,
            timeout_ms,
            weak,
            local,
        })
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
        Ok(self.state.lock().await.has(index))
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
        let mut events = self.state.lock().await.event_subscribe();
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
            if let Some(value) = self.state.lock().await.get(index).await? { return Ok(Some(value)); }
            if !wait { return Ok(None); }
            self.wait_for_replication(&mut events, &mut closed, &mut shutdown, deadline).await?;
        }
    }

    /// Read a raw authenticated block without decryption, using per-call wait policy.
    pub async fn get_raw_with_options(&self, index: u64, options: ReadOptions) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        let wait = options.wait.unwrap_or(self.wait);
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let mut events = self.state.lock().await.event_subscribe();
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
            if let Some(value) = self.state.lock().await.get_raw(index).await? { return Ok(Some(value)); }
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
        self.state.lock().await.set_user_data(key, value).await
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
    async fn info(&self) -> Info { self.state.lock().await.info() }
    async fn key_pair(&self) -> Option<PartialKeypair> { self.local.key_pair.lock().expect("session key pair poisoned").clone() }
}

impl ReplicationMethods for SharedCore {
    async fn verify_and_apply_proof(&self, proof: &Proof) -> Result<bool, ReplicationMethodsError> {
        Ok(self.state.lock().await.verify_and_apply_proof(proof).await?)
    }
    async fn missing_nodes(&self, index: u64) -> Result<u64, ReplicationMethodsError> {
        Ok(self.state.lock().await.missing_nodes(index).await?)
    }
    async fn create_proof(
        &self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
    ) -> Result<Option<Proof>, ReplicationMethodsError> {
        Ok(self.state.lock().await.create_proof(block, hash, seek, upgrade).await?)
    }
    async fn event_subscribe(&self) -> Receiver<Event> { self.state.lock().await.event_subscribe() }
}

impl CoreMethods for SharedCore {
    async fn has(&self, index: u64) -> bool { SharedCore::has(self, index).await.unwrap_or(false) }
    async fn get(&self, index: u64) -> Result<Option<Vec<u8>>, CoreMethodsError> {
        Ok(SharedCore::get(self, index).await?)
    }
    async fn append(&self, data: &[u8]) -> Result<AppendOutcome, CoreMethodsError> {
        Ok(SharedCore::append(self, data).await?)
    }
    async fn append_batch<A: AsRef<[u8]>, B: AsRef<[A]> + Send>(&self, batch: B) -> Result<AppendOutcome, CoreMethodsError> {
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
        assert!(core.session(SessionOptions { checkout: Some(0), ..SessionOptions::default() }).await.is_err());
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
