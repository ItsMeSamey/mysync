//! Private Unix candidate: complete runtime socket publication and resolver coverage.
//!
//! The default policy performs no protection. Activating coverage is additive;
//! existing public APIs and socket types retain their signatures. Protection is
//! an ordinary, explicitly supplied backend operation, never inferred from an
//! IP address or a configured endpoint list. This module contains no helper,
//! privilege, route or platform-consent implementation.
//!
//! Public API roles follow VISIBILITY_POLICY: policy is Config (non-exhaustive,
//! constructor); result enums are non-exhaustive; coverage lease is an opaque
//! Handle. Traits intentionally allow the downstream ordinary helper backend.
//! All manager, admission and operation machinery remains crate-private.

use std::{
    collections::BTreeMap,
    future::Future,
    io,
    net::{SocketAddr, ToSocketAddrs},
    os::fd::{AsFd, OwnedFd},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex as AsyncMutex, OwnedRwLockReadGuard, RwLock, watch},
    task::JoinHandle,
};

type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Backend for ordinary OS socket protection. The owned duplicate refers to
/// the SAME kernel socket; protecting an unrelated replacement cannot satisfy
/// this contract. Future and partial mutation ownership survive caller cancel.
pub trait UnderlayProtector: Send + Sync {
    fn protect(&self, socket: OwnedFd, epoch: u64) -> Work<'static, UnderlayProtectionResult>;
}

/// Exact backend mutation owner. Release must compare current identity/mark,
/// never overwrite a foreign replacement, and retain ownership on false/error.
/// The revocation watch MUST signal true (or close) if protection is lost.
/// release MUST be cancellation-safe and idempotent: its owner retains any
/// pending helper request/receipt after the borrowed release future is dropped;
/// retry reconciles the exact operation rather than blindly resubmitting it.
pub trait UnderlayProtection: Send + Sync {
    fn revoked(&self) -> watch::Receiver<bool>;
    fn release(&mut self) -> Work<'_, io::Result<bool>>;

    /// Close a retired socket's protection duplicates WITHOUT restoring its mark.
    /// The manager calls this only after its actual socket Arc has no external
    /// owners and its monitor is joined. The backend must own no independent I/O
    /// reference; uncertain closure retains the owner. This operation is allowed
    /// while VPN routes remain active and is distinct from full route-off release.
    /// Default refusal must never fall back to restoring a live route's mark.
    /// Like release, retirement must be cancellation-safe and idempotent: a
    /// cancelled borrowed future leaves its exact pending helper receipt in self.
    fn retire(&mut self) -> Work<'_, io::Result<bool>> {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "backend does not support close-only retired socket cleanup",
            ))
        })
    }
}

/// Resolver bound to this policy's protected underlay, with no OS fallback.
///
/// prepare certifies its actual independently owned socket/backend coverage and
/// returns its protection lifetime. Methods MUST NOT reenter this runtime or
/// its publication gate: preparing holds exclusive admission and resolution
/// holds shared admission. A resolver must own any independent socket factory
/// and prove its coverage through the same ordinary helper, not assert success
/// merely because current names happen to be IP literals. Cancellation of the
/// API waiter does not cancel the manager-owned resolver future.
pub trait UnderlayResolver: Send + Sync {
    fn prepare(&self, epoch: u64) -> Work<'static, UnderlayProtectionResult>;
    fn resolve(
        &self,
        host: String,
        port: u16,
        epoch: u64,
    ) -> Work<'static, io::Result<Vec<SocketAddr>>>;
}

/// Partial failure keeps the exact mutation owner; errors are diagnostic only.
#[non_exhaustive]
pub enum UnderlayProtectionResult {
    Ready(Box<dyn UnderlayProtection>),
    Failed {
        error: io::Error,
        pending: Option<Box<dyn UnderlayProtection>>,
    },
}

/// Immutable inputs for one runtime coverage epoch. Pointer identity plus epoch
/// prevent substituting a different backend while any protection is retained.
/// Provider/session authorization is enforced by the caller's pinned adapter;
/// an epoch value is an identifier, never an authorization capability.
#[non_exhaustive]
pub struct UnderlayPolicy {
    epoch: u64,
    protector: Arc<dyn UnderlayProtector>,
    resolver: Option<Arc<dyn UnderlayResolver>>,
}

