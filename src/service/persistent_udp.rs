//! Bounded local UDP ports. Remote socket join is deliberately not claimed.
//!
//! The Provider retains this registry until its listeners and association workers
//! are joined and their exact local session-close outcomes have been persisted.

use centeral_sdk::protocol::{
    PersistentForwardRecord, PersistentForwardState, SessionOperationId, SessionStatus, Target,
    UdpForwardCloseOutcome, UdpForwardPendingAssociation, UdpRemoteSocketJoin,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

const MAX_ASSOCIATIONS: usize = 32;
const QUEUE_DATAGRAMS: usize = 4;
const QUEUE_BYTES: usize = 8 * 1024 * 1024;
const ADMISSION: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_secs(60);
pub(super) type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy)]
struct Timing {
    admission: Duration,
    idle: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            admission: ADMISSION,
            idle: IDLE,
        }
    }
}

/// A permit follows the bytes through queueing and actual delivery. Zero-byte
/// packets still consume one budget unit and one bounded channel slot.
struct Packet {
    bytes: Vec<u8>,
    _bytes: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub(super) struct Ingress {
    sender: mpsc::Sender<Packet>,
    budget: Arc<Semaphore>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Delivery {
    Accepted,
    Dropped,
    Closed,
    Oversized,
}

impl Ingress {
    fn channel(budget: Arc<Semaphore>) -> (Self, mpsc::Receiver<Packet>) {
        let (sender, receiver) = mpsc::channel(QUEUE_DATAGRAMS);
        (Self { sender, budget }, receiver)
    }

    /// Called only after the existing app/session/peer/transport checks. Taking
    /// ownership does not clone a wire payload; budget is acquired before enqueue.
    pub(super) fn try_send(&self, bytes: Vec<u8>) -> Delivery {
        if bytes.len() > super::MAX_DATAGRAM {
            return Delivery::Oversized;
        }
        let Ok(permit) = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes.len().max(1) as u32)
        else {
            return Delivery::Dropped;
        };
        self.try_packet(Packet {
            bytes,
            _bytes: permit,
        })
    }

    fn try_copy(&self, bytes: &[u8]) -> Delivery {
        if bytes.len() > super::MAX_DATAGRAM {
            return Delivery::Oversized;
        }
        let Ok(permit) = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes.len().max(1) as u32)
        else {
            return Delivery::Dropped;
        };
        self.try_packet(Packet {
            bytes: bytes.to_vec(),
            _bytes: permit,
        })
    }

    fn try_packet(&self, packet: Packet) -> Delivery {
        match self.sender.try_send(packet) {
            Ok(()) => Delivery::Accepted,
            Err(mpsc::error::TrySendError::Full(_)) => Delivery::Dropped,
            Err(mpsc::error::TrySendError::Closed(_)) => Delivery::Closed,
        }
    }
}

pub(super) struct AdmittedSession {
    pub(super) id: String,
    pub(super) status: watch::Receiver<SessionStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LocalClose {
    Accepted {
        session_id: Option<String>,
    },
    /// Exact positively observed Rejected admission. This is not Applied and
    /// cannot be inferred from a missing session or failed query.
    Rejected {
        session_id: String,
    },
}
impl LocalClose {
    fn session_id(&self) -> Option<&str> {
        match self {
            Self::Accepted { session_id } => session_id.as_deref(),
            Self::Rejected { session_id } => Some(session_id),
        }
    }
    fn validates_session(&self, original: Option<&str>) -> bool {
        original.is_none_or(|original| self.session_id() == Some(original))
    }
}

/// The adapter preserves the original account/app/Provider and exact device.
/// Reservation must commit the association -> operation binding before returning.
/// admit uses that idempotent operation; it must not allocate a replacement ID.
/// close is accepted LOCAL Provider cleanup, never a remote join acknowledgment.
pub(super) trait Runner: Send + Sync {
    /// Synchronous fence of the retained original package/permission owner.
    /// A later unscoped Provider clone must never stand in for this authority.
    /// This check must be lock-free: callers may hold service-state and registry
    /// locks. Read only the retained owner's atomic admission flag.
    fn admission_open(&self) -> bool;
    fn reserve<'a>(
        &'a self,
        association_id: &'a str,
    ) -> Work<'a, Result<SessionOperationId, String>>;
    fn admit<'a>(
        &'a self,
        operation: &'a SessionOperationId,
        input: Ingress,
    ) -> Work<'a, Result<AdmittedSession, String>>;
    fn send<'a>(&'a self, session_id: &'a str, payload: &'a [u8]) -> Work<'a, Result<(), String>>;
    fn close<'a>(
        &'a self,
        operation: &'a SessionOperationId,
        session_id: Option<&'a str>,
        admission_attempted: bool,
    ) -> Work<'a, Result<LocalClose, String>>;
    /// Called only after the exact association JoinHandle produced its report.
    /// Persist that witness before retiring a healthy child operation prefix.
    fn joined<'a>(&'a self, operation: &'a SessionOperationId) -> Work<'a, Result<(), String>>;
}

