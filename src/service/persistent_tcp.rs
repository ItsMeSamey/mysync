//! PRIVATE CANDIDATE: bounded runtime-only persistent loopback forwarding.
//!
//! Caller validates app/target before `open`; every accepted stream repeats ACL
//! and generation checks in StreamRunner. Desktop app IDs are ownership labels,
//! not process isolation. Android must retain Binder caller-package binding.
//! Runtime owns this Registry until stop_all + join_all have completed. Never
//! abort its tasks or drop the last Registry while workers are running.

use centeral_sdk::protocol::{
    PersistentForwardCloseOutcome, PersistentForwardPendingConnection, PersistentForwardRecord,
    PersistentForwardState, PersistentTcpChildObservation, PersistentTcpChildTransport,
    PersistentTcpForwardObservations, Target,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    net::{Ipv4Addr, SocketAddrV4},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, Weak},
};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, watch},
    task::{JoinHandle, JoinSet},
};

const MAX_LISTENERS: usize = 32;
const MAX_CONNECTIONS: usize = 32;
const MAX_CHILD_OBSERVATIONS: usize = 32;
pub(super) type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Poll bounded cleanup queries together without spawning/detaching tasks or
/// depending on desktop-only `futures`. Dropping this wait drops only queries;
/// Registry entries still own all socket workers and unresolved identities.
async fn join_cleanup_queries<'a, T>(work: Vec<Work<'a, T>>) -> Vec<T> {
    assert!(work.len() <= MAX_LISTENERS.max(MAX_CONNECTIONS));
    let expected = work.len();
    let mut pending: Vec<_> = work.into_iter().map(Some).collect();
    let mut results = Vec::with_capacity(expected);
    std::future::poll_fn(move |context| {
        for slot in &mut pending {
            if let Some(query) = slot
                && let std::task::Poll::Ready(result) = query.as_mut().poll(context)
            {
                results.push(result);
                *slot = None;
            }
        }
        if results.len() == expected {
            std::task::Poll::Ready(std::mem::take(&mut results))
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

/// A terminal child report, after that child's local owned tasks were joined.
/// An uncertain report must preserve its IDs for later settlement, not be
/// converted into success merely because the child function returned.
pub(super) struct PersistentStreamOutcome {
    pub session_id: String,
    pub forward_id: String,
    pub local_closed: bool,
    pub remote_confirmed: bool,
    pub error: Option<String>,
    pub failure_kind: Option<PersistentStreamFailure>,
    pub transport: Option<PersistentTcpChildTransport>,
}

struct CompletedChild {
    accepted_ordinal: Option<u64>,
    socket_local: Option<String>,
    socket_remote: String,
    outcome: PersistentStreamOutcome,
}

pub(super) enum PersistentStreamFailure {
    Transient,
    Denied,
    Unsupported,
}

/// One runner per listener captures app_id, target, tunnel_id and the exact
/// local Provider generation. No extra proxy socket is created.
pub(super) trait StreamRunner: Send + Sync {
    fn run(
        &self,
        socket: TcpStream,
        stop: watch::Receiver<bool>,
    ) -> Work<'_, PersistentStreamOutcome>;
    /// Must resolve this exact controlled owner, fail on missing ownership, and
    /// report success only after its local join AND remote settlement.
    fn settle<'a>(&'a self, forward_id: &'a str) -> Work<'a, Result<(), String>>;
}

pub(super) struct Registry {
    gate: Arc<Mutex<RegistryState>>,
    listener_budget: Arc<Semaphore>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            gate: Arc::default(),
            listener_budget: Arc::new(Semaphore::new(MAX_LISTENERS)),
        }
    }
}

#[derive(Default)]
struct RegistryState {
    stopping: bool,
    poisoned: bool,
    blocked_apps: HashSet<String>,
    entries: HashMap<String, Arc<Entry>>,
}

struct Entry {
    _listener_permit: OwnedSemaphorePermit,
    registry: Weak<Mutex<RegistryState>>,
    app_id: String,
    operation_owned: bool,
    close_receipt_durable: std::sync::atomic::AtomicBool,
    state: Mutex<EntryState>,
    stop: watch::Sender<bool>,
    runner: Arc<dyn StreamRunner>,
    // Retain the JoinHandle in the registry even if an IPC close is cancelled.
    worker: AsyncMutex<Option<JoinHandle<()>>>,
    close_serial: AsyncMutex<()>,
}

struct EntryState {
    integrity_error: Option<&'static str>,
    record: PersistentForwardRecord,
    pending: HashMap<String, PersistentForwardPendingConnection>,
    // A panicking worker cannot supply trustworthy session/forward IDs. Keep
    // this debt visible and non-evictable rather than inventing a clean close.
    untracked_cleanup: u32,
    listener_closed: bool,
    children: VecDeque<PersistentTcpChildObservation>,
    evicted_observations: u64,
    missing_child_observations: u64,
}

impl Registry {
    fn lock_gate(&self) -> MutexGuard<'_, RegistryState> {
        match self.gate.lock() {
            Ok(gate) => gate,
            Err(poisoned) => {
                // Close shared listener admission before inspecting interrupted
                // state. Keep every original entry/permit/worker for cleanup.
                self.listener_budget.close();
                let mut gate = poisoned.into_inner();
                gate.stopping = true;
                gate.poisoned = true;
                for entry in gate.entries.values() {
                    entry.stop.send_replace(true);
                }
                for entry in gate.entries.values() {
                    entry
                        .lock_state()
                        .mark_integrity_error("persistent admission poisoned");
                }
                gate
            }
        }
    }

    /// TCP and UDP listeners share the existing aggregate listener bound.
    /// The exact owner retains its permit through unresolved cleanup.
    pub(super) fn reserve_listener_permit(&self) -> Result<OwnedSemaphorePermit, String> {
        let gate = self.lock_gate();
        if gate.stopping {
            return Err("persistent forward admission is stopped".into());
        }
        self.acquire_listener_permit()
    }

    // The caller already holds the registry gate through admission.
    fn acquire_listener_permit(&self) -> Result<OwnedSemaphorePermit, String> {
        self.listener_budget
            .clone()
            .try_acquire_owned()
            .map_err(|_| "persistent forward limit reached; close an existing forward".into())
    }
    /// Bind exactly the requested loopback port (0 chooses an ephemeral port).
    /// This synchronous, short critical section linearizes bind/admission with
    /// stop. Caller must hold the service registration gate across CURRENT app
    /// registration/target checks and this call. RegisterApp/UnregisterApp share
    /// that gate. Call only from an entered Tokio runtime.
    pub(super) fn open(
        &self,
        app_id: String,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        runner: Arc<dyn StreamRunner>,
    ) -> Result<PersistentForwardRecord, String> {
        self.open_inner(app_id, target, tunnel_id, local_port, runner, None)
    }

    /// The caller durably reserved this exact ID before entering admission.
    pub(super) fn open_identified(
        &self,
        app_id: String,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        runner: Arc<dyn StreamRunner>,
        forward_id: String,
    ) -> Result<PersistentForwardRecord, String> {
        self.open_inner(
            app_id,
            target,
            tunnel_id,
            local_port,
            runner,
            Some(forward_id),
        )
    }

    fn open_inner(
        &self,
        app_id: String,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        runner: Arc<dyn StreamRunner>,
        reserved_id: Option<String>,
    ) -> Result<PersistentForwardRecord, String> {
        let operation_owned = reserved_id.is_some();
        let forward_id = reserved_id.unwrap_or_else(super::new_id);
        let mut gate = self.lock_gate();
        if gate.poisoned {
            return Err("persistent admission poisoned".into());
        }
        if forward_id.is_empty() || forward_id.len() > 256 || gate.entries.contains_key(&forward_id)
        {
            return Err("persistent forward identity is invalid or already owned".into());
        }
        if gate.stopping || gate.blocked_apps.contains(&app_id) {
            return Err("persistent forward admission is stopped".into());
        }
        if gate.entries.len() >= MAX_LISTENERS {
            return Err("persistent forward limit reached; close an existing forward".into());
        }
        let listener_permit = self.acquire_listener_permit()?;
        let socket = TcpSocket::new_v4().map_err(|error| error.to_string())?;
        // Match Tokio's ordinary Unix TCP listener behavior so closed children
        // in TIME_WAIT do not prevent reopening the listener. Never SO_REUSEPORT;
        // a live listening owner still excludes a second bind. On Windows keep
        // the default exclusivity behavior, where REUSEADDR differs.
        #[cfg(unix)]
        socket
            .set_reuseaddr(true)
            .map_err(|error| error.to_string())?;
        socket
            .bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port).into())
            .map_err(|error| format!("cannot bind local TCP port: {error}"))?;
        let listener = socket.listen(128).map_err(|error| error.to_string())?;
        let port = listener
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
        let entry = Arc::new(Entry {
            registry: Arc::downgrade(&self.gate),
            _listener_permit: listener_permit,
            app_id,
            operation_owned,
            close_receipt_durable: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(EntryState {
                integrity_error: None,
                record: record.clone(),
                pending: HashMap::new(),
                untracked_cleanup: 0,
                listener_closed: false,
                children: VecDeque::new(),
                evicted_observations: 0,
                missing_child_observations: 0,
            }),
            stop,
            runner,
            worker: AsyncMutex::new(None),
            close_serial: AsyncMutex::new(()),
        });
        // Acquire the owner slot before spawning: an unavailable slot must not
        // create a task whose JoinHandle is lost. No await separates install.
        // Holding admission gate prevents another caller from closing before
        // ownership is installed. Worker never needs the Registry gate.
        let mut worker = entry
            .worker
            .try_lock()
            .map_err(|_| "persistent forward worker ownership is unavailable".to_string())?;
        *worker = Some(tokio::spawn(run_listener(
            entry.clone(),
            listener,
            receiver,
        )));
        drop(worker);
        gate.entries.insert(record.id.clone(), entry);
        Ok(record)
    }

    pub(super) fn list(&self, app_id: &str) -> Vec<PersistentForwardRecord> {
        let gate = self.lock_gate();
        let mut records: Vec<_> = gate
            .entries
            .values()
            .filter(|entry| entry.app_id == app_id)
            .map(|entry| entry.snapshot())
            .collect();
        records.sort_by(|left, right| left.id.cmp(&right.id));
        records
    }

    pub(super) fn get(&self, app_id: &str, forward_id: &str) -> Option<PersistentForwardRecord> {
        self.lock_gate()
            .entries
            .get(forward_id)
            .filter(|entry| entry.app_id == app_id)
            .map(|entry| entry.snapshot())
    }

    #[cfg(test)]
    pub(super) fn observations(
        &self,
        app_id: &str,
        forward_id: &str,
        account: &str,
        provider_instance: &str,
    ) -> Option<PersistentTcpForwardObservations> {
        let registry = self.lock_gate();
        let entry = registry
            .entries
            .get(forward_id)
            .filter(|entry| entry.app_id == app_id)?;
        let state = entry.lock_state();
        Some(PersistentTcpForwardObservations {
            forward_id: state.record.id.clone(),
            account_public_key: account.into(),
            provider_instance: provider_instance.into(),
            active_connections: state.record.active_connections,
            accepted_connections: state.record.accepted_connections,
            evicted_observations: state.evicted_observations,
            missing_child_observations: state.missing_child_observations,
            children: state.children.iter().cloned().collect(),
        })
    }

    pub(super) async fn close(
        &self,
        app_id: &str,
        forward_id: &str,
    ) -> Result<PersistentForwardCloseOutcome, String> {
        self.close_inner(app_id, forward_id, false, None)
            .await
            .map(|(outcome, _)| outcome)
    }

    pub(super) async fn close_retained(
        &self,
        app_id: &str,
        forward_id: &str,
    ) -> Result<PersistentForwardCloseOutcome, String> {
        self.close_inner(app_id, forward_id, true, None)
            .await
            .map(|(outcome, _)| outcome)
    }

    /// An optional copy from this SAME retained Entry after its ordinary join.
    /// No extra task, query, retained owner, or change to the cleanup result.
    pub(super) async fn close_retained_with_observations(
        &self,
        app_id: &str,
        forward_id: &str,
        account: &str,
        provider_instance: &str,
    ) -> Result<
        (
            PersistentForwardCloseOutcome,
            Option<PersistentTcpForwardObservations>,
        ),
        String,
    > {
        self.close_inner(app_id, forward_id, true, Some((account, provider_instance)))
            .await
    }

    async fn close_inner(
        &self,
        app_id: &str,
        forward_id: &str,
        retain: bool,
        capture: Option<(&str, &str)>,
    ) -> Result<
        (
            PersistentForwardCloseOutcome,
            Option<PersistentTcpForwardObservations>,
        ),
        String,
    > {
        let entry = {
            let gate = self.lock_gate();
            gate.entries
                .get(forward_id)
                .filter(|entry| entry.app_id == app_id)
                .cloned()
                .ok_or_else(|| "persistent forward not found for this application".to_string())?
        };
        entry.request_stop();
        entry.close().await;
        let mut gate = self.lock_gate();
        // Re-read both registry and entry integrity after joining, before an
        // outcome can authorize retirement. An earlier clean snapshot is stale
        // if either lock was poisoned in the meantime.
        let outcome = entry.close_outcome();
        // The original worker was joined by close(). Capture never waits for a
        // new lock and never looks up a replacement listener or transport.
        let observations = capture.and_then(|(account, provider)| {
            let state = entry.state.try_lock().ok()?;
            if !outcome.local_closed
                || outcome.untracked_cleanup_connections != 0
                || !state.listener_closed
                || state.record.active_connections != 0
            {
                return None;
            }
            Some(PersistentTcpForwardObservations {
                forward_id: state.record.id.clone(),
                account_public_key: account.into(),
                provider_instance: provider.into(),
                active_connections: state.record.active_connections,
                accepted_connections: state.record.accepted_connections,
                evicted_observations: state.evicted_observations,
                missing_child_observations: state.missing_child_observations,
                children: state.children.iter().cloned().collect(),
            })
        });
        if !retain
            && !entry.operation_owned
            && outcome.local_closed
            && outcome.remote_confirmed
            && gate
                .entries
                .get(forward_id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
        {
            gate.entries.remove(forward_id);
            if !gate.entries.values().any(|entry| entry.app_id == app_id) {
                gate.blocked_apps.remove(app_id);
            }
        }
        Ok((outcome, observations))
    }

    /// Called only after the service persists an actual outcome for this entry.
    /// A missing entry, an active worker, or a weaker receipt cannot mint proof.
    pub(super) fn acknowledge_durable_close(
        &self,
        app_id: &str,
        forward_id: &str,
        outcome: &PersistentForwardCloseOutcome,
    ) -> Result<(), String> {
        let gate = self.lock_gate();
        if gate.poisoned {
            return Err("persistent admission poisoned".into());
        }
        let entry = gate
            .entries
            .get(forward_id)
            .filter(|entry| entry.app_id == app_id)
            .ok_or_else(|| "persistent forward receipt owner is missing".to_string())?;
        let worker = entry
            .worker
            .try_lock()
            .map_err(|_| "persistent forward join is still in progress".to_string())?;
        let state = entry.lock_state();
        if !entry.operation_owned
            || worker.is_some()
            || !state.listener_closed
            || state.record.active_connections != 0
            || state.untracked_cleanup != 0
            || outcome.forward_id != forward_id
            || !outcome.local_closed
            || outcome.untracked_cleanup_connections != 0
            || state.pending.values().any(|child| {
                !child.local_closed
                    || !outcome
                        .pending_connections
                        .iter()
                        .any(|saved| saved == child)
            })
            || (outcome.remote_confirmed && !state.pending.is_empty())
        {
            return Err("persistent forward outcome does not prove this owner's closure".into());
        }
        entry
            .close_receipt_durable
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub(super) fn release_confirmed(
        &self,
        app_id: &str,
        forward_id: &str,
        outcome: &PersistentForwardCloseOutcome,
    ) -> Result<(), String> {
        if !outcome.local_closed
            || !outcome.remote_confirmed
            || !outcome.pending_connections.is_empty()
            || outcome.untracked_cleanup_connections != 0
        {
            return Err("persistent forward cleanup remains pending".into());
        }
        self.acknowledge_durable_close(app_id, forward_id, outcome)?;
        let mut gate = self.lock_gate();
        if gate.poisoned {
            return Err("persistent admission poisoned".into());
        }
        let entry = gate
            .entries
            .get(forward_id)
            .filter(|entry| entry.app_id == app_id)
            .ok_or_else(|| "persistent forward receipt owner is missing".to_string())?;
        if let Some(error) = entry.lock_state().integrity_error {
            return Err(error.into());
        }
        if !entry
            .close_receipt_durable
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("persistent forward receipt is not durable".into());
        }
        gate.entries.remove(forward_id);
        if !gate.entries.values().any(|entry| entry.app_id == app_id) {
            gate.blocked_apps.remove(app_id);
        }
        Ok(())
    }

    pub(super) fn stop_all(&self) {
        let mut gate = self.lock_gate();
        gate.stopping = true;
        for entry in gate.entries.values() {
            entry.request_stop();
        }
    }

    pub(super) fn stop_forward(&self, app_id: &str, forward_id: &str) {
        let gate = self.lock_gate();
        if let Some(entry) = gate
            .entries
            .get(forward_id)
            .filter(|entry| entry.app_id == app_id)
        {
            entry.request_stop();
        }
    }

    /// Used by app removal before dropping app permissions. Re-registration
    /// must explicitly reopen admission only after authorization is restored.
    pub(super) fn stop_app(&self, app_id: &str) {
        let mut gate = self.lock_gate();
        // Block state only exists for apps with retained listeners; otherwise
        // lifetime-many removed app IDs would create unbounded tombstones.
        // The service registration gate + current registration validation
        // prevents a stale open after the last listener has been removed.
        if gate.entries.values().any(|entry| entry.app_id == app_id) {
            gate.blocked_apps.insert(app_id.into());
        }
        for entry in gate.entries.values().filter(|entry| entry.app_id == app_id) {
            entry.request_stop();
        }
    }

    pub(super) fn allow_app(&self, app_id: &str) {
        self.lock_gate().blocked_apps.remove(app_id);
    }

    /// Caller supplies account/device matching (Account vs AccountDevice
    /// revocation semantics must not be reduced to Target equality).
    pub(super) fn stop_matching(&self, matches: impl Fn(&Target) -> bool) {
        let gate = self.lock_gate();
        for entry in gate.entries.values() {
            let matched = matches(&entry.lock_state().record.target);
            if matched {
                entry.request_stop();
            }
        }
    }

    /// Successful state persistence calls this under service.state. Predicate
    /// receives the saved caller/target/tunnel and MUST NOT acquire service.state
    /// or another registry lock. No network or file I/O happens here.
    pub(super) fn stop_invalid(&self, is_allowed: impl Fn(&str, &Target, &str) -> bool) {
        let gate = self.lock_gate();
        for entry in gate.entries.values() {
            let allowed = {
                let state = entry.lock_state();
                is_allowed(&entry.app_id, &state.record.target, &state.record.tunnel_id)
            };
            if !allowed {
                entry.request_stop();
            }
        }
    }

    /// All stop signals precede the first wait. Each listener internally joins
    /// its concurrently cancelled children; no child is aborted on a timeout.
    /// Provider must retain this registry if any returned cleanup is pending.
    pub(super) async fn join_all(&self) -> Vec<PersistentForwardCloseOutcome> {
        self.stop_all();
        let entries: Vec<_> = self.lock_gate().entries.values().cloned().collect();
        let closes: Vec<Work<'_, Arc<Entry>>> = entries
            .into_iter()
            .map(|entry| {
                Box::pin(async move {
                    entry.close().await;
                    entry
                }) as Work<'_, _>
            })
            .collect();
        let completed = join_cleanup_queries(closes).await;
        let mut outcomes = Vec::with_capacity(completed.len());
        for entry in completed {
            let mut gate = self.lock_gate();
            let outcome = entry.close_outcome();
            let id = &outcome.forward_id;
            if !entry.operation_owned
                && outcome.local_closed
                && outcome.remote_confirmed
                && gate
                    .entries
                    .get(id)
                    .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                gate.entries.remove(id);
                if !gate
                    .entries
                    .values()
                    .any(|current| current.app_id == entry.app_id)
                {
                    gate.blocked_apps.remove(&entry.app_id);
                }
            }
            outcomes.push(outcome);
        }
        outcomes
    }

    /// Break retained runner/Service cycles after shutdown. Bridge must first
    /// persist these exact pending IDs in the ordinary encrypted service state.
    /// This cannot discard an unjoined or unidentified child. No listener is
    /// reopened, and the admission gate remains permanently stopped.
    pub(super) fn release_after_shutdown(
        &self,
        durably_recorded_forward_ids: &HashSet<String>,
    ) -> Result<(), String> {
        let mut gate = self.lock_gate();
        if gate.poisoned {
            return Err("persistent admission poisoned".into());
        }
        if !gate.stopping {
            return Err("persistent forward admission is not stopped".into());
        }
        for entry in gate.entries.values() {
            if entry.operation_owned
                && !entry
                    .close_receipt_durable
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err("persistent operation close receipt is not durable".into());
            }
            let worker = entry
                .worker
                .try_lock()
                .map_err(|_| "persistent forward join is still in progress".to_string())?;
            if worker.is_some() {
                return Err("persistent forward worker has not been joined".into());
            }
            let state = entry.lock_state();
            if !state.listener_closed
                || state.record.active_connections != 0
                || state.untracked_cleanup != 0
                || state.pending.values().any(|child| {
                    !child.local_closed || !durably_recorded_forward_ids.contains(&child.forward_id)
                })
            {
                return Err("persistent forward cleanup is not safely retained".into());
            }
        }
        gate.entries.clear();
        gate.blocked_apps.clear();
        Ok(())
    }
}