impl UnderlayPolicy {
    pub fn new(
        epoch: u64,
        protector: Arc<dyn UnderlayProtector>,
        resolver: Option<Arc<dyn UnderlayResolver>>,
    ) -> Self {
        Self {
            epoch,
            protector,
            resolver,
        }
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// A failed attempt still returns its cleanup owner. If the attempt future was
/// cancelled before returning, recover_underlay returns that same retained epoch.
#[non_exhaustive]
pub enum UnderlayCoverageAttempt {
    Ready(UnderlayCoverageLease),
    Incomplete {
        lease: UnderlayCoverageLease,
        error: io::Error,
    },
}

/// Opaque runtime-specific coverage. Dropping this handle does NOT remove
/// protection or re-enable unprotected sockets. Explicit release is required.
pub struct UnderlayCoverageLease {
    manager: Arc<UnderlayManager>,
    policy: Arc<PolicyState>,
}

impl UnderlayCoverageLease {
    pub fn epoch(&self) -> u64 {
        self.policy.config.epoch
    }
    pub fn is_ready(&self) -> bool {
        self.policy.ready.load(Ordering::Acquire)
            && !*self.policy.revoked.borrow()
            && !self.policy.released.load(Ordering::Acquire)
    }
    pub fn revoked(&self) -> watch::Receiver<bool> {
        self.policy.revoked.subscribe()
    }

    /// Permanently revoke THIS coverage epoch before asynchronous teardown.
    /// This also prevents an already-pending prepare operation from later
    /// making the epoch ready. It does not remove routes, restore marks, drop
    /// socket owners or substitute for the explicit release receipt. Caller
    /// must still stop forwarding, remove its owned routes, and await release.
    pub fn revoke(&self) {
        let mut lost = self
            .policy
            .permanently_revoked
            .lock()
            .expect("underlay health poisoned");
        *lost = true;
        self.policy.ready.store(false, Ordering::Release);
        self.policy.revoked.send_replace(true);
    }

    /// Caller MUST first stop its VPN forwarding and remove its owned routes.
    /// This API does not install routes and cannot independently prove removal.
    /// True is an explicit release receipt; false/error retains this same epoch
    /// and every unresolved backend owner. A cancelled waiter is recoverable.
    pub fn release(&mut self) -> Work<'_, io::Result<bool>> {
        Box::pin(self.manager.release(&self.policy))
    }
}

pub(crate) struct PublicationGuard {
    _admission: OwnedRwLockReadGuard<()>,
    policy: Option<Arc<PolicyState>>,
}

impl PublicationGuard {
    /// Final synchronous publication point. Caller performs its own closed
    /// check and installs the socket while this policy-health lock is held.
    /// No await, callback into this manager, or backend operation is allowed.
    pub(crate) fn commit<T>(&self, publish: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        if let Some(policy) = &self.policy {
            let lost = policy
                .permanently_revoked
                .lock()
                .expect("underlay health poisoned");
            if *lost || !policy.ready.load(Ordering::Acquire) || *policy.revoked.borrow() {
                return Err(failure(
                    "underlay policy was revoked before socket publication",
                ));
            }
            publish()
        } else {
            publish()
        }
    }
}

#[derive(Default)]
pub(crate) struct UnderlayManager {
    admission: Arc<RwLock<()>>,
    // Also serializes optional synchronous MTU probe creation through drop.
    state: Mutex<State>,
    next_socket: AtomicU64,
    resolutions: Mutex<Vec<Arc<ResolutionJob>>>,
}

#[derive(Default)]
struct State {
    sockets: BTreeMap<u64, Weak<UdpSocket>>,
    policy: Option<Arc<PolicyState>>,
}

struct PolicyState {
    config: Arc<UnderlayPolicy>,
    ready: AtomicBool,
    released: AtomicBool,
    revoked: watch::Sender<bool>,
    // Serialize readiness publication with monitor-reported loss. A lost
    // protection cannot be overwritten by the tail of coverage preparation.
    permanently_revoked: Arc<Mutex<bool>>,
    operations: Mutex<BTreeMap<u64, Arc<ProtectionOperation>>>,
    resolver: Mutex<Option<Arc<ProtectionOperation>>>,
}

struct ProtectionOperation {
    // Retain actual socket through partial/cancelled helper acknowledgement.
    // Resolver operations have their own backend lifetime and use None.
    socket: Option<Arc<UdpSocket>>,
    state: AsyncMutex<ProtectionState>,
    stop_monitor: watch::Sender<bool>,
    monitor: AsyncMutex<Option<JoinHandle<()>>>,
}

enum ProtectionState {
    Applying(Work<'static, UnderlayProtectionResult>),
    Ready {
        owner: Box<dyn UnderlayProtection>,
        monitored: bool,
    },
    Failed {
        error: String,
        owner: Option<Box<dyn UnderlayProtection>>,
    },
    Released,
}

struct ResolutionJob {
    state: AsyncMutex<ResolutionState>,
}

struct ResolutionState {
    task: Option<JoinHandle<io::Result<Vec<SocketAddr>>>>,
    // A cleanup join cannot consume the result from a still-awaiting caller.
    result: Option<Result<Vec<SocketAddr>, (io::ErrorKind, String)>>,
}

fn failure(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

impl PolicyState {
    fn new(config: Arc<UnderlayPolicy>) -> Self {
        let (revoked, _) = watch::channel(true);
        Self {
            config,
            ready: AtomicBool::new(false),
            released: AtomicBool::new(false),
            revoked,
            permanently_revoked: Arc::new(Mutex::new(false)),
            operations: Mutex::new(BTreeMap::new()),
            resolver: Mutex::new(None),
        }
    }
    fn revoke(&self) {
        let _health = self
            .permanently_revoked
            .lock()
            .expect("underlay health poisoned");
        self.ready.store(false, Ordering::Release);
        self.revoked.send_replace(true);
    }
}

impl ProtectionOperation {
    fn new(
        socket: Option<Arc<UdpSocket>>,
        future: Work<'static, UnderlayProtectionResult>,
    ) -> Self {
        let (stop_monitor, _) = watch::channel(false);
        Self {
            socket,
            state: AsyncMutex::new(ProtectionState::Applying(future)),
            stop_monitor,
            monitor: AsyncMutex::new(None),
        }
    }

    async fn drive(state: &mut ProtectionState) {
        // Await by mutable borrow. Cancelling this caller leaves the future,
        // duplicate FD and all partially returned ownership inside the manager.
        if let ProtectionState::Applying(future) = state {
            let result = future.as_mut().await;
            *state = match result {
                UnderlayProtectionResult::Ready(owner) => ProtectionState::Ready {
                    owner,
                    monitored: false,
                },
                UnderlayProtectionResult::Failed { error, pending } => ProtectionState::Failed {
                    error: error.to_string(),
                    owner: pending,
                },
            };
        }
    }

    async fn ensure_ready(&self, policy: &Arc<PolicyState>) -> io::Result<()> {
        let mut state = self.state.lock().await;
        Self::drive(&mut state).await;
        match &mut *state {
            ProtectionState::Ready { owner, monitored } => {
                let mut observed = owner.revoked();
                if *observed.borrow() || observed.has_changed().is_err() {
                    *policy
                        .permanently_revoked
                        .lock()
                        .expect("underlay health poisoned") = true;
                    policy.revoke();
                    return Err(failure("underlay protection is revoked"));
                }
                if !*monitored {
                    let mut stop = self.stop_monitor.subscribe();
                    let revoked = policy.revoked.clone();
                    let permanent = policy.permanently_revoked.clone();
                    // Await storage BEFORE spawn. No await lies between spawn
                    // and installing the owned task handle.
                    let mut monitor_slot = self.monitor.lock().await;
                    let monitor = tokio::spawn(async move {
                        loop {
                            if *observed.borrow() {
                                let mut lost = permanent.lock().expect("underlay health poisoned");
                                *lost = true;
                                revoked.send_replace(true);
                                break;
                            }
                            tokio::select! {
                                changed = observed.changed() => {
                                    if changed.is_err() || *observed.borrow() {
                                        let mut lost = permanent.lock().expect("underlay health poisoned");
                                        *lost = true;
                                        revoked.send_replace(true); break;
                                    }
                                }
                                changed = stop.changed() => {
                                    if changed.is_err() || *stop.borrow() { break; }
                                }
                            }
                        }
                    });
                    *monitor_slot = Some(monitor);
                    *monitored = true;
                }
                Ok(())
            }
            ProtectionState::Failed { error, .. } => Err(failure(error.clone())),
            ProtectionState::Released => Err(failure("underlay protection was released")),
            ProtectionState::Applying(_) => unreachable!("drive awaited retained operation"),
        }
    }

    async fn release(&self) -> io::Result<bool> {
        let mut state = self.state.lock().await;
        Self::drive(&mut state).await;
        self.join_monitor().await?;
        let released = match &mut *state {
            ProtectionState::Ready { owner, .. } => owner.release().await?,
            ProtectionState::Failed {
                owner: Some(owner), ..
            } => owner.release().await?,
            ProtectionState::Failed { owner: None, .. } | ProtectionState::Released => true,
            ProtectionState::Applying(_) => unreachable!("drive awaited retained operation"),
        };
        if released {
            *state = ProtectionState::Released;
        }
        Ok(released)
    }

    async fn join_monitor(&self) -> io::Result<()> {
        self.stop_monitor.send_replace(true);
        let mut monitor = self.monitor.lock().await;
        if let Some(task) = monitor.as_mut() {
            let result = task.await;
            monitor.take();
            result.map_err(|_| failure("underlay revocation monitor did not join"))?;
        }
        Ok(())
    }

    async fn retire_if_unused(&self) -> io::Result<bool> {
        let mut state = self.state.lock().await;
        // Only this operation retains the actual Arc; SocketSender and every
        // send/receive worker own that same Arc and keep its count above one.
        if !self
            .socket
            .as_ref()
            .is_some_and(|socket| Arc::strong_count(socket) == 1)
        {
            return Ok(false);
        }
        match &mut *state {
            ProtectionState::Ready { owner, .. } => {
                // Join monitor BEFORE our own close-only descriptor retirement, so ordinary
                // retirement cannot report a backend loss on the active policy.
                self.join_monitor().await?;
                if !owner.retire().await? {
                    return Err(failure("retired socket protection release remains pending"));
                }
                *state = ProtectionState::Released;
                Ok(true)
            }
            ProtectionState::Released => Ok(true),
            _ => Ok(false), // Never erase an applying/partially changed owner.
        }
    }
}

impl ResolutionJob {
    async fn join(&self) -> io::Result<Vec<SocketAddr>> {
        let mut state = self.state.lock().await;
        if let Some(handle) = state.task.as_mut() {
            let result = handle
                .await
                .unwrap_or_else(|_| Err(failure("owned underlay resolver did not complete")));
            state.task.take();
            state.result = Some(result.map_err(|error| (error.kind(), error.to_string())));
        }
        match state.result.as_ref() {
            Some(Ok(addresses)) => Ok(addresses.clone()),
            Some(Err((kind, message))) => Err(io::Error::new(*kind, message.clone())),
            None => Err(failure("owned resolver completion is unavailable")),
        }
    }
    fn finished(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| state.task.as_ref().is_none_or(JoinHandle::is_finished))
    }
    fn joined(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| state.task.is_none() && state.result.is_some())
    }
}

impl UnderlayManager {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn requires_protection(&self) -> bool {
        self.state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .is_some()
    }