pub(super) struct Registry {
    state: Arc<Mutex<RegistryState>>,
    budget: Arc<Semaphore>,
    timing: Timing,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(RegistryState::default())),
            budget: Arc::new(Semaphore::new(QUEUE_BYTES)),
            timing: Timing::default(),
        }
    }
}
#[derive(Default)]
struct RegistryState {
    stopping: bool,
    blocked_apps: HashSet<String>,
    entries: HashMap<String, Arc<Entry>>,
}
struct Entry {
    app_id: String,
    listener: Arc<Listener>,
    worker: AsyncMutex<Option<JoinHandle<()>>>,
    close_serial: AsyncMutex<()>,
    durable_close: std::sync::atomic::AtomicBool,
}
struct Listener {
    registry: Weak<Mutex<RegistryState>>,
    state: Mutex<EntryState>,
    stop: watch::Sender<bool>,
    runner: Arc<dyn Runner>,
    budget: Arc<Semaphore>,
    timing: Timing,
    _listener_permit: OwnedSemaphorePermit,
}

#[cfg(test)]
impl std::ops::Deref for Entry {
    type Target = Listener;

    fn deref(&self) -> &Listener {
        &self.listener
    }
}

struct EntryState {
    record: PersistentForwardRecord,
    pending: HashMap<String, Pending>,
    listener_joined: bool,
    workers_joined: bool,
    untracked: u32,
    integrity_error: Option<&'static str>,
    dropped: u64,
    rejected_admissions: u64,
}
#[derive(Clone)]
struct Pending {
    public: UdpForwardPendingAssociation,
    admission_attempted: bool,
    disposition: Option<LocalClose>,
}
struct Association {
    id: String,
    source: SocketAddr,
    operation: SessionOperationId,
    outgoing: mpsc::Receiver<Packet>,
    incoming: mpsc::Receiver<Packet>,
    ingress: Ingress,
}
struct ChildReport {
    source: SocketAddr,
    id: String,
    operation: SessionOperationId,
    session_id: Option<String>,
    admission_attempted: bool,
    disposition: Option<LocalClose>,
    error: Option<String>,
}

const REGISTRY_POISONED: &str = "UDP registry poisoned";
const STATE_POISONED: &str = "UDP listener state poisoned";