impl EntryState {
    fn mark_integrity_error(&mut self, error: &'static str) {
        let error = *self.integrity_error.get_or_insert(error);
        // Interrupted accounting cannot prove that every child was recorded.
        // This sticky debt is never cleared by later successful settlements.
        self.untracked_cleanup = self.untracked_cleanup.max(1);
        self.record.state = PersistentForwardState::CleanupPending;
        self.record.last_error = Some(error.into());
    }
}

impl Entry {
    fn lock_state(&self) -> MutexGuard<'_, EntryState> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                // Wake the original listener and children before recovering
                // their accounting. Never replace it or discard their handles.
                self.stop.send_replace(true);
                let mut state = poisoned.into_inner();
                state.mark_integrity_error("persistent state poisoned");
                state
            }
        };
        // Listeners must fence admission even before any registry API observes
        // poison. Inspect only the poison flag: never take the registry lock
        // under EntryState, which would reverse cleanup's lock order.
        let registry_error = match self.registry.upgrade() {
            Some(gate) if gate.is_poisoned() => Some("persistent admission poisoned"),
            Some(_) => None,
            None => Some("original persistent registry is unavailable"),
        };
        if let Some(error) = registry_error {
            self.stop.send_replace(true);
            state.mark_integrity_error(error);
        }
        state
    }

    fn snapshot(&self) -> PersistentForwardRecord {
        let state = self.lock_state();
        let mut record = state.record.clone();
        if let Some(error) = state.integrity_error {
            record.state = PersistentForwardState::CleanupPending;
            record.last_error = Some(error.into());
        }
        record.pending_cleanup_connections = state.pending.len() as u32;
        record.untracked_cleanup_connections = state.untracked_cleanup;
        record
    }

    fn request_stop(&self) {
        // This remains observable even if all receivers have gone.
        self.stop.send_replace(true);
        let mut state = self.lock_state();
        if state.integrity_error.is_none() {
            state.record.state = PersistentForwardState::Closing;
        }
    }

    async fn close(&self) -> PersistentForwardCloseOutcome {
        let _serial = self.close_serial.lock().await;
        {
            let mut worker = self.worker.lock().await;
            if let Some(task) = worker.as_mut() {
                if task.await.is_err() {
                    let mut state = self.lock_state();
                    state.untracked_cleanup = state.untracked_cleanup.saturating_add(1);
                    state.record.last_error =
                        Some("listener worker did not report owned cleanup".into());
                }
                worker.take();
            }
        }
        let pending: Vec<_> = self.lock_state().pending.keys().cloned().collect();
        // All bounded settlement queries run together. Serial three-second
        // deadlines would otherwise accumulate to 96 seconds per listener.
        // Cancelled IPC leaves every unresolved identity retained; retry never
        // opens another connection or drops a worker's ownership.
        let settles: Vec<Work<'_, _>> = pending
            .into_iter()
            .map(|id| {
                Box::pin(async move {
                    // Record each completed result before yielding again, even when a
                    // sibling is pending. A cancelled aggregate cannot lose an ACK
                    // whose controlled owner was retired by successful settlement.
                    match self.runner.settle(&id).await {
                        Ok(()) => {
                            self.lock_state().pending.remove(&id);
                        }
                        Err(error) => {
                            self.lock_state().record.last_error = Some(error);
                        }
                    }
                }) as Work<'_, _>
            })
            .collect();
        join_cleanup_queries(settles).await;
        self.close_outcome()
    }

    // Only called after close has joined the retained listener handle. This
    // also refreshes an outcome when registry poison is discovered afterward.
    fn close_outcome(&self) -> PersistentForwardCloseOutcome {
        let mut state = self.lock_state();
        if let Some(error) = state.integrity_error {
            state.mark_integrity_error(error);
        }
        let local_closed = state.listener_closed
            && state.untracked_cleanup == 0
            && state.pending.values().all(|child| child.local_closed);
        let remote_confirmed = state.pending.is_empty() && state.untracked_cleanup == 0;
        state.record.state = if local_closed && remote_confirmed {
            PersistentForwardState::Closed
        } else {
            PersistentForwardState::CleanupPending
        };
        let mut pending_connections: Vec<_> = state.pending.values().cloned().collect();
        pending_connections.sort_by(|left, right| left.forward_id.cmp(&right.forward_id));
        PersistentForwardCloseOutcome {
            forward_id: state.record.id.clone(),
            local_closed,
            remote_confirmed,
            pending_connections,
            untracked_cleanup_connections: state.untracked_cleanup,
            last_error: state.record.last_error.clone(),
        }
    }

    fn complete_child(&self, result: Result<CompletedChild, tokio::task::JoinError>) {
        let mut fatal;
        {
            let mut state = self.lock_state();
            state.record.active_connections = state.record.active_connections.saturating_sub(1);
            match result {
                Ok(child) => {
                    let outcome = child.outcome;
                    if state.children.len() == MAX_CHILD_OBSERVATIONS {
                        state.children.pop_front();
                        state.evicted_observations = state.evicted_observations.saturating_add(1);
                    }
                    state.children.push_back(PersistentTcpChildObservation {
                        accepted_ordinal: child.accepted_ordinal,
                        socket_local: child.socket_local,
                        socket_remote: child.socket_remote,
                        transport: outcome.transport,
                        local_closed: outcome.local_closed,
                        remote_confirmed: outcome.remote_confirmed,
                        had_error: outcome.error.is_some(),
                    });
                    fatal = matches!(
                        outcome.failure_kind,
                        Some(
                            PersistentStreamFailure::Denied | PersistentStreamFailure::Unsupported
                        )
                    );
                    if let Some(error) = outcome.error {
                        state.record.last_error = Some(error);
                    }
                    if !outcome.local_closed || !outcome.remote_confirmed {
                        if outcome.forward_id.is_empty() || outcome.session_id.is_empty() {
                            state.untracked_cleanup = state.untracked_cleanup.saturating_add(1);
                            fatal = true;
                        } else if state.pending.contains_key(&outcome.forward_id) {
                            // A duplicate controlled-owner identity cannot be
                            // allowed to overwrite another stream's debt.
                            state.untracked_cleanup = state.untracked_cleanup.saturating_add(1);
                            state.record.last_error =
                                Some("connection cleanup identity was reused".into());
                            fatal = true;
                        } else {
                            state.pending.insert(
                                outcome.forward_id.clone(),
                                PersistentForwardPendingConnection {
                                    forward_id: outcome.forward_id,
                                    session_id: outcome.session_id,
                                    local_closed: outcome.local_closed,
                                },
                            );
                        }
                    }
                }
                Err(_) => {
                    state.missing_child_observations =
                        state.missing_child_observations.saturating_add(1);
                    state.untracked_cleanup = state.untracked_cleanup.saturating_add(1);
                    state.record.last_error =
                        Some("connection worker did not report owned cleanup".into());
                    fatal = true;
                }
            }
        }
        if fatal {
            self.request_stop();
        }
    }
}