    pub(crate) fn recover(self: &Arc<Self>) -> Option<UnderlayCoverageLease> {
        self.state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .clone()
            .map(|policy| UnderlayCoverageLease {
                manager: self.clone(),
                policy,
            })
    }

    /// Recover only the exact policy object originally submitted by this
    /// caller. Equal numeric epochs or equivalent backend fields do not grant
    /// access to another policy's terminal revoke/release handle.
    pub(crate) fn recover_for(
        self: &Arc<Self>,
        requested: &Arc<UnderlayPolicy>,
    ) -> Option<UnderlayCoverageLease> {
        self.state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .as_ref()
            .filter(|current| Arc::ptr_eq(&current.config, requested))
            .cloned()
            .map(|policy| UnderlayCoverageLease {
                manager: self.clone(),
                policy,
            })
    }

    pub(crate) fn with_unprotected_probe(
        &self,
        probe: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        let state = self.state.lock().expect("underlay state poisoned");
        if state.policy.is_some() {
            return None;
        }
        // The actual synchronous optional socket is created AND dropped while
        // this guard is held. Preparing a policy waits for its real completion.
        probe()
    }

    pub(crate) async fn publish_socket(
        self: &Arc<Self>,
        socket: &Arc<UdpSocket>,
    ) -> io::Result<PublicationGuard> {
        let admission = self.admission.clone().read_owned().await;
        let active = self
            .state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .clone();
        if let Some(policy) = &active {
            self.reap_retired(policy).await?;
        }
        let (id, policy) = {
            let mut state = self.state.lock().expect("underlay state poisoned");
            state.sockets.retain(|_, socket| socket.strong_count() > 0);
            let existing = state.sockets.iter().find_map(|(id, current)| {
                current
                    .upgrade()
                    .filter(|current| Arc::ptr_eq(current, socket))
                    .map(|_| *id)
            });
            let id = existing.unwrap_or_else(|| self.next_socket.fetch_add(1, Ordering::Relaxed));
            state.sockets.insert(id, Arc::downgrade(socket));
            (id, state.policy.clone())
        };
        if let Some(policy) = &policy {
            if !policy.ready.load(Ordering::Acquire) || *policy.revoked.borrow() {
                return Err(failure(
                    "underlay coverage is not ready for socket publication",
                ));
            }
            // Cancellation must revoke coverage until retained work is recovered.
            let mut interrupted = RevokeUnlessFinished {
                policy: policy.clone(),
                finished: false,
            };
            let operation = self.socket_operation(policy, id, socket.clone())?;
            if let Err(error) = operation.ensure_ready(policy).await {
                policy.revoke();
                return Err(error);
            }
            let lost = policy
                .permanently_revoked
                .lock()
                .expect("underlay health poisoned");
            if *lost || !policy.ready.load(Ordering::Acquire) || *policy.revoked.borrow() {
                return Err(failure("underlay policy changed during socket protection"));
            }
            interrupted.finished = true;
        }
        Ok(PublicationGuard {
            _admission: admission,
            policy,
        })
    }