impl Registry {
    fn lock_registry(&self) -> MutexGuard<'_, RegistryState> {
        match self.state.lock() {
            Ok(registry) => registry,
            Err(poisoned) => {
                // The mutex remains poisoned, fencing every listener's admission
                // before we recover the original entries to signal their stops.
                let mut registry = poisoned.into_inner();
                registry.stopping = true;
                for entry in registry.entries.values() {
                    entry.listener.stop.send_replace(true);
                }
                registry
            }
        }
    }

    /// The caller holds the registration gate and validated service state. The
    /// aggregate permit is shared with TCP and remains owned through durable close.
    // Keep the seven admission/ownership inputs explicit; the consumed semaphore
    // permit becomes part of the retained Entry rather than ordinary request data.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_identified(
        &self,
        app_id: String,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        runner: Arc<dyn Runner>,
        forward_id: String,
        listener_permit: OwnedSemaphorePermit,
    ) -> Result<PersistentForwardRecord, String> {
        if !matches!(target, Target::Device { .. } | Target::AccountDevice { .. }) {
            return Err("UDP forwarding requires one exact device".into());
        }
        let mut registry = self.lock_registry();
        if self.state.is_poisoned() {
            return Err(REGISTRY_POISONED.into());
        }
        if forward_id.is_empty()
            || forward_id.len() > 256
            || registry.entries.contains_key(&forward_id)
        {
            return Err("UDP forward identity is invalid or already owned".into());
        }
        if registry.stopping || registry.blocked_apps.contains(&app_id) || !runner.admission_open()
        {
            return Err("UDP forward admission is stopped".into());
        }
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, local_port))
            .map_err(|error| format!("cannot bind local UDP port: {error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let socket = Arc::new(UdpSocket::from_std(socket).map_err(|error| error.to_string())?);
        let port = socket
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let record = PersistentForwardRecord {
            id: forward_id,
            target,
            tunnel_id,
            host: Ipv4Addr::LOCALHOST.to_string(),
            port,
            state: PersistentForwardState::Listening,
            active_connections: 0,
            accepted_connections: 0,
            pending_cleanup_connections: 0,
            untracked_cleanup_connections: 0,
            last_error: None,
        };
        let (stop, receiver) = watch::channel(false);
        let listener = Arc::new(Listener {
            registry: Arc::downgrade(&self.state),
            state: Mutex::new(EntryState {
                record: record.clone(),
                pending: HashMap::new(),
                listener_joined: false,
                workers_joined: false,
                untracked: 0,
                integrity_error: None,
                dropped: 0,
                rejected_admissions: 0,
            }),
            stop,
            runner,
            budget: self.budget.clone(),
            timing: self.timing,
            _listener_permit: listener_permit,
        });
        let mut entry = Entry {
            app_id,
            listener,
            worker: AsyncMutex::new(None),
            close_serial: AsyncMutex::new(()),
            durable_close: std::sync::atomic::AtomicBool::new(false),
        };
        // Only the listener state is shared with the task. The entry and its
        // join slot stay exclusively owned until the handle is installed.
        *entry.worker.get_mut() = Some(tokio::spawn(run_listener(
            entry.listener.clone(),
            socket,
            receiver,
        )));
        registry.entries.insert(record.id.clone(), Arc::new(entry));
        Ok(record)
    }

    pub(super) fn get(&self, app: &str, id: &str) -> Option<PersistentForwardRecord> {
        self.lock_registry()
            .entries
            .get(id)
            .filter(|entry| entry.app_id == app)
            .map(|entry| entry.listener.snapshot())
    }
    pub(super) fn is_admitting(&self, app: &str, id: &str) -> bool {
        let registry = self.lock_registry();
        !registry.stopping
            && !registry.blocked_apps.contains(app)
            && registry.entries.get(id).is_some_and(|entry| {
                entry.app_id == app
                    && !*entry.listener.stop.borrow()
                    && entry.listener.admission_open()
            })
    }
    #[cfg(test)]
    pub(super) fn list(&self, app: &str) -> Vec<PersistentForwardRecord> {
        let mut records: Vec<_> = self
            .lock_registry()
            .entries
            .values()
            .filter(|entry| entry.app_id == app)
            .map(|entry| entry.listener.snapshot())
            .collect();
        records.sort_by(|a, b| a.id.cmp(&b.id));
        records
    }
    pub(super) async fn close_retained(
        &self,
        app: &str,
        id: &str,
    ) -> Result<UdpForwardCloseOutcome, String> {
        let entry = self
            .lock_registry()
            .entries
            .get(id)
            .filter(|entry| entry.app_id == app)
            .cloned()
            .ok_or_else(|| "UDP forward not found for this application".to_string())?;
        entry.listener.request_stop();
        entry.close().await;
        let _registry = self.lock_registry();
        Ok(entry.listener.outcome())
    }
    pub(super) fn stop_forward(&self, app: &str, id: &str) {
        if let Some(entry) = self
            .lock_registry()
            .entries
            .get(id)
            .filter(|entry| entry.app_id == app)
        {
            entry.listener.request_stop();
        }
    }
    pub(super) fn stop_all(&self) {
        let mut registry = self.lock_registry();
        registry.stopping = true;
        for entry in registry.entries.values() {
            entry.listener.request_stop();
        }
    }
    pub(super) fn stop_app(&self, app: &str) {
        let mut registry = self.lock_registry();
        if registry.entries.values().any(|entry| entry.app_id == app) {
            registry.blocked_apps.insert(app.into());
        }
        for entry in registry
            .entries
            .values()
            .filter(|entry| entry.app_id == app)
        {
            entry.listener.request_stop();
        }
    }
    pub(super) fn allow_app(&self, app: &str) {
        self.lock_registry().blocked_apps.remove(app);
    }
    pub(super) fn stop_matching(&self, matches: impl Fn(&Target) -> bool) {
        for entry in self.lock_registry().entries.values() {
            let matched = {
                let state = entry.listener.lock_state();
                state.integrity_error.is_some() || matches(&state.record.target)
            };
            if matched {
                entry.listener.request_stop();
            }
        }
    }
    pub(super) fn stop_invalid(&self, allowed: impl Fn(&str, &Target, &str) -> bool) {
        for entry in self.lock_registry().entries.values() {
            let valid = {
                let state = entry.listener.lock_state();
                state.integrity_error.is_none()
                    && allowed(&entry.app_id, &state.record.target, &state.record.tunnel_id)
            };
            if !valid {
                entry.listener.request_stop();
            }
        }
    }
    pub(super) async fn join_all(&self) -> Vec<UdpForwardCloseOutcome> {
        self.stop_all();
        let entries: Vec<_> = self.lock_registry().entries.values().cloned().collect();
        // Each receiver/worker observes Stop before any wait; only bounded query
        // futures live here. Cancellation leaves every Entry owning its worker.
        let mut work: Vec<_> = entries
            .into_iter()
            .map(|entry| {
                Box::pin(async move {
                    entry.close().await;
                    entry
                })
            })
            .collect();
        let mut joined = Vec::with_capacity(work.len());
        std::future::poll_fn(|context| {
            let mut index = 0;
            while index < work.len() {
                if let std::task::Poll::Ready(entry) = work[index].as_mut().poll(context) {
                    joined.push(entry);
                    drop(work.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            if work.is_empty() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        let _registry = self.lock_registry();
        // An earlier join's state may have been poisoned while other joins ran.
        joined
            .iter()
            .map(|entry| entry.listener.outcome())
            .collect()
    }
    pub(super) fn acknowledge_durable_close(
        &self,
        app: &str,
        id: &str,
        outcome: &UdpForwardCloseOutcome,
    ) -> Result<(), String> {
        let registry = self.lock_registry();
        if self.state.is_poisoned() {
            return Err(REGISTRY_POISONED.into());
        }
        let entry = registry
            .entries
            .get(id)
            .filter(|entry| entry.app_id == app)
            .ok_or_else(|| "UDP close owner is missing".to_string())?;
        let worker = entry
            .worker
            .try_lock()
            .map_err(|_| "UDP join is still in progress".to_string())?;
        let state = entry.listener.lock_state();
        if let Some(error) = state.integrity_error {
            return Err(error.into());
        }
        if worker.is_some() || state.outcome() != *outcome {
            return Err("UDP outcome does not match this joined owner".into());
        }
        entry
            .durable_close
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
    pub(super) fn release_confirmed(
        &self,
        app: &str,
        id: &str,
        outcome: &UdpForwardCloseOutcome,
    ) -> Result<(), String> {
        if !terminal(outcome) {
            return Err("UDP local cleanup remains pending".into());
        }
        self.acknowledge_durable_close(app, id, outcome)?;
        let mut registry = self.lock_registry();
        if self.state.is_poisoned() {
            return Err(REGISTRY_POISONED.into());
        }
        let entry = registry
            .entries
            .get(id)
            .filter(|entry| entry.app_id == app)
            .cloned()
            .ok_or_else(|| "UDP close owner is missing".to_string())?;
        if !entry
            .durable_close
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("UDP close is not durable".into());
        }
        let state = entry.listener.lock_state();
        if state.outcome() != *outcome {
            return Err("UDP outcome no longer matches this joined owner".into());
        }
        registry.entries.remove(id);
        drop(state);
        if !registry.entries.values().any(|entry| entry.app_id == app) {
            registry.blocked_apps.remove(app);
        }
        Ok(())
    }
    pub(super) fn release_after_shutdown(&self) -> Result<(), String> {
        let mut registry = self.lock_registry();
        if self.state.is_poisoned() {
            return Err(REGISTRY_POISONED.into());
        }
        if !registry.stopping {
            return Err("UDP admission has not stopped".into());
        }
        for entry in registry.entries.values() {
            let outcome = entry.listener.outcome();
            if !entry
                .durable_close
                .load(std::sync::atomic::Ordering::Acquire)
                || entry
                    .worker
                    .try_lock()
                    .map_err(|_| "UDP join is still in progress")?
                    .is_some()
                || !outcome.local_workers_joined
                || !outcome.local_listener_joined
                || outcome.untracked_cleanup_associations != 0
            {
                return Err("UDP shutdown cleanup is not durably retained".into());
            }
        }
        registry.entries.clear();
        registry.blocked_apps.clear();
        Ok(())
    }
}

pub(super) fn terminal(outcome: &UdpForwardCloseOutcome) -> bool {
    outcome.local_listener_joined
        && outcome.local_workers_joined
        && outcome.local_session_closes_accepted
        && outcome.pending_associations.is_empty()
        && outcome.untracked_cleanup_associations == 0
}
impl Listener {
    fn registry_error(&self) -> Option<&'static str> {
        match self.registry.upgrade() {
            Some(registry) if registry.is_poisoned() => Some(REGISTRY_POISONED),
            Some(_) => None,
            None => Some("UDP registry owner is missing"),
        }
    }

    fn admission_open(&self) -> bool {
        self.registry_error().is_none() && !self.state.is_poisoned() && self.runner.admission_open()
    }

    fn lock_state(&self) -> MutexGuard<'_, EntryState> {
        let (mut state, integrity_error) = match self.state.lock() {
            Ok(state) => (state, self.registry_error()),
            Err(poisoned) => {
                self.stop.send_replace(true);
                (poisoned.into_inner(), Some(STATE_POISONED))
            }
        };
        if let Some(error) = integrity_error {
            self.stop.send_replace(true);
            // Known operations can still settle. Mutex recovery cannot establish
            // that the recovered state accounts for every operation.
            state.integrity_error.get_or_insert(error);
            state.untracked = state.untracked.max(1);
            state.record.state = PersistentForwardState::CleanupPending;
        }
        state
    }

    fn request_stop(&self) {
        self.stop.send_replace(true);
        let mut state = self.lock_state();
        if state.integrity_error.is_none() && state.record.state != PersistentForwardState::Closed {
            state.record.state = PersistentForwardState::Closing;
        }
    }
    fn snapshot(&self) -> PersistentForwardRecord {
        let state = self.lock_state();
        let mut result = state.record.clone();
        result.pending_cleanup_connections = state.pending.len() as u32;
        result.untracked_cleanup_connections = state.untracked;
        result.last_error = state.last_error();
        result
    }
    fn outcome(&self) -> UdpForwardCloseOutcome {
        self.lock_state().outcome()
    }
}

impl EntryState {
    fn last_error(&self) -> Option<String> {
        self.integrity_error
            .map(str::to_owned)
            .or_else(|| self.record.last_error.clone())
    }

    fn outcome(&self) -> UdpForwardCloseOutcome {
        let mut pending_associations: Vec<_> = self
            .pending
            .values()
            .map(|pending| pending.public.clone())
            .collect();
        pending_associations.sort_by(|a, b| a.association_id.cmp(&b.association_id));
        UdpForwardCloseOutcome {
            forward_id: self.record.id.clone(),
            local_listener_joined: self.listener_joined,
            local_workers_joined: self.workers_joined && self.untracked == 0,
            local_session_closes_accepted: self.pending.is_empty()
                && self.untracked == 0
                && self.workers_joined,
            remote_socket_join: UdpRemoteSocketJoin::NotObserved,
            rejected_admissions: self.rejected_admissions,
            pending_associations,
            untracked_cleanup_associations: self.untracked,
            last_error: self.last_error(),
        }
    }
}

impl Entry {
    async fn close(&self) {
        let _serial = self.close_serial.lock().await;
        {
            let mut worker = self.worker.lock().await;
            if let Some(task) = worker.as_mut() {
                if task.await.is_err() {
                    let mut state = self.listener.lock_state();
                    state.untracked = state.untracked.saturating_add(1);
                    state.record.last_error =
                        Some("UDP listener did not report owned worker cleanup".into());
                }
                worker.take();
            }
        }
        let pending: Vec<_> = self
            .listener
            .lock_state()
            .pending
            .values()
            .cloned()
            .collect();
        let mut work: Vec<Work<'_, ()>> = pending
            .into_iter()
            .map(|pending| {
                Box::pin(async move { self.listener.settle_joined(pending).await }) as Work<'_, ()>
            })
            .collect();
        std::future::poll_fn(|context| {
            let mut index = 0;
            while index < work.len() {
                if work[index].as_mut().poll(context).is_ready() {
                    drop(work.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            if work.is_empty() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        let mut state = self.listener.lock_state();
        let outcome = state.outcome();
        state.record.state = if terminal(&outcome) {
            PersistentForwardState::Closed
        } else {
            PersistentForwardState::CleanupPending
        };
    }
}

impl Listener {
    async fn settle_joined(&self, mut pending: Pending) {
        if pending.disposition.is_none() {
            match self
                .runner
                .close(
                    &pending.public.operation_id,
                    pending.public.session_id.as_deref(),
                    pending.admission_attempted,
                )
                .await
            {
                Ok(disposition) => {
                    if !disposition.validates_session(pending.public.session_id.as_deref()) {
                        self.lock_state().record.last_error =
                            Some("UDP close returned another session identity".into());
                        return;
                    }
                    pending.public.session_id = disposition
                        .session_id()
                        .map(str::to_owned)
                        .or(pending.public.session_id);
                    pending.disposition = Some(disposition.clone());
                    let mut state = self.lock_state();
                    if matches!(disposition, LocalClose::Rejected { .. }) {
                        state.rejected_admissions = state.rejected_admissions.saturating_add(1);
                    }
                    state
                        .pending
                        .insert(pending.public.association_id.clone(), pending.clone());
                }
                Err(error) => {
                    self.lock_state().record.last_error = Some(error);
                    return;
                }
            }
        }
        // This is after the association's actual join, never its cleanup tail.
        // A cancelled waiter retains both the ID and the positive disposition.
        match self.runner.joined(&pending.public.operation_id).await {
            Ok(()) => {
                self.lock_state()
                    .pending
                    .remove(&pending.public.association_id);
            }
            Err(error) => self.lock_state().record.last_error = Some(error),
        }
    }
    async fn complete(
        &self,
        report: Result<ChildReport, tokio::task::JoinError>,
    ) -> Option<(SocketAddr, String)> {
        let report = match report {
            Ok(report) => report,
            Err(_) => {
                let mut state = self.lock_state();
                state.record.active_connections = state.record.active_connections.saturating_sub(1);
                state.untracked = state.untracked.saturating_add(1);
                state.record.last_error =
                    Some("UDP association worker did not report owned cleanup".into());
                return None;
            }
        };
        let pending = Pending {
            public: UdpForwardPendingAssociation {
                association_id: report.id.clone(),
                operation_id: report.operation,
                session_id: report.session_id,
            },
            admission_attempted: report.admission_attempted,
            disposition: report.disposition,
        };
        {
            let mut state = self.lock_state();
            state.record.active_connections = state.record.active_connections.saturating_sub(1);
            if let Some(error) = report.error {
                state.record.last_error = Some(error);
            }
            if matches!(pending.disposition, Some(LocalClose::Rejected { .. })) {
                state.rejected_admissions = state.rejected_admissions.saturating_add(1);
            }
            // Preserve the exact identity BEFORE awaiting the durable join witness.
            state.pending.insert(report.id.clone(), pending.clone());
        }
        if pending.disposition.is_some() {
            self.settle_joined(pending).await;
        }
        Some((report.source, report.id))
    }
    fn dropped(&self) {
        let mut state = self.lock_state();
        state.dropped = state.dropped.saturating_add(1);
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn run_listener(
    entry: Arc<Listener>,
    socket: Arc<UdpSocket>,
    mut stop: watch::Receiver<bool>,
) {
    let mut children = JoinSet::new();
    let mut sources: HashMap<SocketAddr, (String, Ingress)> = HashMap::new();
    let mut buffer = vec![0; super::MAX_DATAGRAM + 1];
    loop {
        if *stop.borrow() || !entry.admission_open() {
            break;
        }
        tokio::select! { biased;
            _ = stopped(&mut stop) => break,
            joined = children.join_next(), if !children.is_empty() => {
                if let Some(joined) = joined {
                    if let Some((source, id)) = entry.complete(joined).await {
                        if sources.get(&source).is_some_and(|(current, _)| *current == id) { sources.remove(&source); }
                    } else { entry.request_stop(); }
                }
            },
            received = socket.recv_from(&mut buffer) => {
                let (length, source) = match received {
                    Ok(value) => value,
                    Err(error) => { entry.lock_state().record.last_error = Some(format!("UDP receive failed: {error}")); break; }
                };
                if *stop.borrow() || !entry.admission_open() { break; }
                if !source.ip().is_loopback() || length > super::MAX_DATAGRAM { entry.dropped(); continue; }
                if let Some((_, input)) = sources.get(&source) {
                    if input.try_copy(&buffer[..length]) != Delivery::Accepted { entry.dropped(); }
                    continue;
                }
                let association_id = {
                    let mut state = entry.lock_state();
                    if *stop.borrow() || children.len() + state.pending.len() + state.untracked as usize >= MAX_ASSOCIATIONS {
                        state.dropped = state.dropped.saturating_add(1); continue;
                    }
                    let Some(sequence) = state.record.accepted_connections.checked_add(1) else { drop(state); entry.request_stop(); continue; };
                    state.record.accepted_connections = sequence;
                    format!("{}:{sequence}", state.record.id)
                };
                let (outbound, outgoing) = Ingress::channel(entry.budget.clone());
                if outbound.try_copy(&buffer[..length]) != Delivery::Accepted { entry.dropped(); continue; }
                if *stop.borrow() || !entry.admission_open() { break; }
                // This future is not detached or cancelled by Stop. No remote
                // admission is attempted until its durable identity is returned.
                let operation = match entry.runner.reserve(&association_id).await {
                    Ok(operation) => operation,
                    Err(error) => { entry.lock_state().record.last_error = Some(error); continue; }
                };
                // Even if Stop arrived during reservation, the owned child
                // closes the exact operation without attempting admission.
                let (ingress, incoming) = Ingress::channel(entry.budget.clone());
                sources.insert(source, (association_id.clone(), outbound));
                {
                    let mut state = entry.lock_state();
                    state.record.active_connections = state.record.active_connections.saturating_add(1);
                }
                let worker_entry = entry.clone();
                let worker_socket = socket.clone();
                let worker_stop = stop.clone();
                children.spawn(async move {
                    run_association(worker_entry, worker_socket, worker_stop, Association {
                        id: association_id, source, operation, outgoing, incoming, ingress,
                    }).await
                });
            }
        }
    }
    entry.request_stop();
    sources.clear();
    // Children retain this same socket only until their exact joins. Admission
    // is stopped now; the OS port is not claimed closed until all clones drop.
    drop(socket);
    while let Some(joined) = children.join_next().await {
        entry.complete(joined).await;
    }
    let mut state = entry.lock_state();
    state.listener_joined = true;
    state.workers_joined = state.untracked == 0;
}

// Alternate the preferred ready direction after each serviced packet. Unlike
// a fixed biased data select, sustained responses cannot starve client requests.
async fn next_data(
    incoming: &mut mpsc::Receiver<Packet>,
    outgoing: &mut mpsc::Receiver<Packet>,
    prefer_outgoing: bool,
) -> (bool, Option<Packet>) {
    if prefer_outgoing {
        tokio::select! { biased;
            packet = outgoing.recv() => (false, packet),
            packet = incoming.recv() => (true, packet),
        }
    } else {
        tokio::select! { biased;
            packet = incoming.recv() => (true, packet),
            packet = outgoing.recv() => (false, packet),
        }
    }
}

async fn run_association(
    entry: Arc<Listener>,
    socket: Arc<UdpSocket>,
    mut stop: watch::Receiver<bool>,
    mut association: Association,
) -> ChildReport {
    let mut report = ChildReport {
        source: association.source,
        id: association.id,
        operation: association.operation.clone(),
        session_id: None,
        admission_attempted: false,
        disposition: None,
        error: None,
    };
    if !*stop.borrow() && entry.admission_open() {
        report.admission_attempted = true;
        let deadline = Instant::now() + entry.timing.admission;
        let mut opening = entry
            .runner
            .admit(&association.operation, association.ingress.clone());
        let mut expired = false;
        let opened = tokio::select! { biased;
            result = &mut opening => result,
            _ = stopped(&mut stop) => { expired = true; opening.await },
            _ = tokio::time::sleep_until(deadline) => { expired = true; opening.await },
        };
        match opened {
            Err(error) => report.error = Some(error),
            Ok(mut session) => {
                report.session_id = Some(session.id.clone());
                let mut usable = !expired;
                while usable && *session.status.borrow() == SessionStatus::Requested {
                    tokio::select! { biased;
                        _ = stopped(&mut stop) => usable = false,
                        _ = tokio::time::sleep_until(deadline) => usable = false,
                        changed = session.status.changed() => if changed.is_err() { usable = false; },
                    }
                }
                if usable
                    && *session.status.borrow() == SessionStatus::Open
                    && !*stop.borrow()
                    && entry.admission_open()
                {
                    let mut idle = Instant::now() + entry.timing.idle;
                    let mut prefer_outgoing = false;
                    loop {
                        if *stop.borrow()
                            || *session.status.borrow() != SessionStatus::Open
                            || !entry.admission_open()
                        {
                            break;
                        }
                        tokio::select! { biased;
                            _ = stopped(&mut stop) => break,
                            changed = session.status.changed() => if changed.is_err() || *session.status.borrow() != SessionStatus::Open { break; },
                            _ = tokio::time::sleep_until(idle) => break,
                            data = next_data(&mut association.incoming, &mut association.outgoing, prefer_outgoing) => {
                                let (incoming, packet) = data;
                                let Some(packet) = packet else { break; };
                                if *stop.borrow() || !entry.admission_open() { break; }
                                prefer_outgoing = incoming;
                                if incoming {
                                    let sent = tokio::select! { biased; _ = stopped(&mut stop) => break,
                                        sent = socket.send_to(&packet.bytes, association.source) => sent };
                                    match sent {
                                        Ok(length) if length == packet.bytes.len() => idle = Instant::now() + entry.timing.idle,
                                        Ok(_) => { report.error = Some("UDP response was not sent as one datagram".into()); break; }
                                        Err(error) => { report.error = Some(format!("UDP response failed: {error}")); break; }
                                    }
                                } else {
                                    // Keep the existing send future alive through its
                                    // response; its single datagram is never split.
                                    match entry.runner.send(&session.id, &packet.bytes).await {
                                        Ok(()) => idle = Instant::now() + entry.timing.idle,
                                        Err(error) => { report.error = Some(error); break; }
                                    }
                                }
                            },
                        }
                    }
                } else if report.error.is_none() {
                    report.error =
                        Some("UDP association was not admitted before its deadline or Stop".into());
                }
            }
        }
    }
    // Queued data and socket capability are dropped before cleanup retries. A
    // late remote frame can only meet this closed exact-session input channel.
    drop(association.incoming);
    drop(association.outgoing);
    drop(association.ingress);
    drop(socket);
    match entry
        .runner
        .close(
            &association.operation,
            report.session_id.as_deref(),
            report.admission_attempted,
        )
        .await
    {
        Ok(disposition) if disposition.validates_session(report.session_id.as_deref()) => {
            report.session_id = disposition
                .session_id()
                .map(str::to_owned)
                .or(report.session_id);
            report.disposition = Some(disposition);
        }
        Ok(_) => report.error = Some("UDP close returned another session identity".into()),
        Err(error) => report.error = Some(error),
    }
    report
}

#[cfg(test)]
#[path = "persistent_udp_tests.rs"]
mod tests;

#[cfg(test)]
mod poison_tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct NoTrafficRunner;

    impl Runner for NoTrafficRunner {
        fn admission_open(&self) -> bool {
            true
        }

        fn reserve<'a>(&'a self, _: &'a str) -> Work<'a, Result<SessionOperationId, String>> {
            Box::pin(async { Err("unexpected reservation".into()) })
        }

        fn admit<'a>(
            &'a self,
            _: &'a SessionOperationId,
            _: Ingress,
        ) -> Work<'a, Result<AdmittedSession, String>> {
            Box::pin(async { Err("unexpected admission".into()) })
        }

        fn send<'a>(&'a self, _: &'a str, _: &'a [u8]) -> Work<'a, Result<(), String>> {
            Box::pin(async { Err("unexpected send".into()) })
        }

        fn close<'a>(
            &'a self,
            _: &'a SessionOperationId,
            _: Option<&'a str>,
            _: bool,
        ) -> Work<'a, Result<LocalClose, String>> {
            Box::pin(async { Err("unexpected association close".into()) })
        }

        fn joined<'a>(&'a self, _: &'a SessionOperationId) -> Work<'a, Result<(), String>> {
            Box::pin(async { Err("unexpected association join".into()) })
        }
    }

    const APP: &str = "test.udp.poison";
    const ID: &str = "poison-forward";
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn open(registry: &Registry, budget: &Arc<Semaphore>) {
        registry
            .open_identified(
                APP.into(),
                Target::Device {
                    device_id: "device".into(),
                },
                "tunnel".into(),
                0,
                Arc::new(NoTrafficRunner),
                ID.into(),
                budget.clone().try_acquire_owned().unwrap(),
            )
            .unwrap();
    }

    fn poison<T>(mutex: &Mutex<T>) {
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = mutex.lock().unwrap();
                panic!("inject UDP mutex poison");
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn poison_preserves_the_worker_and_keeps_close_pending() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            for registry_poison in [false, true] {
                let registry = Registry::default();
                let budget = Arc::new(Semaphore::new(1));
                open(&registry, &budget);
                let entry = registry.lock_registry().entries.get(ID).unwrap().clone();
                let error = if registry_poison {
                    poison(&registry.state);
                    REGISTRY_POISONED
                } else {
                    poison(&entry.listener.state);
                    STATE_POISONED
                };

                assert!(!registry.is_admitting(APP, ID));
                let snapshot = registry.get(APP, ID).unwrap();
                assert_eq!(snapshot.id, ID);
                assert_eq!(snapshot.last_error.as_deref(), Some(error));
                assert_eq!(snapshot.state, PersistentForwardState::CleanupPending);
                assert!(entry.worker.try_lock().unwrap().is_some());

                let outcome = registry.close_retained(APP, ID).await.unwrap();
                assert!(entry.worker.try_lock().unwrap().is_none());
                assert!(outcome.local_listener_joined);
                assert!(!terminal(&outcome));
                assert_eq!(outcome.untracked_cleanup_associations, 1);
                assert_eq!(outcome.last_error.as_deref(), Some(error));
                assert_eq!(registry.close_retained(APP, ID).await.unwrap(), outcome);
                assert!(
                    registry
                        .acknowledge_durable_close(APP, ID, &outcome)
                        .is_err()
                );
                registry.stop_all();
                assert!(registry.release_after_shutdown().is_err());
                drop(entry);
                assert_eq!(budget.available_permits(), 0);
            }
        })
        .await
        .expect("UDP poison test timed out");
    }

    #[tokio::test]
    async fn registry_poison_rejects_a_previously_terminal_outcome() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let registry = Registry::default();
            let budget = Arc::new(Semaphore::new(1));
            open(&registry, &budget);
            let outcome = registry.close_retained(APP, ID).await.unwrap();
            assert!(terminal(&outcome));
            registry
                .acknowledge_durable_close(APP, ID, &outcome)
                .unwrap();

            poison(&registry.state);
            assert!(registry.release_confirmed(APP, ID, &outcome).is_err());
            assert!(registry.release_after_shutdown().is_err());
            assert_eq!(budget.available_permits(), 0);
            let outcomes = registry.join_all().await;
            assert_eq!(outcomes.len(), 1);
            assert!(!terminal(&outcomes[0]));
            assert_eq!(outcomes[0].last_error.as_deref(), Some(REGISTRY_POISONED));
        })
        .await
        .expect("UDP poison test timed out");
    }
}