async fn run_listener(entry: Arc<Entry>, listener: TcpListener, mut stop: watch::Receiver<bool>) {
    let mut children = JoinSet::new();
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { break; }
            }
            child = children.join_next(), if !children.is_empty() => {
                if let Some(child) = child { entry.complete_child(child); }
            }
            accepted = listener.accept() => {
                let (socket, remote) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        entry.lock_state().record.last_error = Some(format!("local TCP accept failed: {error}"));
                        break;
                    }
                };
                // Observe the real accepted socket before taking EntryState;
                // no network query or await belongs under that cleanup lock.
                let socket_local = socket.local_addr().ok().map(|value| value.to_string());
                let socket_remote = remote.to_string();
                let mut state = entry.lock_state();
                // Lock + latest stop value serialize admission against a stop
                // sender. Even a just-admitted child sees true before its ACL
                // or remote setup; its runner must honor that initial value.
                if *stop.borrow() || children.len() + state.pending.len() + state.untracked_cleanup as usize >= MAX_CONNECTIONS {
                    drop(socket);
                    continue;
                }
                state.record.active_connections += 1;
                let accepted_ordinal = state.record.accepted_connections.checked_add(1);
                state.record.accepted_connections = state.record.accepted_connections.saturating_add(1);
                let runner = entry.runner.clone();
                let receiver = stop.clone();
                children.spawn(async move {
                    CompletedChild {
                        accepted_ordinal,
                        socket_local,
                        socket_remote,
                        outcome: runner.run(socket, receiver).await,
                    }
                });
            }
        }
    }
    // No accept socket survives cancellation while child joins/remote ack wait.
    drop(listener);
    entry.request_stop();
    entry.lock_state().listener_closed = true;
    while let Some(child) = children.join_next().await {
        entry.complete_child(child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::{Barrier, mpsc},
        time::timeout,
    };

    enum Mode {
        Echo,
        Hold,
        Panic,
    }
    struct FakeRunner {
        mode: Mode,
        sequence: AtomicUsize,
        entered: mpsc::Sender<usize>,
        pair: Option<Arc<Barrier>>,
        settled: AtomicBool,
        release_after_stop: Option<watch::Receiver<bool>>,
        settle_barrier: Option<Arc<Barrier>>,
    }

    impl StreamRunner for FakeRunner {
        fn run(
            &self,
            mut socket: TcpStream,
            mut stop: watch::Receiver<bool>,
        ) -> Work<'_, PersistentStreamOutcome> {
            Box::pin(async move {
                let id = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
                self.entered.send(id).await.expect("test retains receiver");
                if id <= 2
                    && let Some(pair) = &self.pair
                {
                    pair.wait().await;
                }
                match self.mode {
                    Mode::Panic => panic!("owned observation fixture loses its child result"),
                    Mode::Echo => {
                        let mut input = [0; 4];
                        socket
                            .read_exact(&mut input)
                            .await
                            .expect("four test bytes");
                        socket.write_all(&input).await.expect("echo test bytes");
                    }
                    Mode::Hold => {
                        while !*stop.borrow() {
                            if stop.changed().await.is_err() {
                                break;
                            }
                        }
                        if let Some(mut release) = self.release_after_stop.clone() {
                            self.entered.send(id + 1000).await.unwrap();
                            while !*release.borrow() {
                                if release.changed().await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                socket.shutdown().await.expect("owned socket shutdown");
                drop(socket);
                PersistentStreamOutcome {
                    session_id: format!("session-{id}"),
                    forward_id: format!("child-{id}"),
                    local_closed: true,
                    remote_confirmed: self.settled.load(Ordering::SeqCst),
                    error: None,
                    failure_kind: None,
                    transport: None,
                }
            })
        }

        fn settle<'a>(&'a self, _forward_id: &'a str) -> Work<'a, Result<(), String>> {
            Box::pin(async move {
                if let Some(barrier) = &self.settle_barrier {
                    self.entered.send(10000).await.unwrap();
                    barrier.wait().await;
                }
                if self.settled.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("test remote settlement pending".into())
                }
            })
        }
    }

    fn fixture(
        mode: Mode,
        settled: bool,
        pair: Option<Arc<Barrier>>,
    ) -> (Arc<FakeRunner>, mpsc::Receiver<usize>) {
        let (entered, receiver) = mpsc::channel(MAX_CONNECTIONS);
        (
            Arc::new(FakeRunner {
                mode,
                sequence: AtomicUsize::new(0),
                entered,
                pair,
                settled: AtomicBool::new(settled),
                release_after_stop: None,
                settle_barrier: None,
            }),
            receiver,
        )
    }

    fn open(
        registry: &Registry,
        runner: Arc<FakeRunner>,
        port: u16,
    ) -> Result<PersistentForwardRecord, String> {
        registry.open(
            "test.app".into(),
            Target::Account {
                public_key: "owned-test-account".into(),
            },
            "owned-test-tunnel".into(),
            port,
            runner,
        )
    }

    async fn poisoned_owner_keeps_join_and_cleanup_debt(poison_registry: bool) {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (mut runner, mut entered) = fixture(Mode::Hold, false, None);
            let (release, receiver) = watch::channel(false);
            Arc::get_mut(&mut runner).unwrap().release_after_stop = Some(receiver);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let entry = registry.gate.lock().unwrap().entries[&record.id].clone();
            let mut client = TcpStream::connect((record.host.as_str(), record.port)).await.unwrap();
            assert_eq!(entered.recv().await, Some(1));
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if poison_registry {
                    let _guard = registry.gate.lock().unwrap();
                    panic!("interrupt retained listener accounting");
                } else {
                    let _guard = entry.state.lock().unwrap();
                    panic!("interrupt retained child accounting");
                }
            }));
            assert!(failed.is_err());
            if poison_registry {
                // Reservation is deliberately the first registry call after
                // poison: UDP shares this budget without opening a TCP owner.
                assert!(registry.reserve_listener_permit().is_err());
                assert!(*entry.stop.borrow());
            }
            let observed = registry.get("test.app", &record.id).unwrap();
            assert_eq!(observed.state, PersistentForwardState::CleanupPending);
            assert_eq!(observed.untracked_cleanup_connections, 1);
            assert!(*entry.stop.borrow());
            if poison_registry {
                registry.allow_app("test.app");
                assert!(open(&registry, runner.clone(), 0).is_err());
                assert!(registry.reserve_listener_permit().is_err());
            }
            {
                let closing = registry.close("test.app", &record.id);
                tokio::pin!(closing);
                tokio::select! {
                    result = &mut closing => panic!("lost join while child is still held: {result:?}"),
                    event = entered.recv() => assert_eq!(event, Some(1001)),
                }
                // Cancel this caller, not the original worker or child.
            }
            assert!(entry.worker.try_lock().unwrap().is_some());
            release.send_replace(true);
            let closed = registry.close("test.app", &record.id).await.unwrap();
            assert!(entry.worker.try_lock().unwrap().is_none());
            assert!(!closed.local_closed && !closed.remote_confirmed);
            assert_eq!(closed.untracked_cleanup_connections, 1);
            assert_eq!(closed.pending_connections.len(), 1);
            assert_eq!(closed.pending_connections[0].forward_id, "child-1");
            assert_eq!(closed.pending_connections[0].session_id, "session-1");
            assert_eq!(closed.last_error, observed.last_error);
            let mut byte = [0];
            assert_eq!(client.read(&mut byte).await.unwrap(), 0);
            let rebound = TcpListener::bind((Ipv4Addr::LOCALHOST, record.port)).await.unwrap();
            runner.settled.store(true, Ordering::SeqCst);
            let retried = registry.join_all().await;
            assert_eq!(retried.len(), 1);
            assert!(retried[0].pending_connections.is_empty());
            assert!(!retried[0].local_closed && !retried[0].remote_confirmed);
            assert_eq!(retried[0].untracked_cleanup_connections, 1);
            assert_eq!(retried[0].last_error, observed.last_error);
            assert!(registry.release_after_shutdown(&HashSet::new()).is_err());
            assert_eq!(registry.list("test.app").len(), 1);
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 1);
            drop(rebound);
        }).await.expect("bounded poisoned ownership fixture");
    }

    #[tokio::test]
    async fn poisoned_registry_stops_admission_and_retains_original_joins() {
        poisoned_owner_keeps_join_and_cleanup_debt(true).await;
    }

    #[tokio::test]
    async fn poisoned_registry_rejects_accept_before_any_registry_observation() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (runner, _entered) = fixture(Mode::Hold, false, None);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let entry = registry.gate.lock().unwrap().entries[&record.id].clone();
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = registry.gate.lock().unwrap();
                panic!("interrupt admission before a real incoming connection");
            }));
            assert!(failed.is_err());
            // No registry call or state inspection may trigger recovery before
            // the actual listener has rejected this socket without a runner.
            let mut client = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            assert_eq!(client.read(&mut [0u8; 1]).await.unwrap(), 0);
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 0);
            assert!(entry.worker.try_lock().unwrap().is_some());
            let closed = registry.close("test.app", &record.id).await.unwrap();
            assert!(entry.worker.try_lock().unwrap().is_none());
            assert!(!closed.local_closed && !closed.remote_confirmed);
            assert_eq!(closed.untracked_cleanup_connections, 1);
            assert!(closed.pending_connections.is_empty());
            assert_eq!(registry.list("test.app").len(), 1);
        })
        .await
        .expect("listener must reject poisoned admission without an API observation");
    }

    #[tokio::test]
    async fn poisoned_entry_preserves_child_identity_and_sticky_cleanup_debt() {
        poisoned_owner_keeps_join_and_cleanup_debt(false).await;
    }

    #[tokio::test]
    async fn missing_registry_rejects_accept_and_retains_original_join() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (runner, _entered) = fixture(Mode::Hold, false, None);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let entry = registry.gate.lock().unwrap().entries[&record.id].clone();
            drop(registry);
            let mut client = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            assert_eq!(client.read(&mut [0u8; 1]).await.unwrap(), 0);
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 0);
            assert!(entry.worker.try_lock().unwrap().is_some());
            let closed = entry.close().await;
            assert!(entry.worker.try_lock().unwrap().is_none());
            assert!(!closed.local_closed && !closed.remote_confirmed);
            assert_eq!(closed.untracked_cleanup_connections, 1);
            assert_eq!(
                closed.last_error.as_deref(),
                Some("original persistent registry is unavailable")
            );
        })
        .await
        .expect("missing registry cannot admit a new runner");
    }

    #[tokio::test]
    async fn poison_rejects_an_operation_owners_previously_durable_close() {
        timeout(Duration::from_secs(5), async {
            for poison_registry in [false, true] {
                let registry = Registry::default();
                let (runner, _entered) = fixture(Mode::Hold, true, None);
                let record = registry
                    .open_identified(
                        "test.app".into(),
                        Target::Account {
                            public_key: "owned-test-account".into(),
                        },
                        "owned-test-tunnel".into(),
                        0,
                        runner,
                        "reserved-listener".into(),
                    )
                    .unwrap();
                let entry = registry.gate.lock().unwrap().entries[&record.id].clone();
                let closed = registry
                    .close_retained("test.app", &record.id)
                    .await
                    .unwrap();
                assert!(closed.local_closed && closed.remote_confirmed);
                registry
                    .acknowledge_durable_close("test.app", &record.id, &closed)
                    .unwrap();
                assert!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if poison_registry {
                            let _guard = registry.gate.lock().unwrap();
                            panic!("interrupt registry after a durable close");
                        } else {
                            let _guard = entry.state.lock().unwrap();
                            panic!("interrupt entry after a durable close");
                        }
                    }))
                    .is_err()
                );
                assert!(
                    registry
                        .release_confirmed("test.app", &record.id, &closed)
                        .is_err()
                );
                assert!(entry.worker.try_lock().unwrap().is_none());
                let outcomes = registry.join_all().await;
                assert_eq!(outcomes.len(), 1);
                assert!(!outcomes[0].local_closed && !outcomes[0].remote_confirmed);
                assert_eq!(outcomes[0].untracked_cleanup_connections, 1);
                assert!(registry.release_after_shutdown(&HashSet::new()).is_err());
                assert_eq!(registry.list("test.app").len(), 1);
            }
        })
        .await
        .expect("bounded stale durable receipt fixture");
    }

    #[tokio::test]
    async fn tcp_and_udp_reservations_share_one_listener_budget() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let mut udp = (0..MAX_LISTENERS - 1)
                .map(|_| registry.reserve_listener_permit().unwrap())
                .collect::<Vec<_>>();
            let (runner, _entered) = fixture(Mode::Echo, true, None);
            let actual = open(&registry, runner.clone(), 0).unwrap();
            assert!(registry.reserve_listener_permit().is_err());
            assert!(open(&registry, runner, 0).is_err());
            let closed = registry.close("test.app", &actual.id).await.unwrap();
            assert!(closed.local_closed && closed.remote_confirmed);
            udp.push(registry.reserve_listener_permit().unwrap());
            assert!(registry.reserve_listener_permit().is_err());
            drop(udp);
            assert_eq!(registry.listener_budget.available_permits(), MAX_LISTENERS);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn persistent_listener_two_overlapping_connections_then_third() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let pair = Arc::new(Barrier::new(3));
            let (runner, mut entered) = fixture(Mode::Echo, true, Some(pair.clone()));
            let record = open(&registry, runner.clone(), 0).unwrap();
            let mut first = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            let mut second = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            let one = entered.recv().await.unwrap();
            let two = entered.recv().await.unwrap();
            assert_ne!(one, two);
            let first_tuple = (
                first.peer_addr().unwrap().to_string(),
                first.local_addr().unwrap().to_string(),
            );
            let second_tuple = (
                second.peer_addr().unwrap().to_string(),
                second.local_addr().unwrap().to_string(),
            );
            let before = registry
                .observations("test.app", &record.id, "account", "provider")
                .unwrap();
            assert!(before.children.is_empty());
            assert!(
                registry
                    .observations("another.app", &record.id, "account", "provider")
                    .is_none()
            );
            assert_eq!(registry.list("test.app")[0].active_connections, 2);
            pair.wait().await;
            first.write_all(b"ONE!").await.unwrap();
            second.write_all(b"TWO!").await.unwrap();
            let mut bytes = Vec::new();
            first.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"ONE!");
            bytes.clear();
            second.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"TWO!");
            let mut third = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            let third_tuple = (
                third.peer_addr().unwrap().to_string(),
                third.local_addr().unwrap().to_string(),
            );
            third.write_all(b"THR!").await.unwrap();
            bytes.clear();
            third.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"THR!");
            let observations = loop {
                let observed = registry
                    .observations("test.app", &record.id, "account", "provider")
                    .unwrap();
                if observed.children.len() == 3 {
                    break observed;
                }
                tokio::task::yield_now().await;
            };
            assert_eq!(observations.active_connections, 0);
            assert_eq!(observations.evicted_observations, 0);
            assert_eq!(observations.missing_child_observations, 0);
            for tuple in [first_tuple, second_tuple, third_tuple] {
                assert_eq!(
                    observations
                        .children
                        .iter()
                        .filter(|row| {
                            row.socket_local.as_deref() == Some(tuple.0.as_str())
                                && row.socket_remote == tuple.1
                        })
                        .count(),
                    1
                );
            }
            let mut ordinals: Vec<_> = observations
                .children
                .iter()
                .map(|row| row.accepted_ordinal)
                .collect();
            ordinals.sort();
            assert_eq!(ordinals, [Some(1), Some(2), Some(3)]);
            // This fixture joins real local sockets but does not authenticate a
            // Provider transport; it must not invent bridge observations.
            assert!(
                observations
                    .children
                    .iter()
                    .all(|row| row.transport.is_none()
                        && row.local_closed
                        && row.remote_confirmed
                        && !row.had_error)
            );
            let result = registry.close("test.app", &record.id).await.unwrap();
            assert!(result.local_closed && result.remote_confirmed);
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 3);
            assert!(registry.list("test.app").is_empty());
            assert!(
                registry
                    .observations("test.app", &record.id, "account", "provider")
                    .is_none()
            );
        })
        .await
        .expect("bounded listener test");
    }

    #[tokio::test]
    async fn requested_port_collision_creates_no_worker_or_session() {
        let registry = Registry::default();
        let blocker = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = blocker.local_addr().unwrap().port();
        let (runner, _entered) = fixture(Mode::Hold, true, None);
        assert!(open(&registry, runner.clone(), port).is_err());
        assert_eq!(runner.sequence.load(Ordering::SeqCst), 0);
        assert!(registry.list("test.app").is_empty());
    }

    #[tokio::test]
    async fn child_history_is_bounded_without_changing_close_or_overflow_authority() {
        timeout(Duration::from_secs(10), async {
            let registry = Registry::default();
            let (runner, mut entered) = fixture(Mode::Echo, true, None);
            let record = open(&registry, runner, 0).unwrap();
            for _ in 0..MAX_CHILD_OBSERVATIONS + 1 {
                let mut socket = TcpStream::connect((record.host.as_str(), record.port))
                    .await
                    .unwrap();
                entered.recv().await.unwrap();
                socket.write_all(b"DATA").await.unwrap();
                let mut bytes = Vec::new();
                socket.read_to_end(&mut bytes).await.unwrap();
                assert_eq!(bytes, b"DATA");
                while registry
                    .get("test.app", &record.id)
                    .unwrap()
                    .active_connections
                    != 0
                {
                    tokio::task::yield_now().await;
                }
            }
            let history = registry
                .observations("test.app", &record.id, "account", "provider")
                .unwrap();
            assert_eq!(history.children.len(), MAX_CHILD_OBSERVATIONS);
            assert_eq!(history.evicted_observations, 1);
            assert_eq!(history.children.first().unwrap().accepted_ordinal, Some(2));
            assert_eq!(history.children.last().unwrap().accepted_ordinal, Some(33));
            // Only the synthetic diagnostic counter reaches overflow; the next
            // real accepted socket still follows the ordinary runner and join.
            registry
                .gate
                .lock()
                .unwrap()
                .entries
                .get(&record.id)
                .unwrap()
                .state
                .lock()
                .unwrap()
                .record
                .accepted_connections = u64::MAX;
            let mut socket = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            entered.recv().await.unwrap();
            socket.write_all(b"LAST").await.unwrap();
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"LAST");
            let history = loop {
                let history = registry
                    .observations("test.app", &record.id, "account", "provider")
                    .unwrap();
                if history.evicted_observations == 2 {
                    break history;
                }
                tokio::task::yield_now().await;
            };
            assert_eq!(history.accepted_connections, u64::MAX);
            assert_eq!(history.children.last().unwrap().accepted_ordinal, None);
            assert_eq!(history.missing_child_observations, 0);
            let closed = registry.close("test.app", &record.id).await.unwrap();
            assert!(closed.local_closed && closed.remote_confirmed);
            assert!(
                registry
                    .observations("test.app", &record.id, "account", "provider")
                    .is_none()
            );
        })
        .await
        .expect("bounded child history fixture");
    }

    #[tokio::test]
    async fn lost_child_result_is_missing_evidence_and_retains_cleanup_debt() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (runner, mut entered) = fixture(Mode::Panic, true, None);
            let record = open(&registry, runner, 0).unwrap();
            let socket = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            entered.recv().await.unwrap();
            let (closed, captured) = registry
                .close_retained_with_observations("test.app", &record.id, "account", "provider")
                .await
                .unwrap();
            assert!(
                captured.is_none(),
                "unknown child join must not yield Close evidence"
            );
            assert!(!closed.remote_confirmed);
            assert_eq!(closed.untracked_cleanup_connections, 1);
            let observed = registry
                .observations("test.app", &record.id, "account", "provider")
                .unwrap();
            assert!(observed.children.is_empty());
            assert_eq!(observed.missing_child_observations, 1);
            assert_eq!(observed.evicted_observations, 0);
            // The actual listener task was joined; unknown child cleanup is
            // deliberately not converted into a successful remote receipt.
            let entry = registry
                .gate
                .lock()
                .unwrap()
                .entries
                .get(&record.id)
                .unwrap()
                .clone();
            assert!(entry.worker.lock().await.is_none());
            drop(socket);
        })
        .await
        .expect("bounded missing child fixture");
    }

    #[tokio::test]
    async fn close_joins_active_children_preserves_remote_debt_and_caller_ownership() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (runner, mut entered) = fixture(Mode::Hold, false, None);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let mut first = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            let mut second = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            entered.recv().await.unwrap();
            entered.recv().await.unwrap();
            assert!(registry.list("another.app").is_empty());
            assert!(registry.close("another.app", &record.id).await.is_err());
            assert_eq!(
                registry.list("test.app")[0].state,
                PersistentForwardState::Listening
            );
            let (result, captured) = registry
                .close_retained_with_observations("test.app", &record.id, "account", "provider")
                .await
                .unwrap();
            let captured = captured.expect("actual joined children captured before release");
            assert_eq!(captured.children.len(), 2);
            assert_eq!(captured.active_connections, 0);
            assert!(
                captured
                    .children
                    .iter()
                    .all(|child| child.local_closed && !child.remote_confirmed)
            );
            assert!(result.local_closed);
            assert!(!result.remote_confirmed);
            assert_eq!(result.pending_connections.len(), 2);
            assert_ne!(
                result.pending_connections[0].forward_id,
                result.pending_connections[1].forward_id
            );
            assert_eq!(
                registry.list("test.app")[0].state,
                PersistentForwardState::CleanupPending
            );
            let mut byte = [0];
            assert_eq!(first.read(&mut byte).await.unwrap(), 0);
            assert_eq!(second.read(&mut byte).await.unwrap(), 0);
            // The listening socket is dropped even while remote debt remains.
            let rebound = TcpListener::bind((Ipv4Addr::LOCALHOST, record.port))
                .await
                .unwrap();
            runner.settled.store(true, Ordering::SeqCst);
            let closed = registry.close("test.app", &record.id).await.unwrap();
            assert!(closed.local_closed && closed.remote_confirmed);
            assert!(closed.pending_connections.is_empty());
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 2);
            assert!(registry.list("test.app").is_empty());
            drop(rebound);
        })
        .await
        .expect("bounded close test");
    }

    #[tokio::test]
    async fn app_stop_closes_admission_and_provider_join_is_explicit() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (runner, mut entered) = fixture(Mode::Hold, true, None);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let _client = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            entered.recv().await.unwrap();
            registry.stop_app("test.app");
            assert!(open(&registry, runner.clone(), 0).is_err());
            registry.allow_app("test.app");
            // Re-registration permits NEW listeners, but the old stop signal
            // remains irreversible for its exact worker and accepted socket.
            let old = registry.close("test.app", &record.id).await.unwrap();
            assert!(old.local_closed && old.remote_confirmed);
            assert!(
                TcpStream::connect((record.host.as_str(), record.port))
                    .await
                    .is_err()
            );
            let new = open(&registry, runner.clone(), 0).unwrap();
            assert_ne!(new.id, record.id);
            let results = registry.join_all().await;
            assert_eq!(results.len(), 1);
            assert!(results[0].local_closed && results[0].remote_confirmed);
            registry.allow_app("test.app");
            assert!(
                open(&registry, runner, 0).is_err(),
                "provider stop cannot be reopened by app admission"
            );
        })
        .await
        .expect("bounded stop test");
    }

    #[tokio::test]
    async fn cancelled_close_keeps_worker_owned_and_retry_joins_same_child() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (mut runner, mut entered) = fixture(Mode::Hold, true, None);
            let (release, receiver) = watch::channel(false);
            Arc::get_mut(&mut runner).unwrap().release_after_stop = Some(receiver);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let mut client = TcpStream::connect((record.host.as_str(), record.port)).await.unwrap();
            assert_eq!(entered.recv().await, Some(1));
            {
                let first_close = registry.close("test.app", &record.id);
                tokio::pin!(first_close);
                tokio::select! {
                    outcome = &mut first_close => panic!("close completed before child join: {outcome:?}"),
                    value = entered.recv() => assert_eq!(value, Some(1001)),
                }
                // Drop the close request future while its worker is still
                // waiting for the child's ordinary completion.
            }
            assert_eq!(registry.list("test.app")[0].active_connections, 1);
            release.send_replace(true);
            let result = registry.close("test.app", &record.id).await.unwrap();
            assert!(result.local_closed && result.remote_confirmed);
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 1);
            let mut byte = [0];
            assert_eq!(client.read(&mut byte).await.unwrap(), 0);
            assert!(registry.list("test.app").is_empty());
        }).await.expect("bounded cancelled close test");
    }

    #[tokio::test]
    async fn shutdown_release_requires_every_pending_identity_and_local_join() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (runner, mut entered) = fixture(Mode::Hold, false, None);
            let record = open(&registry, runner.clone(), 0).unwrap();
            let _client = TcpStream::connect((record.host.as_str(), record.port))
                .await
                .unwrap();
            entered.recv().await.unwrap();
            assert!(registry.release_after_shutdown(&HashSet::new()).is_err());
            let report = registry.join_all().await;
            assert!(report[0].local_closed && !report[0].remote_confirmed);
            assert!(registry.release_after_shutdown(&HashSet::new()).is_err());
            assert_eq!(registry.list("test.app").len(), 1);
            let saved_ids = report[0]
                .pending_connections
                .iter()
                .map(|child| child.forward_id.clone())
                .collect();
            registry.release_after_shutdown(&saved_ids).unwrap();
            assert!(registry.list("test.app").is_empty());
            assert!(open(&registry, runner, 0).is_err());
            // This tests identity retention, not persistence. The bridge's
            // storage transaction must establish saved_ids before this call.
        })
        .await
        .expect("bounded shutdown release test");
    }

    #[tokio::test]
    async fn shutdown_settles_children_and_listeners_concurrently() {
        timeout(Duration::from_secs(5), async {
            let registry = Registry::default();
            let (mut runner, mut entered) = fixture(Mode::Hold, false, None);
            // Two listeners, each with two pending children. All four settle
            // calls must enter before any can finish: serial inner OR outer
            // close loops deadlock and fail this bounded test.
            let barrier = Arc::new(Barrier::new(5));
            Arc::get_mut(&mut runner).unwrap().settle_barrier = Some(barrier.clone());
            let mut clients = Vec::new();
            for _ in 0..2 {
                let record = open(&registry, runner.clone(), 0).unwrap();
                for _ in 0..2 {
                    clients.push(TcpStream::connect((record.host.as_str(), record.port)).await.unwrap());
                }
            }
            for _ in 0..4 { assert!(entered.recv().await.unwrap() < 10000); }
            let closing = registry.join_all();
            tokio::pin!(closing);
            tokio::select! {
                report = &mut closing => panic!("closed before fake settlement release: {report:?}"),
                _ = async {
                    for _ in 0..4 { assert_eq!(entered.recv().await, Some(10000)); }
                    runner.settled.store(true, Ordering::SeqCst);
                    barrier.wait().await;
                } => {}
            }
            let report = closing.await;
            assert_eq!(report.len(), 2);
            assert!(report.iter().all(|result| result.local_closed && result.remote_confirmed));
            assert_eq!(runner.sequence.load(Ordering::SeqCst), 4);
            assert!(registry.list("test.app").is_empty());
            for mut client in clients {
                let mut byte = [0];
                assert_eq!(client.read(&mut byte).await.unwrap(), 0);
            }
        }).await.expect("bounded concurrent cleanup test");
    }
}