    fn socket_operation(
        &self,
        policy: &Arc<PolicyState>,
        id: u64,
        socket: Arc<UdpSocket>,
    ) -> io::Result<Arc<ProtectionOperation>> {
        let mut operations = policy
            .operations
            .lock()
            .expect("underlay operations poisoned");
        if let Some(operation) = operations.get(&id) {
            return Ok(operation.clone());
        }
        let duplicate = socket.as_fd().try_clone_to_owned()?;
        let future = policy
            .config
            .protector
            .protect(duplicate, policy.config.epoch);
        let operation = Arc::new(ProtectionOperation::new(Some(socket), future));
        operations.insert(id, operation.clone());
        Ok(operation)
    }

    pub(crate) async fn prepare(
        self: &Arc<Self>,
        config: Arc<UnderlayPolicy>,
    ) -> io::Result<UnderlayCoverageAttempt> {
        // Setting policy closes the synchronous probe barrier BEFORE waiting for
        // async publications/default DNS to drain. Cancellation retains policy.
        let policy = {
            let mut state = self.state.lock().expect("underlay state poisoned");
            match &state.policy {
                Some(current) if Arc::ptr_eq(&current.config, &config) => current.clone(),
                Some(_) => return Err(failure("another underlay epoch still owns protection")),
                None => {
                    let policy = Arc::new(PolicyState::new(config));
                    state.policy = Some(policy.clone());
                    policy
                }
            }
        };
        let mut interrupted = RevokeUnlessFinished {
            policy: policy.clone(),
            finished: false,
        };
        let _exclusive = self.admission.write().await;
        if !self
            .state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &policy))
        {
            return Err(failure(
                "underlay epoch was released while preparation waited",
            ));
        }
        policy.revoke();
        let lease = UnderlayCoverageLease {
            manager: self.clone(),
            policy: policy.clone(),
        };
        let result = self.prepare_locked(&policy).await;
        interrupted.finished = true;
        match result {
            Ok(()) => {
                let lost = policy
                    .permanently_revoked
                    .lock()
                    .expect("underlay health poisoned");
                if *lost {
                    return Ok(UnderlayCoverageAttempt::Incomplete {
                        lease,
                        error: failure("underlay protection was lost during preparation"),
                    });
                }
                policy.ready.store(true, Ordering::Release);
                policy.revoked.send_replace(false);
                Ok(UnderlayCoverageAttempt::Ready(lease))
            }
            Err(error) => Ok(UnderlayCoverageAttempt::Incomplete { lease, error }),
        }
    }

    async fn prepare_locked(&self, policy: &Arc<PolicyState>) -> io::Result<()> {
        self.reap_retired(policy).await?;
        let Some(resolver) = &policy.config.resolver else {
            return Err(failure("protected resolver coverage is required"));
        };
        let resolver_operation = {
            let mut operation = policy.resolver.lock().expect("underlay resolver poisoned");
            operation
                .get_or_insert_with(|| {
                    Arc::new(ProtectionOperation::new(
                        None,
                        resolver.prepare(policy.config.epoch),
                    ))
                })
                .clone()
        };
        resolver_operation.ensure_ready(policy).await?;
        let sockets: Vec<_> = {
            let mut state = self.state.lock().expect("underlay state poisoned");
            state.sockets.retain(|_, socket| socket.strong_count() > 0);
            state
                .sockets
                .iter()
                .filter_map(|(id, socket)| socket.upgrade().map(|socket| (*id, socket)))
                .collect()
        };
        for (id, socket) in sockets {
            self.socket_operation(policy, id, socket)?
                .ensure_ready(policy)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn resolve(
        self: &Arc<Self>,
        host: &str,
        port: u16,
    ) -> io::Result<Vec<SocketAddr>> {
        self.reap_resolution_jobs().await;
        let admission = self.admission.clone().read_owned().await;
        let policy = self
            .state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .clone();
        let host = host.to_owned();
        let task = match policy {
            None => spawn_default_lookup(admission, move || {
                (host.as_str(), port)
                    .to_socket_addrs()
                    .map(|addresses| addresses.collect())
            }),
            Some(policy) => {
                if !policy.ready.load(Ordering::Acquire) || *policy.revoked.borrow() {
                    return Err(failure("protected underlay resolver is not ready"));
                }
                let resolver = policy
                    .config
                    .resolver
                    .as_ref()
                    .ok_or_else(|| failure("protected resolver is missing"))?
                    .clone();
                tokio::spawn(async move {
                    let result = resolver.resolve(host, port, policy.config.epoch).await;
                    drop(admission);
                    result
                })
            }
        };
        let job = self.retain_resolution(task);
        job.join().await
    }

    fn retain_resolution(
        &self,
        task: JoinHandle<io::Result<Vec<SocketAddr>>>,
    ) -> Arc<ResolutionJob> {
        let job = Arc::new(ResolutionJob {
            state: AsyncMutex::new(ResolutionState {
                task: Some(task),
                result: None,
            }),
        });
        {
            let mut jobs = self
                .resolutions
                .lock()
                .expect("underlay resolutions poisoned");
            jobs.retain(|job| !job.joined());
            jobs.push(job.clone());
        }
        job
    }

    async fn reap_resolution_jobs(&self) {
        let jobs: Vec<_> = self
            .resolutions
            .lock()
            .expect("underlay resolutions poisoned")
            .iter()
            .filter(|job| job.finished())
            .cloned()
            .collect();
        for job in jobs {
            let _ = job.join().await;
        }
        self.resolutions
            .lock()
            .expect("underlay resolutions poisoned")
            .retain(|job| !job.joined());
    }

    async fn release(&self, policy: &Arc<PolicyState>) -> io::Result<bool> {
        policy.revoke();
        let _exclusive = self.admission.write().await;
        let current = self
            .state
            .lock()
            .expect("underlay state poisoned")
            .policy
            .clone();
        if !current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, policy))
        {
            return if policy.released.load(Ordering::Acquire) {
                Ok(true)
            } else {
                Err(failure(
                    "underlay release owner does not match current epoch",
                ))
            };
        }
        // Exclusive admission means all physical resolver work finished. Join
        // retained handles as an explicit ownership barrier before release.
        let jobs = self
            .resolutions
            .lock()
            .expect("underlay resolutions poisoned")
            .clone();
        for job in jobs {
            let _ = job.join().await;
        }
        let operations: Vec<_> = policy
            .operations
            .lock()
            .expect("underlay operations poisoned")
            .values()
            .cloned()
            .collect();
        let resolver = policy
            .resolver
            .lock()
            .expect("underlay resolver poisoned")
            .clone();
        let mut all_released = true;
        let mut first_error = None;
        for operation in operations.into_iter().chain(resolver) {
            match operation.release().await {
                Ok(released) => all_released &= released,
                Err(error) => {
                    all_released = false;
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if !all_released {
            return match first_error {
                Some(error) => Err(error),
                None => Ok(false),
            };
        }
        policy
            .operations
            .lock()
            .expect("underlay operations poisoned")
            .clear();
        policy
            .resolver
            .lock()
            .expect("underlay resolver poisoned")
            .take();
        policy.released.store(true, Ordering::Release);
        let mut state = self.state.lock().expect("underlay state poisoned");
        if state
            .policy
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, policy))
        {
            state.policy = None;
        }
        Ok(true)
    }

    async fn reap_retired(&self, policy: &Arc<PolicyState>) -> io::Result<()> {
        let operations: Vec<_> = policy
            .operations
            .lock()
            .expect("underlay operations poisoned")
            .iter()
            .map(|(id, operation)| (*id, operation.clone()))
            .collect();
        for (id, operation) in operations {
            match operation.retire_if_unused().await {
                Ok(true) => {
                    let mut owners = policy
                        .operations
                        .lock()
                        .expect("underlay operations poisoned");
                    if owners
                        .get(&id)
                        .is_some_and(|owner| Arc::ptr_eq(owner, &operation))
                    {
                        owners.remove(&id);
                        self.state
                            .lock()
                            .expect("underlay state poisoned")
                            .sockets
                            .remove(&id);
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    *policy
                        .permanently_revoked
                        .lock()
                        .expect("underlay health poisoned") = true;
                    policy.revoke();
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

struct RevokeUnlessFinished {
    policy: Arc<PolicyState>,
    finished: bool,
}

fn spawn_default_lookup(
    admission: OwnedRwLockReadGuard<()>,
    lookup: impl FnOnce() -> io::Result<Vec<SocketAddr>> + Send + 'static,
) -> JoinHandle<io::Result<Vec<SocketAddr>>> {
    tokio::task::spawn_blocking(move || {
        // This is the actual blocking operation's guard, not its caller's
        // waiting future. A cancelled wait cannot release admission early.
        let result = lookup();
        drop(admission);
        result
    })
}
impl Drop for RevokeUnlessFinished {
    fn drop(&mut self) {
        if !self.finished {
            self.policy.revoke();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::AtomicUsize, time::Duration};
    use tokio::{sync::mpsc, time::timeout};

    struct FakeBackend {
        allow_protect: watch::Sender<bool>,
        revoked: watch::Sender<bool>,
        socket_revoked: watch::Sender<bool>,
        allow_release: Arc<AtomicBool>,
        partial_failure: AtomicBool,
        began: mpsc::UnboundedSender<()>,
        protect_calls: Arc<AtomicUsize>,
        released: Arc<AtomicUsize>,
        retired: Arc<AtomicUsize>,
    }
    struct FakeOwner {
        // The mock owns the real duplicate but never modifies its OS mark.
        _duplicate: Option<OwnedFd>,
        revoked: watch::Receiver<bool>,
        allow_release: Arc<AtomicBool>,
        released: Arc<AtomicUsize>,
        retired: Arc<AtomicUsize>,
        done: bool,
    }
    impl UnderlayProtection for FakeOwner {
        fn revoked(&self) -> watch::Receiver<bool> {
            self.revoked.clone()
        }
        fn release(&mut self) -> Work<'_, io::Result<bool>> {
            Box::pin(async move {
                if !self.allow_release.load(Ordering::SeqCst) {
                    return Ok(false);
                }
                if !self.done {
                    self.done = true;
                    self.released.fetch_add(1, Ordering::SeqCst);
                    self._duplicate.take();
                }
                Ok(true)
            })
        }
        fn retire(&mut self) -> Work<'_, io::Result<bool>> {
            Box::pin(async move {
                if !self.allow_release.load(Ordering::SeqCst) {
                    return Ok(false);
                }
                if !self.done {
                    self.done = true;
                    self.retired.fetch_add(1, Ordering::SeqCst);
                    self._duplicate.take();
                }
                Ok(true)
            })
        }
    }
    impl FakeBackend {
        fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<()>) {
            let (allow_protect, _) = watch::channel(true);
            let (revoked, _) = watch::channel(false);
            let (socket_revoked, _) = watch::channel(false);
            let (began, receive) = mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    allow_protect,
                    revoked,
                    socket_revoked,
                    allow_release: Arc::new(AtomicBool::new(true)),
                    partial_failure: AtomicBool::new(false),
                    began,
                    protect_calls: Arc::new(AtomicUsize::new(0)),
                    released: Arc::new(AtomicUsize::new(0)),
                    retired: Arc::new(AtomicUsize::new(0)),
                }),
                receive,
            )
        }
        fn owner(&self, duplicate: Option<OwnedFd>) -> FakeOwner {
            let revoked = if duplicate.is_some() {
                self.socket_revoked.subscribe()
            } else {
                self.revoked.subscribe()
            };
            FakeOwner {
                _duplicate: duplicate,
                revoked,
                allow_release: self.allow_release.clone(),
                released: self.released.clone(),
                retired: self.retired.clone(),
                done: false,
            }
        }
    }
    impl UnderlayProtector for FakeBackend {
        fn protect(&self, socket: OwnedFd, _epoch: u64) -> Work<'static, UnderlayProtectionResult> {
            self.protect_calls.fetch_add(1, Ordering::SeqCst);
            let mut allow = self.allow_protect.subscribe();
            let began = self.began.clone();
            let owner = self.owner(Some(socket));
            let partial = self.partial_failure.load(Ordering::SeqCst);
            Box::pin(async move {
                let _ = began.send(());
                while !*allow.borrow() {
                    if allow.changed().await.is_err() {
                        break;
                    }
                }
                if partial {
                    UnderlayProtectionResult::Failed {
                        error: failure("mock partial mark change"),
                        pending: Some(Box::new(owner)),
                    }
                } else {
                    UnderlayProtectionResult::Ready(Box::new(owner))
                }
            })
        }
    }
    impl UnderlayResolver for FakeBackend {
        fn prepare(&self, _epoch: u64) -> Work<'static, UnderlayProtectionResult> {
            let owner = self.owner(None);
            Box::pin(async move { UnderlayProtectionResult::Ready(Box::new(owner)) })
        }
        fn resolve(
            &self,
            _host: String,
            port: u16,
            _epoch: u64,
        ) -> Work<'static, io::Result<Vec<SocketAddr>>> {
            Box::pin(async move { Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]) })
        }
    }
    fn policy(backend: &Arc<FakeBackend>, epoch: u64) -> Arc<UnderlayPolicy> {
        Arc::new(UnderlayPolicy::new(
            epoch,
            backend.clone(),
            Some(backend.clone()),
        ))
    }
    async fn ready(
        manager: &Arc<UnderlayManager>,
        policy: Arc<UnderlayPolicy>,
    ) -> UnderlayCoverageLease {
        match manager.prepare(policy).await.unwrap() {
            UnderlayCoverageAttempt::Ready(lease) => lease,
            UnderlayCoverageAttempt::Incomplete { error, .. } => {
                panic!("unexpected incomplete mock coverage: {error}")
            }
        }
    }

    #[tokio::test]
    async fn missing_resolver_never_mints_coverage_even_for_literal_lookup() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, _) = FakeBackend::new();
            let policy = Arc::new(UnderlayPolicy::new(1, backend, None));
            let mut lease = match manager.prepare(policy).await.unwrap() {
                UnderlayCoverageAttempt::Incomplete { lease, .. } => lease,
                UnderlayCoverageAttempt::Ready(_) => panic!("no resolver proof"),
            };
            assert!(!lease.is_ready());
            assert!(*lease.revoked().borrow());
            assert!(manager.resolve("127.0.0.1", 43210).await.is_err());
            assert!(manager.requires_protection());
            assert!(lease.release().await.unwrap());
            assert!(!manager.requires_protection());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelled_preparation_retains_exact_socket_future_and_resumes_once() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, mut began) = FakeBackend::new();
            backend.allow_protect.send_replace(false);
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            drop(manager.publish_socket(&socket).await.unwrap());
            let policy = policy(&backend, 2);
            {
                let preparing = manager.prepare(policy.clone());
                tokio::pin!(preparing);
                tokio::select! {
                    _ = &mut preparing => panic!("coverage preceded protection"),
                    _ = began.recv() => {}
                }
            }
            assert_eq!(backend.protect_calls.load(Ordering::SeqCst), 1);
            assert!(!manager.recover().unwrap().is_ready());
            assert!(
                Arc::strong_count(&socket) >= 2,
                "cancelled helper still owns actual socket"
            );
            backend.allow_protect.send_replace(true);
            let mut lease = ready(&manager, policy).await;
            assert_eq!(
                backend.protect_calls.load(Ordering::SeqCst),
                1,
                "same retained future resumed"
            );
            assert!(lease.release().await.unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn terminal_revoke_during_pending_prepare_cannot_publish_ready_later() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, mut began) = FakeBackend::new();
            backend.allow_protect.send_replace(false);
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            drop(manager.publish_socket(&socket).await.unwrap());
            let config = policy(&backend, 11);
            let preparing = manager.prepare(config);
            tokio::pin!(preparing);
            tokio::select! {
                _ = &mut preparing => panic!("prepare completed before protection acknowledgement"),
                _ = began.recv() => {}
            }
            let mut owner = manager
                .recover()
                .expect("pending preparation retains epoch owner");
            owner.revoke();
            assert_eq!(owner.epoch(), 11);
            assert!(!owner.is_ready());
            assert!(*owner.revoked().borrow());
            assert_eq!(
                backend.released.load(Ordering::SeqCst),
                0,
                "terminal revoke must not restore protections before route teardown"
            );
            backend.allow_protect.send_replace(true);
            match preparing.await.unwrap() {
                UnderlayCoverageAttempt::Incomplete { lease, .. } => assert!(!lease.is_ready()),
                UnderlayCoverageAttempt::Ready(_) => {
                    panic!("terminally revoked epoch became ready")
                }
            }
            assert!(!manager.recover().unwrap().is_ready());
            assert_eq!(backend.protect_calls.load(Ordering::SeqCst), 1);
            assert!(owner.release().await.unwrap());
            assert_eq!(
                backend.released.load(Ordering::SeqCst),
                2,
                "socket and resolver owners joined and released explicitly"
            );
            assert!(!manager.requires_protection());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn policy_recovery_rejects_foreign_object_even_with_same_epoch_and_backends() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, _) = FakeBackend::new();
            let exact = policy(&backend, 12);
            let original = ready(&manager, exact.clone()).await;
            let foreign = policy(&backend, 12);
            assert_eq!(exact.epoch(), foreign.epoch());
            assert!(
                manager.recover_for(&foreign).is_none(),
                "matching numeric epoch must not yield another policy's cleanup owner"
            );
            assert!(
                original.is_ready(),
                "failed foreign recovery cannot revoke active coverage"
            );
            assert_eq!(backend.released.load(Ordering::SeqCst), 0);
            let mut recovered = manager
                .recover_for(&exact)
                .expect("exact policy retains its owner");
            recovered.revoke();
            assert!(
                !original.is_ready(),
                "exact recovered lease addresses the original epoch"
            );
            assert!(recovered.release().await.unwrap());
            assert_eq!(
                backend.released.load(Ordering::SeqCst),
                1,
                "only original resolver owner released"
            );
            assert!(manager.recover_for(&exact).is_none());
            assert!(manager.recover_for(&foreign).is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn active_publication_waiter_cancel_revokes_and_retains_cleanup() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, mut began) = FakeBackend::new();
            let mut lease = ready(&manager, policy(&backend, 3)).await;
            backend.allow_protect.send_replace(false);
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            {
                let publication = manager.publish_socket(&socket);
                tokio::pin!(publication);
                tokio::select! {
                    _ = &mut publication => panic!("socket published before helper acknowledgement"),
                    _ = began.recv() => {}
                }
            }
            assert!(!lease.is_ready());
            assert!(*lease.revoked().borrow());
            backend.allow_protect.send_replace(true);
            assert!(lease.release().await.unwrap());
            assert_eq!(backend.protect_calls.load(Ordering::SeqCst), 1);
        }).await.unwrap();
    }

    #[tokio::test]
    async fn partial_failure_keeps_epoch_until_exact_release_acknowledges() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, _) = FakeBackend::new();
            backend.partial_failure.store(true, Ordering::SeqCst);
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            drop(manager.publish_socket(&socket).await.unwrap());
            let mut lease = match manager.prepare(policy(&backend, 4)).await.unwrap() {
                UnderlayCoverageAttempt::Incomplete { lease, .. } => lease,
                UnderlayCoverageAttempt::Ready(_) => {
                    panic!("partial helper failure became coverage")
                }
            };
            backend.allow_release.store(false, Ordering::SeqCst);
            assert!(!lease.release().await.unwrap());
            assert!(manager.prepare(policy(&backend, 5)).await.is_err());
            assert_eq!(manager.recover().unwrap().epoch(), 4);
            backend.allow_release.store(true, Ordering::SeqCst);
            assert!(lease.release().await.unwrap());
            assert_eq!(
                backend.released.load(Ordering::SeqCst),
                2,
                "socket and resolver ownership released exactly once"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn backend_revocation_emits_watch_and_cannot_be_reset_by_retry() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, _) = FakeBackend::new();
            let config = policy(&backend, 6);
            let mut lease = ready(&manager, config.clone()).await;
            let mut revoked = lease.revoked();
            backend.revoked.send_replace(true);
            revoked.changed().await.unwrap();
            assert!(*revoked.borrow());
            backend.revoked.send_replace(false);
            assert!(matches!(
                manager.prepare(config).await.unwrap(),
                UnderlayCoverageAttempt::Incomplete { .. }
            ));
            assert!(!lease.is_ready());
            assert!(lease.release().await.unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sender_retention_is_covered_and_retired_sockets_are_reaped_on_recreation() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, _) = FakeBackend::new();
            let first = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            drop(manager.publish_socket(&first).await.unwrap());
            let sender = first.clone();
            drop(first);
            let mut lease = ready(&manager, policy(&backend, 7)).await;
            assert_eq!(backend.protect_calls.load(Ordering::SeqCst), 1);
            let second = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            drop(manager.publish_socket(&second).await.unwrap());
            assert_eq!(
                backend.released.load(Ordering::SeqCst),
                0,
                "sender keeps first actual socket live"
            );
            drop(sender);
            drop(second);
            for _ in 0..3 {
                let next = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                drop(manager.publish_socket(&next).await.unwrap());
                assert_eq!(
                    lease.policy.operations.lock().unwrap().len(),
                    1,
                    "retired exact owners reaped rather than accumulated"
                );
                assert!(
                    lease.is_ready(),
                    "own retirement must not revoke remaining coverage"
                );
                drop(next);
            }
            assert_eq!(backend.protect_calls.load(Ordering::SeqCst), 5);
            assert_eq!(backend.retired.load(Ordering::SeqCst), 4);
            assert_eq!(backend.released.load(Ordering::SeqCst), 0);
            assert!(lease.release().await.unwrap());
            assert_eq!(
                backend.released.load(Ordering::SeqCst),
                2,
                "remaining socket plus resolver fully released after retirement"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn existing_backend_loss_while_new_socket_waits_blocks_publication() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, mut began) = FakeBackend::new();
            let mut lease = ready(&manager, policy(&backend, 8)).await;
            let mut revoked = lease.revoked();
            backend.allow_protect.send_replace(false);
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            {
                let publication = manager.publish_socket(&socket);
                tokio::pin!(publication);
                tokio::select! {
                    _ = &mut publication => panic!("new socket passed withheld acknowledgement"),
                    _ = began.recv() => {}
                }
                // New socket's protection watch remains healthy. Only the
                // already-covered resolver is lost while its helper waits.
                backend.revoked.send_replace(true);
                revoked.changed().await.unwrap();
                assert!(*revoked.borrow());
                backend.allow_protect.send_replace(true);
                assert!(publication.await.is_err());
            }
            assert!(!lease.is_ready());
            assert_eq!(
                lease.policy.operations.lock().unwrap().len(),
                1,
                "rejected publication retains cleanup owner"
            );
            assert!(lease.release().await.unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn commit_rechecks_revocation_before_actual_socket_assignment() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let (backend, _) = FakeBackend::new();
            let mut lease = ready(&manager, policy(&backend, 9)).await;
            let mut revoked = lease.revoked();
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let publication = manager.publish_socket(&socket).await.unwrap();
            backend.revoked.send_replace(true);
            revoked.changed().await.unwrap();
            let called = AtomicBool::new(false);
            assert!(
                publication
                    .commit(|| {
                        called.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                    .is_err()
            );
            assert!(!called.load(Ordering::SeqCst));
            drop(publication);
            assert!(lease.release().await.unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelled_default_dns_wait_does_not_outrun_physical_resolver_completion() {
        timeout(Duration::from_secs(5), async {
            let manager = Arc::new(UnderlayManager::new());
            let admission = manager.admission.clone().read_owned().await;
            let entered = Arc::new(tokio::sync::Notify::new());
            let (release, released) = std::sync::mpsc::channel::<()>();
            let thread_entered = entered.clone();
            let expected = SocketAddr::from(([127, 0, 0, 1], 43210));
            let job = manager.retain_resolution(spawn_default_lookup(admission, move || {
                // Inject an owned blocking resolver body; no external DNS.
                thread_entered.notify_one();
                let _ = released.recv();
                Ok(vec![expected])
            }));
            // Drop of release on any assertion/timeout path unblocks recv;
            // cleanup itself never waits at a barrier in this async thread.
            entered.notified().await;
            assert!(
                timeout(Duration::from_millis(10), job.join())
                    .await
                    .is_err()
            );
            let (backend, _) = FakeBackend::new();
            let config = policy(&backend, 10);
            assert!(
                timeout(Duration::from_millis(10), manager.prepare(config.clone()))
                    .await
                    .is_err(),
                "cancelled caller did not release actual blocking task admission"
            );
            assert!(!manager.recover().unwrap().is_ready());
            drop(release);
            let mut lease = ready(&manager, config).await;
            manager.reap_resolution_jobs().await;
            assert_eq!(
                job.join().await.unwrap(),
                vec![expected],
                "cleanup join did not steal a caller's completion"
            );
            assert!(job.joined());
            assert!(lease.release().await.unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn scoped_lookup_uses_original_resolver_and_plain_literals_stay_local() {
        let runtime = crate::UdxRuntime::new().unwrap();
        let (backend, _events) = FakeBackend::new();
        let mut lease = match runtime
            .prepare_underlay(policy(&backend, 601))
            .await
            .unwrap()
        {
            UnderlayCoverageAttempt::Ready(lease) => lease,
            _ => panic!("in-memory resolver was not prepared"),
        };
        // The fixture returns only 127.0.0.1. The input is a different family and address.
        let scoped = runtime.lookup_any("fe80::1%1").await.unwrap();
        assert_eq!(
            scoped.host,
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        );
        let plain = runtime.lookup_any("::1").await.unwrap();
        assert_eq!(
            plain.host,
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        );
        assert!(runtime.lookup("::1", crate::IpFamily::Ipv4).await.is_err());
        assert_eq!(runtime.stats().packets_transmitted, 0);
        assert_eq!(backend.protect_calls.load(Ordering::SeqCst), 0);
        assert!(lease.release().await.unwrap());
        assert!(!runtime.underlay_requires_protection());
    }
}
