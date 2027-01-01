//! PRIVATE CANDIDATE: generic TCP socket sessions; never terminal-process ownership.
use super::controlled_io::WireData;
use super::persistent_tcp::{PersistentStreamFailure, PersistentStreamOutcome, StreamRunner, Work};
use super::tcp_v2::SocketJoin;
use super::*;
use centeral_sdk::protocol::{
    ConnectionRoute, PersistentForwardCloseOutcome, PersistentForwardRecord,
    PersistentTcpChildTransport, PersistentTcpRouteAvailability, PersistentTcpRouteSnapshot,
    SelectedLocalCandidate, TransportSocketObservation, TunnelEndpointProtocol,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};

#[path="tcp_v2_bridge_keyboard.rs"]
mod keyboard;
const PROTOCOL: &str = "centeral.tunnel.tcp.v2";
const MAX_OWNERS: usize = 1024;
const ADMISSION: Duration = Duration::from_secs(20);
const SETTLEMENT: Duration = Duration::from_secs(3);
const WINDOW_KEY: &str = "centeral.tcp_window_v1";
// At most sixteen upgraded owners. Each reserves a conservative 3 MiB for
// bounded plaintext queues and transient encoding copies (48 MiB per Provider).
// Network frame credits remain separate. No wait or eviction to obtain credit.
const WINDOW_OWNERS: usize = 16;
struct WindowBudget(Arc<tokio::sync::Semaphore>);
impl Default for WindowBudget {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::Semaphore::new(WINDOW_OWNERS)))
    }
}

fn offered_window(session: &SessionRecord) -> Result<Option<usize>, String> {
    match session.metadata.get(WINDOW_KEY) {
        None => Ok(None),
        Some(value) => match value.parse::<usize>() {
            Ok(window)
                if (1..=super::controlled_io::MAX_TCP_WINDOW).contains(&window)
                    && value == &window.to_string() =>
            {
                Ok(Some(window))
            }
            _ => Err("invalid TCP window offer".into()),
        },
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RejectKind {
    Transient,
    Denied,
    Unsupported,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum WireEvent {
    Request {
        session: SessionRecord,
    },
    Ready {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<usize>,
    },
    Data {
        data: WireData,
    },
    Abort {},
    AckJoined {},
    Joined {
        outcome: SocketJoin,
    },
    Rejected {
        reason: RejectKind,
        message: String,
        outcome: SocketJoin,
    },
}

/// Conservative durable record is committed BEFORE contacting the peer or
/// opening the destination socket. Process disappearance never confirms it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Stored {
    session: SessionRecord,
    generation: String,
    forward_id: Option<String>,
    account: String,
    device: String,
    initiated_here: bool,
    #[serde(default,skip_serializing_if="Option::is_none")]
    keyboard_owner: Option<super::local_integration::KeyboardForwardOwner>,
    #[serde(default = "remote_may_own_default")]
    remote_may_own_socket: bool,
    #[serde(default)]
    peer_received_local_join: bool,
    #[serde(default)]
    listener_released: bool,
    local: Option<SocketJoin>,
    remote: Option<SocketJoin>,
}
fn remote_may_own_default() -> bool {
    true
}
impl Stored {
    fn reclaimable(&self) -> bool {
        self.confirmed()
            && (!self.remote_may_own_socket || self.peer_received_local_join)
            && (!self.initiated_here || self.listener_released)
    }
    fn confirmed(&self) -> bool {
        self.local.as_ref().is_some_and(SocketJoin::confirms_join)
            && (!self.remote_may_own_socket
                || self.remote.as_ref().is_some_and(SocketJoin::confirms_join))
    }
}

pub(super) fn valid_stored_records(records: &BTreeMap<String, Stored>) -> bool {
    records.len() <= MAX_OWNERS
        && records.iter().all(|(id, stored)| {
            id == &stored.session.id
                && valid_session_record_shape(&stored.session.owner_app, &stored.session)
                && stored.session.protocol == PROTOCOL
                && stored.session.transport == SessionTransport::ReliableStream
                && !stored.generation.is_empty()
                && stored.generation.len() <= MAX_SESSION_ID_BYTES
                && validate_public_key(&stored.account).is_ok()
                && validate_public_key(&stored.device).is_ok()
                && stored.keyboard_owner.as_ref().is_none_or(|typed|
                    stored.initiated_here && stored.forward_id.is_none()
                        && typed.matches_durable_record(&stored.session,&stored.account,&stored.device))
                && stored
                    .forward_id
                    .as_ref()
                    .is_none_or(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID_BYTES)
                && [stored.local.as_ref(), stored.remote.as_ref()]
                    .into_iter()
                    .flatten()
                    .all(|join| {
                        join.io_error
                            .as_ref()
                            .is_none_or(|error| error.len() <= 1024)
                    })
        })
}

fn principal_still_trusted(state: &ServiceState, stored: &Stored) -> bool {
    if stored.account == state.local_public_key {
        state
            .devices
            .iter()
            .any(|device| device.id == stored.device && !device.revoked)
    } else {
        state.people.iter().any(|person| {
            person.public_key == stored.account && person.status == ConnectionStatus::Connected
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Binding {
    peer: [u8; 32],
    generation: u64,
}
struct Owner {
    #[cfg(test)]
    timing: std::sync::OnceLock<timing::Observer>,
    stored: Stored,
    binding: Binding,
    endpoint: Option<TunnelRecord>,
    incoming: mpsc::Sender<WireData>,
    stop: watch::Sender<bool>,
    ready: watch::Sender<Option<Result<(), (RejectKind, String)>>>,
    local: watch::Sender<Option<SocketJoin>>,
    remote: watch::Sender<Option<SocketJoin>>,
    request_attempted: AtomicBool,
    peer_received_local_join: AtomicBool,
    listener_released: AtomicBool,
    local_persisted: AtomicBool,
    admission: Mutex<()>,
    window: AtomicUsize,
    // Keep the reservation after a Ready downgrade until the original pumps
    // and receiver are gone. Replay metadata alone does not retain credit.
    window_permit: std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
}
impl Owner {
    fn new(
        stored: Stored,
        binding: Binding,
        endpoint: Option<TunnelRecord>,
    ) -> (Arc<Self>, mpsc::Receiver<WireData>) {
        Self::with_window(stored, binding, endpoint, None)
    }
    fn with_window(
        stored: Stored,
        binding: Binding,
        endpoint: Option<TunnelRecord>,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> (Arc<Self>, mpsc::Receiver<WireData>) {
        let attempted = stored.remote_may_own_socket;
        let peer_received = stored.peer_received_local_join;
        let listener_released = stored.listener_released;
        let local_persisted = stored.local.as_ref().is_some_and(SocketJoin::confirms_join);
        let initial_local = stored.local.clone();
        let initial_remote = stored.remote.clone();
        let capacity = if permit.is_some() {
            super::tcp_v2::WINDOW_WIRE_QUEUE_CAPACITY
        } else {
            super::tcp_v2::WIRE_QUEUE_CAPACITY
        };
        let (incoming, receiver) = mpsc::channel(capacity);
        let (stop, _) = watch::channel(false);
        let (ready, _) = watch::channel(None);
        let (local, _) = watch::channel(initial_local);
        let (remote, _) = watch::channel(initial_remote);
        (
            Arc::new(Self {
                #[cfg(test)]
                timing: std::sync::OnceLock::new(),
                stored,
                binding,
                endpoint,
                incoming,
                stop,
                ready,
                local,
                remote,
                request_attempted: AtomicBool::new(attempted),
                peer_received_local_join: AtomicBool::new(peer_received),
                listener_released: AtomicBool::new(listener_released),
                local_persisted: AtomicBool::new(local_persisted),
                admission: Mutex::new(()),
                window: AtomicUsize::new(1),
                window_permit: std::sync::Mutex::new(permit),
            }),
            receiver,
        )
    }
    fn stop(&self) {
        self.stop.send_replace(true);
    }
    fn has_window_reservation(&self) -> bool {
        self.window_permit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }
    // The caller must first drop the original incoming receiver and both pumps.
    // Replay-cache ownership may survive; it must not pin inactive buffer credit.
    fn release_window(&self) {
        drop(
            self.window_permit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(),
        );
    }
    fn accept_ready(&self, selected: Option<usize>, supported: bool) -> Result<(), String> {
        let offer = offered_window(&self.stored.session)?;
        let window = selected.unwrap_or(1);
        if !(1..=offer.unwrap_or(1)).contains(&window)
            || (selected.is_some() && (!supported || offer.is_none()))
        {
            return Err("TCP readiness changed its negotiated window".into());
        }
        let mut conflict = false;
        self.ready.send_if_modified(|ready| {
            if ready.is_none() {
                if window > 1 && !self.has_window_reservation() {
                    conflict = true;
                    return false;
                }
                self.window.store(window, Ordering::Release);
                *ready = Some(Ok(()));
                true
            } else {
                conflict =
                    matches!(ready, Some(Ok(()))) && self.window.load(Ordering::Acquire) != window;
                false
            }
        });
        if conflict {
            Err("TCP readiness changed an active window".into())
        } else {
            Ok(())
        }
    }
    fn reclaimable(&self) -> bool {
        self.confirmed()
            && (!self.request_attempted.load(Ordering::Acquire)
                || self.peer_received_local_join.load(Ordering::Acquire))
            && (!self.stored.initiated_here || self.listener_released.load(Ordering::Acquire))
    }
    fn confirmed(&self) -> bool {
        self.local_persisted.load(Ordering::Acquire)
            && self
                .local
                .borrow()
                .as_ref()
                .is_some_and(SocketJoin::confirms_join)
            && (!self.request_attempted.load(Ordering::Acquire)
                || self
                    .remote
                    .borrow()
                    .as_ref()
                    .is_some_and(SocketJoin::confirms_join))
    }
    fn matches(&self, app: &str, session: &str, generation: &str, peer: [u8; 32]) -> bool {
        self.stored.session.owner_app == app
            && self.stored.session.id == session
            && self.stored.generation == generation
            && self.binding.peer == peer
    }
}
#[derive(Default)]
struct Tables {
    stopping: bool,
    owners: HashMap<String, Arc<Owner>>,
}
#[derive(Default)]
pub(super) struct Bridge {
    #[cfg(test)]
    timing_enabled: AtomicBool,
    #[cfg(test)]
    keyboard_disclosure_gate: std::sync::Mutex<Option<Arc<keyboard::DisclosureGate>>>,
    pub(super) listeners: super::persistent_tcp::Registry,
    capabilities: super::tcp_v2_capabilities::Capabilities,
    payload_capabilities: super::tcp_v2_capabilities::Capabilities,
    window_capabilities: super::tcp_v2_capabilities::Capabilities,
    window_budget: WindowBudget,
    changed: Notify,
    tables: std::sync::Mutex<Tables>,
    tasks: OwnedServiceTasks,
    restored_pending: std::sync::Mutex<BTreeSet<String>>,
    replays: std::sync::Mutex<HashSet<Binding>>,
}
#[derive(Default)]
pub(super) struct BridgeShutdownReport {
    pub(super) listeners: Vec<PersistentForwardCloseOutcome>,
    pub(super) pending_sessions: Vec<String>,
    pub(super) local_unsettled_sessions: Vec<String>,
    pub(super) cleanup_errors: Vec<String>,
}
impl BridgeShutdownReport {
    pub(super) fn has_local_debt(&self) -> bool {
        !self.cleanup_errors.is_empty()
            || !self.local_unsettled_sessions.is_empty()
            || self.listeners.iter().any(|entry| !entry.local_closed)
    }
    pub(super) fn has_pending(&self) -> bool {
        self.has_local_debt()
            || !self.pending_sessions.is_empty()
            || self
                .listeners
                .iter()
                .any(|entry| !entry.local_closed || !entry.remote_confirmed)
    }
}
impl Bridge {
    #[cfg(test)]
    pub(super) fn enable_timing_for_test(&self) {
        self.timing_enabled.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn timing_snapshot_for_test(&self, app: &str) -> Vec<serde_json::Value> {
        let mut owners = self.owners();
        owners.sort_by(|a, b| a.stored.session.id.cmp(&b.stored.session.id));
        owners
            .into_iter()
            .filter(|owner| owner.stored.session.owner_app == app)
            .filter_map(|owner| {
                owner.timing.get().map(|timing| {
                    serde_json::json!({
                        "session_id": owner.stored.session.id,
                        "initiated_here": owner.stored.initiated_here,
                        "transport_generation": owner.binding.generation,
                        "timings": timing.snapshot(),
                    })
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn observed_capability(&self, peer: &[u8; 32]) -> Option<(u64, bool)> {
        self.capabilities.observed(peer)
    }

    pub(super) fn new(stored: &BTreeMap<String, Stored>) -> Self {
        Self {
            restored_pending: std::sync::Mutex::new(
                stored
                    .iter()
                    .filter(|(_, record)| !record.confirmed())
                    .map(|(id, _)| id.clone())
                    .collect(),
            ),
            ..Self::default()
        }
    }
    fn owners(&self) -> Vec<Arc<Owner>> {
        self.tables
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owners
            .values()
            .cloned()
            .collect()
    }
    fn owner(&self, id: &str) -> Option<Arc<Owner>> {
        self.tables
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owners
            .get(id)
            .cloned()
    }
    fn insert(&self, owner: Arc<Owner>) -> Result<(), String> {
        let mut tables = self.tables.lock().unwrap_or_else(|p| p.into_inner());
        if tables.stopping {
            return Err("Provider is stopping".into());
        }
        // Confirmed owners are bounded replay cache entries; unresolved owners
        // are never evicted to make room for new data streams.
        if tables.owners.len() >= MAX_OWNERS {
            tables.owners.retain(|_, existing| !existing.reclaimable());
        }
        if tables.owners.len() >= MAX_OWNERS {
            return Err("TCP socket owner limit reached; settle pending connections".into());
        }
        if tables.owners.contains_key(&owner.stored.session.id) {
            return Err("TCP socket session ID already owned".into());
        }
        #[cfg(test)]
        if self.timing_enabled.load(Ordering::Acquire) {
            let _ = owner.timing.set(timing::Observer::default());
        }
        tables.owners.insert(owner.stored.session.id.clone(), owner);
        Ok(())
    }
    pub(super) fn hello_payload(&self, peer: [u8; 32], generation: u64, supported: bool) {
        self.payload_capabilities
            .record_authenticated(peer, generation, supported);
    }
    pub(super) fn payload_supported(&self, peer: &[u8; 32], generation: u64) -> bool {
        self.capabilities.supports(peer, generation)
            && self.payload_capabilities.supports(peer, generation)
    }
    pub(super) fn hello(&self, peer: [u8; 32], generation: u64, supported: bool) {
        self.capabilities
            .record_authenticated(peer, generation, supported);
        self.changed.notify_waiters();
    }
    pub(super) fn hello_window(&self, peer: [u8; 32], generation: u64, supported: bool) {
        self.window_capabilities
            .record_authenticated(peer, generation, supported);
    }
    fn window_supported(&self, binding: Binding) -> bool {
        self.capabilities
            .supports(&binding.peer, binding.generation)
            && self
                .window_capabilities
                .supports(&binding.peer, binding.generation)
    }
    fn reserve_window(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.window_budget.0.clone().try_acquire_owned().ok()
    }
    pub(super) fn disconnect(&self, peer: [u8; 32], generation: u64) {
        self.capabilities.disconnect(&peer, generation);
        self.payload_capabilities.disconnect(&peer, generation);
        self.window_capabilities.disconnect(&peer, generation);
        for owner in self.owners() {
            if owner.binding == (Binding { peer, generation }) {
                owner.stop();
            }
        }
        self.changed.notify_waiters();
    }
    pub(super) fn cancel_session(&self, id: &str) {
        if let Some(owner) = self.owner(id) {
            owner.stop();
        }
    }
    pub(super) fn stop_app(&self, app: &str) {
        self.listeners.stop_app(app);
        for owner in self.owners() {
            if owner.stored.session.owner_app == app {
                owner.stop();
            }
        }
    }
    pub(super) fn allow_app(&self, app: &str) {
        self.listeners.allow_app(app);
    }
    pub(super) fn stop_account(&self, account: &str) {
        self.listeners.stop_matching(|target| matches!(target, Target::Account { public_key } | Target::AccountDevice { public_key, .. } if public_key == account));
        for owner in self.owners() {
            if owner.stored.account == account {
                owner.stop();
            }
        }
    }
    pub(super) fn stop_device(&self, device: &str) {
        self.listeners.stop_matching(|target| matches!(target, Target::Device { device_id } | Target::AccountDevice { device_id, .. } if device_id == device));
        for owner in self.owners() {
            if owner.stored.device == device {
                owner.stop();
            }
        }
    }
    pub(super) fn stop_all(&self) {
        {
            let mut tables = self.tables.lock().unwrap_or_else(|p| p.into_inner());
            tables.stopping = true;
            for owner in tables.owners.values() {
                owner.stop();
            }
        }
        self.listeners.stop_all();
        // Retain authenticated capability bindings while shutdown receives
        // Joined/AckJoined; clearing them here would discard its own receipts.
        self.changed.notify_waiters();
    }
    pub(super) async fn join_all(&self) -> BridgeShutdownReport {
        self.join_all_inner(None).await
    }
    pub(super) async fn join_all_for_service(
        &self,
        service: &CenteralService,
    ) -> BridgeShutdownReport {
        if !std::ptr::eq(self, service.tcp_v2.as_ref()) {
            return BridgeShutdownReport {
                cleanup_errors: vec!["TCP cleanup Provider owner changed".into()],
                ..BridgeShutdownReport::default()
            };
        }
        self.join_all_inner(Some(service)).await
    }
    async fn join_all_inner(&self, service: Option<&CenteralService>) -> BridgeShutdownReport {
        self.stop_all();
        let listeners = self.listeners.join_all().await;
        self.tasks.join().await;
        let mut cleanup_errors = Vec::new();
        if let Some(service) = service {
            if let Err(error) = service
                .settle_persistent_forward_operations(&listeners)
                .await
            {
                cleanup_errors.push(error);
            }
            // Actual socket workers have joined. Retry only their retained
            // outcomes against this exact Provider's durable records.
            for owner in self.owners() {
                let local = owner.local.borrow().clone();
                if !owner.local_persisted.load(Ordering::Acquire)
                    && let Some(local) = local.filter(SocketJoin::confirms_join)
                    && let Err(error) = service.tcp_v2_store_join(&owner, true, local).await
                {
                    cleanup_errors.push(error);
                }
            }
        }
        let mut local_unsettled_sessions: Vec<_> = self
            .owners()
            .into_iter()
            .filter(|owner| {
                !owner.local_persisted.load(Ordering::Acquire)
                    || !owner
                        .local
                        .borrow()
                        .as_ref()
                        .is_some_and(SocketJoin::confirms_join)
            })
            .map(|owner| owner.stored.session.id.clone())
            .collect();
        local_unsettled_sessions.sort();
        let mut pending_sessions: Vec<_> = self
            .owners()
            .into_iter()
            .filter(|owner| !owner.confirmed())
            .map(|owner| owner.stored.session.id.clone())
            .collect();
        pending_sessions.extend(
            self.restored_pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .cloned(),
        );
        pending_sessions.sort();
        pending_sessions.dedup();
        let durable_forward_ids = self
            .owners()
            .into_iter()
            .filter_map(|owner| owner.stored.forward_id.clone())
            .collect();
        // A listener's runner is also its exact-owner settlement retry path.
        // Keep it while any current local outcome is absent or not durable.
        if local_unsettled_sessions.is_empty()
            && cleanup_errors.is_empty()
            && let Err(error) = self.listeners.release_after_shutdown(&durable_forward_ids)
        {
            cleanup_errors.push(error);
        }
        let report = BridgeShutdownReport {
            listeners,
            pending_sessions,
            local_unsettled_sessions,
            cleanup_errors,
        };
        if !report.has_pending() {
            self.capabilities.clear();
            self.payload_capabilities.clear();
            self.window_capabilities.clear();
        }
        report
    }
    /// Called only after successful ordinary persistence, while state is held.
    /// No await, network input, or service-state re-lock occurs here.
    pub(super) fn revalidate(&self, state: &ServiceState) {
        self.listeners.stop_invalid(|app, target, _| {
            state.apps.iter().any(|entry| entry.id == app)
                && CenteralService::validate_target(state, target).is_ok()
        });
        for owner in self.owners() {
            let allowed = state
                .apps
                .iter()
                .any(|app| app.id == owner.stored.session.owner_app)
                && principal_still_trusted(state, &owner.stored)
                && if owner.stored.initiated_here {
                    CenteralService::validate_target(state, &owner.stored.session.target).is_ok()
                } else {
                    endpoint_still_allowed(state, &owner.stored, owner.endpoint.as_ref())
                };
            if !allowed {
                owner.stop();
            }
        }
    }
}

fn endpoint_still_allowed(
    state: &ServiceState,
    stored: &Stored,
    expected: Option<&TunnelRecord>,
) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    if !principal_still_trusted(state, stored) {
        return false;
    }
    if !CenteralService::incoming_target_allowed(state, &stored.account, &stored.session.target) {
        return false;
    }
    state.tunnels.iter().any(|tunnel| {
        tunnel.id == expected.id
            && tunnel.owner_app == expected.owner_app
            && tunnel.host == expected.host
            && tunnel.port == expected.port
            && tunnel.transport == TunnelTransport::Tcp
            && tunnel.endpoint_protocol == TunnelEndpointProtocol::Raw
            && (tunnel.allowed.iter().any(|target| match target {
                Target::Account { public_key } => public_key == &stored.account,
                Target::AccountDevice {
                    public_key,
                    device_id,
                } => public_key == &stored.account && device_id == &stored.device,
                Target::Device { device_id } => device_id == &stored.device,
                Target::Group { group_id } => state.groups.iter().any(|group| {
                    group.id == *group_id
                        && unique_group_member_index(group, &stored.account)
                            .ok()
                            .flatten()
                            .is_some()
                }),
            }) || state
                .devices
                .iter()
                .any(|device| device.id == stored.device && !device.revoked))
    })
}
async fn stopped(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() || receiver.changed().await.is_err() {
            return;
        }
    }
}
fn closed(cancelled: bool, error: Option<String>) -> SocketJoin {
    SocketJoin {
        local_joined: true,
        cancelled,
        io_error: error.map(|mut error| {
            while error.len() > 1024 {
                error.pop();
            }
            error
        }),
    }
}
fn transient(error: impl Into<String>) -> (RejectKind, String) {
    (RejectKind::Transient, error.into())
}

struct Runner {
    service: CenteralService,
    app: String,
    target: Target,
    tunnel_id: String,
}
impl StreamRunner for Runner {
    fn run(
        &self,
        socket: TcpStream,
        stop: watch::Receiver<bool>,
    ) -> Work<'_, PersistentStreamOutcome> {
        Box::pin(self.service.run_persistent_tcp_stream(
            self.app.clone(),
            self.target.clone(),
            self.tunnel_id.clone(),
            socket,
            stop,
        ))
    }
    fn settle<'a>(&'a self, forward_id: &'a str) -> Work<'a, Result<(), String>> {
        Box::pin(
            self.service
                .settle_persistent_tcp_stream(&self.app, forward_id),
        )
    }
}
struct ReplayGuard {
    bridge: Arc<Bridge>,
    binding: Binding,
}
fn project_persistent_tcp_route(
    binding: Binding,
    before: Option<u64>,
    observed: Option<crate::net::ConnectionObservation>,
    after: Option<u64>,
    captured_at_ms: u64,
) -> PersistentTcpRouteSnapshot {
    let mut result = PersistentTcpRouteSnapshot {
        captured_at_ms,
        availability: PersistentTcpRouteAvailability::Unavailable,
        route: ConnectionRoute::Unknown,
        route_revision: None,
        remote_endpoint: None,
        selected_local_candidate: None,
        transport_socket: None,
    };
    if before.is_some_and(|generation| generation != binding.generation)
        || after.is_some_and(|generation| generation != binding.generation)
    {
        result.availability = PersistentTcpRouteAvailability::Replaced;
        return result;
    }
    if before != Some(binding.generation) || after != Some(binding.generation) {
        return result;
    }
    let Some(observed) = observed.filter(|observed| {
        observed.peer == binding.peer && observed.generation == binding.generation
    }) else {
        return result;
    };
    result.route = match observed.route {
        crate::net::NetworkRoute::Unknown => ConnectionRoute::Unknown,
        crate::net::NetworkRoute::Direct => ConnectionRoute::Direct,
        crate::net::NetworkRoute::Relayed => ConnectionRoute::Relayed,
    };
    result.availability = if result.route == ConnectionRoute::Unknown {
        PersistentTcpRouteAvailability::Unknown
    } else {
        PersistentTcpRouteAvailability::Observed
    };
    result.route_revision = observed.route_revision;
    result.remote_endpoint = observed.remote_addr.map(|address| address.to_string());
    result.selected_local_candidate =
        observed
            .selected_local_candidate
            .map(|selected| SelectedLocalCandidate {
                endpoint: selected.endpoint.to_string(),
                local_address: selected.local_address.to_string(),
                netmask: selected.netmask.to_string(),
                prefix_len: selected.prefix_len,
                interface_index: selected.interface_index,
                revision: selected.revision,
            });
    result.transport_socket = observed
        .transport_socket
        .map(|socket| TransportSocketObservation {
            local_endpoint: socket.local_addr.to_string(),
            remote_endpoint: socket.remote_addr.to_string(),
            route_revision: socket.revision,
        });
    result
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        self.bridge
            .replays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.binding);
    }
}
impl CenteralService {
    fn persistent_tcp_route_snapshot(&self, binding: Binding) -> PersistentTcpRouteSnapshot {
        let captured_at_ms = unix_millis();
        let Some(network) = &self.network else {
            return project_persistent_tcp_route(binding, None, None, None, captured_at_ms);
        };
        let before = network.connection_generation(&binding.peer);
        let observed = network
            .connection_observations()
            .into_iter()
            .find(|observed| {
                observed.peer == binding.peer && observed.generation == binding.generation
            });
        let after = network.connection_generation(&binding.peer);
        project_persistent_tcp_route(binding, before, observed, after, captured_at_ms)
    }

    /// The operation owner holds registration and state locks, validates the
    /// exact current app/target, and durably reserves forward_id before calling.
    pub(super) fn open_identified_persistent_tcp_forward_locked(
        &self,
        app: &str,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        forward_id: String,
    ) -> Result<PersistentForwardRecord, String> {
        if !validate_resource_id(&tunnel_id) || matches!(target, Target::Group { .. }) {
            return Err("persistent TCP requires one device/account and a valid tunnel ID".into());
        }
        self.tcp_v2.listeners.open_identified(
            app.into(),
            target.clone(),
            tunnel_id.clone(),
            local_port,
            Arc::new(Runner {
                service: self.clone(),
                app: app.into(),
                target,
                tunnel_id,
            }),
            forward_id,
        )
    }

    pub(super) async fn open_persistent_tcp_forward(
        &self,
        app: &str,
        target: Target,
        tunnel_id: String,
        local_port: u16,
    ) -> Result<PersistentForwardRecord, String> {
        let _admission = self.controlled.registration_gate.lock().await;
        if !validate_resource_id(&tunnel_id) || matches!(target, Target::Group { .. }) {
            return Err("persistent TCP requires one device/account and a valid tunnel ID".into());
        }
        let state = self.state.lock().await;
        if !state.apps.iter().any(|entry| entry.id == app) {
            return Err("application is not registered".into());
        }
        Self::validate_target(&state, &target)
            .map_err(|_| "target is not authorized".to_string())?;
        self.tcp_v2.listeners.open(
            app.into(),
            target.clone(),
            tunnel_id.clone(),
            local_port,
            Arc::new(Runner {
                service: self.clone(),
                app: app.into(),
                target,
                tunnel_id,
            }),
        )
    }
    async fn tcp_v2_target(
        &self,
        target: &Target,
        deadline: Instant,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Binding, (RejectKind, String)> {
        loop {
            let changed = self.tcp_v2.changed.notified();
            let state_changed = self.event_notify.notified();
            let peers = {
                let state = self.state.lock().await;
                Self::validate_target(&state, target)
                    .map_err(|_| (RejectKind::Denied, "target is no longer authorized".into()))?;
                self.resolve_target_transports(&state, target)
            };
            let network = self
                .network
                .as_ref()
                .ok_or_else(|| transient("network unavailable"))?;
            if let Some(peer) = peers.first()
                && let Some((generation, supported)) = self.tcp_v2.capabilities.observed(peer)
                && network.is_current_generation(peer, generation)
            {
                return if supported {
                    Ok(Binding {
                        peer: *peer,
                        generation,
                    })
                } else {
                    Err((
                        RejectKind::Unsupported,
                        "selected device does not support persistent TCP; update Centeral".into(),
                    ))
                };
            }
            tokio::select! { biased;
                _ = stopped(stop) => return Err(transient("TCP admission cancelled")),
                _ = tokio::time::sleep_until(deadline) => return Err(transient("TCP admission timed out")),
                _ = changed => {}, _ = state_changed => {},
            }
        }
    }
    fn tcp_v2_cleanup_binding(&self, owner: &Owner) -> Option<Binding> {
        let mapped = self
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&owner.binding.peer)
            .cloned();
        if mapped.as_deref() != Some(owner.stored.account.as_str()) {
            return None;
        }
        let (generation, supported) = self.tcp_v2.capabilities.observed(&owner.binding.peer)?;
        (supported
            && self.network.as_ref().is_some_and(|network| {
                network.is_current_generation(&owner.binding.peer, generation)
            }))
        .then_some(Binding {
            peer: owner.binding.peer,
            generation,
        })
    }
    pub(super) fn replay_tcp_v2_cleanup(&self, peer: [u8; 32], generation: u64) {
        let binding = Binding { peer, generation };
        if self
            .tcp_v2
            .tables
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopping
        {
            return;
        }
        {
            let mut replays = self
                .tcp_v2
                .replays
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if replays.len() >= 32 || !replays.insert(binding) {
                return;
            }
        }
        let service = self.clone();
        let guard = ReplayGuard {
            bridge: self.tcp_v2.clone(),
            binding,
        };
        self.tcp_v2.tasks.spawn(async move {
            let _guard = guard;
            let deadline = Instant::now() + SETTLEMENT;
            let device = hex::encode(peer);
            let records: Vec<_> = service
                .state
                .lock()
                .await
                .tcp_v2_sessions
                .values()
                .filter(|stored| {
                    stored.remote_may_own_socket
                        && stored.device == device
                        && stored.local.as_ref().is_some_and(SocketJoin::confirms_join)
                        && (!stored.peer_received_local_join || stored.remote.is_none())
                })
                .cloned()
                .collect();
            for stored in records {
                if Instant::now() >= deadline {
                    break;
                }
                let (owner, _incoming) = Owner::new(stored, binding, None);
                if service.tcp_v2_cleanup_binding(&owner) != Some(binding) {
                    break;
                }
                let local = owner
                    .local
                    .borrow()
                    .clone()
                    .expect("selected joined record");
                if !matches!(
                    tokio::time::timeout_at(
                        deadline,
                        service.tcp_v2_send(&owner, binding, WireEvent::Joined { outcome: local })
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        });
    }
    async fn tcp_v2_send(
        &self,
        owner: &Owner,
        binding: Binding,
        event: WireEvent,
    ) -> Result<(), String> {
        if owner.stored.keyboard_owner.is_some()
            && (!matches!(&event,WireEvent::Abort{}|WireEvent::Joined{..}|WireEvent::AckJoined{})
                || binding.peer!=owner.binding.peer
                || !self.peer_accounts.read().ok().is_some_and(|accounts|
                    accounts.get(&binding.peer)==Some(&owner.stored.account))) {
            return Err("keyboard forward requires typed live send or exact original cleanup".into());
        }
        #[cfg(test)]
        let timing = match (&event, owner.timing.get()) {
            (
                WireEvent::Data {
                    data: WireData::Payload { sequence, bytes },
                },
                Some(observer),
            ) => Some((observer, *sequence, observer.begin(*sequence, bytes.len()))),
            _ => None,
        };
        let bytes = super::tcp_payload_wire::encode_frame(
            &owner.stored.session.owner_app,
            &owner.stored.session.id,
            &owner.stored.generation,
            event,
            self.tcp_v2
                .payload_supported(&binding.peer, binding.generation),
        )?;
        #[cfg(test)]
        if let Some((observer, _, started)) = timing {
            observer.encoded(started, bytes.len());
        }
        #[cfg(test)]
        let network_started = timing.map(|_| std::time::Instant::now());
        let result = self
            .network
            .as_ref()
            .ok_or_else(|| "network unavailable".to_string())?
            .send_shared_on_generation(binding.peer, binding.generation, Arc::from(bytes))
            .await;
        #[cfg(test)]
        if let Some((observer, sequence, _)) = timing {
            observer.sent(
                sequence,
                network_started.expect("armed payload timing"),
                result.is_ok(),
            );
        }
        result
    }
    async fn tcp_v2_store_new(&self, owner: &Arc<Owner>, negative: bool) -> Result<(), String> {
        if owner.stored.keyboard_owner.is_some() { return Err("keyboard forward requires typed storage".into()); }
        let mut state = self.state.lock().await;
        self.tcp_v2_store_new_locked(&mut state,owner,negative,())
    }
    fn tcp_v2_store_new_locked<G>(&self,state:&mut ServiceState,owner:&Arc<Owner>,negative:bool,
        guard:G)->Result<(),String> {
        if !negative {
            if !state
                .apps
                .iter()
                .any(|app| app.id == owner.stored.session.owner_app)
            {
                return Err("application is no longer registered".into());
            }
            if !principal_still_trusted(&state, &owner.stored) {
                return Err("TCP peer is no longer authorized".into());
            }
            if owner.stored.initiated_here {
                Self::validate_target(&state, &owner.stored.session.target)
                    .map_err(|_| "TCP target authorization changed".to_string())?;
                if !Self::target_session_routes(&state, &owner.stored.session.target)
                    .iter()
                    .any(|route| {
                        route.account_public_key == owner.stored.account
                            && self.session_route_matches_peer(
                                route,
                                &owner.stored.session.target,
                                owner.binding.peer,
                            )
                    })
                {
                    return Err("selected TCP device is no longer authorized".into());
                }
            } else if !endpoint_still_allowed(&state, &owner.stored, owner.endpoint.as_ref()) {
                return Err("TCP tunnel authorization changed".into());
            }
        }
        if !self.network.as_ref().is_some_and(|network| {
            network.is_current_generation(&owner.binding.peer, owner.binding.generation)
        }) {
            return Err("TCP transport generation changed".into());
        }
        if state.tcp_v2_sessions.contains_key(&owner.stored.session.id) {
            return Err("TCP session ID already persisted".into());
        }
        let before_prune =
            (state.tcp_v2_sessions.len() >= MAX_OWNERS).then(|| state.tcp_v2_sessions.clone());
        if state.tcp_v2_sessions.len() >= MAX_OWNERS {
            state
                .tcp_v2_sessions
                .retain(|_, stored| !stored.reclaimable());
        }
        if state.tcp_v2_sessions.len() >= MAX_OWNERS {
            return Err("pending TCP socket record limit reached".into());
        }
        // Runtime admission and durable admission occur while the same service
        // state guard is held as revocation. No remote operation precedes it.
        if let Err(error) = self.tcp_v2.insert(owner.clone()) {
            if let Some(previous) = before_prune {
                state.tcp_v2_sessions = previous;
            }
            return Err(error);
        }
        state
            .tcp_v2_sessions
            .insert(owner.stored.session.id.clone(), owner.stored.clone());
        if let Err(error) = self.persist_with_commit_guard(state,guard) {
            if let Some(previous) = before_prune {
                state.tcp_v2_sessions = previous;
            } else {
                state.tcp_v2_sessions.remove(&owner.stored.session.id);
            }
            self.tcp_v2
                .tables
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .owners
                .remove(&owner.stored.session.id);
            return Err(error);
        }
        Ok(())
    }
    // Typed owner and original generation must be current at initial store.
    // Not reachable from generic Request or production Android until the
    // trusted selection/one-shot driver is integrated.
    async fn tcp_v2_store_keyboard(&self,owner:&Arc<Owner>)->Result<(),String> {
        let result=async {
        let expected=owner.stored.keyboard_owner.as_ref().ok_or("keyboard owner missing")?;
        if *owner.stop.borrow() || !owner.stored.initiated_here || owner.stored.remote_may_own_socket
            || owner.stored.forward_id.is_some() || owner.endpoint.is_some()
            || owner.stored.local.is_some() || owner.stored.remote.is_some()
            || owner.stored.peer_received_local_join || owner.stored.listener_released
            || owner.stored.session.protocol!=PROTOCOL
            || owner.stored.session.transport!=SessionTransport::ReliableStream
            || owner.stored.session.status!=SessionStatus::Requested
            || !valid_session_record_shape(&owner.stored.session.owner_app,&owner.stored.session)
            || owner.stored.generation.is_empty() || owner.stored.generation.len()>MAX_SESSION_ID_BYTES
            || owner.request_attempted.load(Ordering::Acquire)
            || !expected.matches_record(&owner.stored.session,&owner.stored.account,&owner.stored.device)
            || !expected.matches_binding(owner.binding.peer,owner.binding.generation)
            || !self.tcp_v2.capabilities.supports(&owner.binding.peer,owner.binding.generation) {
            return Err("keyboard forward owner or capability invalid".into());
        }
        let mut state=self.state.lock().await;
        let grant=super::local_integration::keyboard_forward_grant(self,&state,expected)?;
        self.tcp_v2_store_new_locked(&mut state,owner,false,grant)
        }.await;
        // Failed or uncertain initial store must not be retried as this owner.
        if result.is_err(){owner.stop();}
        result
    }

    fn keyboard_request_current(&self,state:&ServiceState,owner:&Arc<Owner>)->bool {
        let Some(expected)=owner.stored.keyboard_owner.as_ref() else{return false;};
        !*owner.stop.borrow()
            && owner.stored.initiated_here
            && expected.matches_record(&owner.stored.session,&owner.stored.account,&owner.stored.device)
            && expected.matches_binding(owner.binding.peer,owner.binding.generation)
            && self.tcp_v2.capabilities.supports(&owner.binding.peer,owner.binding.generation)
            && self.tcp_v2.owner(&owner.stored.session.id).is_some_and(|current|Arc::ptr_eq(&current,owner))
            && state.tcp_v2_sessions.get(&owner.stored.session.id).is_some_and(|stored|
                stored.generation==owner.stored.generation && stored.session==owner.stored.session
                    && stored.account==owner.stored.account && stored.device==owner.stored.device
                    && stored.keyboard_owner.as_ref()==Some(expected) && stored.initiated_here)
    }

    // No dynamic target selection or raw/persistent-listener fallback. Reserve
    // exact generation capacity before holding state/owner gates. Attempt
    // journal precedes enqueue; reacquire exact grant after persist guard is
    // released for existing post-commit observers. Never retry this owner.
    async fn tcp_v2_commit_keyboard_request(&self,owner:&Arc<Owner>)->Result<(),String> {
        let result=async {
            let expected=owner.stored.keyboard_owner.as_ref().ok_or("keyboard owner missing")?;
            {
                let state=self.state.lock().await;
                let _grant=super::local_integration::keyboard_forward_grant(self,&state,expected)?;
                if owner.request_attempted.load(Ordering::Acquire)||!self.keyboard_request_current(&state,owner){
                    return Err("keyboard forward request not current".into());
                }
            }
            let bytes=super::tcp_payload_wire::encode_frame(
                &owner.stored.session.owner_app,&owner.stored.session.id,&owner.stored.generation,
                WireEvent::Request{session:owner.stored.session.clone()},
                self.tcp_v2.payload_supported(&owner.binding.peer,owner.binding.generation))?;
            let network=self.network.as_ref().ok_or("network unavailable")?;
            let reservation=network.reserve_shared(owner.binding.peer,Some(owner.binding.generation),Arc::from(bytes)).await?;
            let pending={
                let mut state=self.state.lock().await;
                let grant=super::local_integration::keyboard_forward_grant(self,&state,expected)?;
                if !self.keyboard_request_current(&state,owner)
                    || owner.request_attempted.swap(true,Ordering::AcqRel) {
                    return Err("keyboard forward request already attempted or retired".into());
                }
                let stored=state.tcp_v2_sessions.get_mut(&owner.stored.session.id)
                    .ok_or("keyboard forward journal missing")?;
                if stored.remote_may_own_socket {
                    return Err("keyboard forward journal already attempted".into());
                }
                // Conservative memory and disk debt even if persist is uncertain.
                // No actual wire mutation before successful durable write.
                stored.remote_may_own_socket=true;
                self.persist_with_commit_guard(&state,grant)?;
                let _grant=super::local_integration::keyboard_forward_grant(self,&state,expected)?;
                if !self.keyboard_request_current(&state,owner) {
                    return Err("keyboard forward owner retired before wire commit".into());
                }
                reservation.commit()?
            };
            pending.wait().await
        }.await;
        if result.is_err(){owner.stop();}
        result
    }

    // Every live Data/Consumed/EOF send is admitted on original selected
    // owner and exact transport generation at both reservation and commit.
    async fn tcp_v2_keyboard_data(&self,owner:&Arc<Owner>,data:WireData)->Result<(),String>{
        let result=async{
            let expected=owner.stored.keyboard_owner.as_ref().ok_or("keyboard owner missing")?;
            {
                let state=self.state.lock().await;
                let _grant=super::local_integration::keyboard_forward_grant(self,&state,expected)?;
                if !self.keyboard_live_ready(&state,owner){return Err("keyboard data not admitted".into());}
            }
            let bytes=super::tcp_payload_wire::encode_frame(
                &owner.stored.session.owner_app,&owner.stored.session.id,&owner.stored.generation,
                WireEvent::Data{data},
                self.tcp_v2.payload_supported(&owner.binding.peer,owner.binding.generation))?;
            let network=self.network.as_ref().ok_or("network unavailable")?;
            let reservation=network.reserve_shared(owner.binding.peer,Some(owner.binding.generation),Arc::from(bytes)).await?;
            let pending={
                let state=self.state.lock().await;
                let _grant=super::local_integration::keyboard_forward_grant(self,&state,expected)?;
                if !self.keyboard_live_ready(&state,owner){return Err("keyboard data owner retired".into());}
                reservation.commit()?
            };
            pending.wait().await
        }.await;
        if result.is_err(){owner.stop();}
        result
    }
    fn keyboard_live_ready(&self,state:&ServiceState,owner:&Arc<Owner>)->bool{
        self.keyboard_request_current(state,owner)
            && owner.request_attempted.load(Ordering::Acquire)
            && owner.local.borrow().is_none() && owner.remote.borrow().is_none()
            && matches!(owner.ready.borrow().as_ref(),Some(Ok(())))
    }
    async fn tcp_v2_keyboard_live_event(&self,owner:&Arc<Owner>,transport_generation:u64,event:WireEvent){
        // Original authenticated peer, account, session/wire owner were checked
        // by the caller. No replacement Ready/Data or generic path.
        if transport_generation!=owner.binding.generation{return;}
        let Some(expected)=owner.stored.keyboard_owner.as_ref()else{return;};
        match event {
            WireEvent::Ready{window}=>{
                let state=self.state.lock().await;
                let Ok(_grant)=super::local_integration::keyboard_forward_grant(self,&state,expected)else{owner.stop();return;};
                if !self.keyboard_request_current(&state,owner)||!owner.request_attempted.load(Ordering::Acquire)
                    ||owner.local.borrow().is_some()||owner.remote.borrow().is_some(){
                    owner.stop();return;
                }
                if owner.accept_ready(window,self.tcp_v2.window_supported(owner.binding)).is_err(){
                    owner.ready.send_replace(Some(Err(transient("keyboard readiness rejected"))));
                    owner.stop();
                }
            }
            WireEvent::Data{data}=>{
                let state=self.state.lock().await;
                let Ok(_grant)=super::local_integration::keyboard_forward_grant(self,&state,expected)else{owner.stop();return;};
                if !self.keyboard_live_ready(&state,owner)||owner.incoming.try_send(data).is_err(){
                    owner.stop();
                }
            }
            // Explicit original remote no-socket receipt; do not log or relay
            // peer-controlled error message, and never grant live readiness.
            WireEvent::Rejected{mut outcome,..} if outcome.local_joined=>{
                if outcome.io_error.is_some(){outcome.io_error=Some("keyboard peer socket rejected".into());}
                if self.tcp_v2_store_join(owner,false,outcome.clone()).await.is_ok(){
                    owner.remote.send_replace(Some(outcome));
                    let _=tokio::time::timeout(SETTLEMENT,self.tcp_v2_send(owner,owner.binding,WireEvent::AckJoined{})).await;
                }
                owner.ready.send_replace(Some(Err(transient("keyboard peer rejected"))));
                owner.stop();
            }
            _=>{}
        }
    }

    async fn tcp_v2_store_join(
        &self,
        owner: &Owner,
        local: bool,
        outcome: SocketJoin,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let stored = state
            .tcp_v2_sessions
            .get_mut(&owner.stored.session.id)
            .ok_or_else(|| "TCP settlement record missing".to_string())?;
        if stored.generation != owner.stored.generation
            || stored.session.owner_app != owner.stored.session.owner_app
            || stored.keyboard_owner!=owner.stored.keyboard_owner
        {
            return Err("TCP settlement identity changed".into());
        }
        let previous = stored.clone();
        if local {
            stored.local = Some(outcome);
        } else {
            stored.remote = Some(outcome);
        }
        if stored.keyboard_owner.is_some() && stored.confirmed() {
            // Typed local receipt is emitted only after its one-shot listener
            // and socket/queue are gone. A later authenticated cleanup-only
            // receipt can durably settle that exact original ownership.
            stored.listener_released=true;
        }
        if let Err(error) = self.persist(&state) {
            state
                .tcp_v2_sessions
                .insert(owner.stored.session.id.clone(), previous);
            return Err(error);
        }
        if state
            .tcp_v2_sessions
            .get(&owner.stored.session.id)
            .is_some_and(Stored::confirmed)
        {
            self.tcp_v2
                .restored_pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&owner.stored.session.id);
        }
        if local {
            owner.local_persisted.store(true, Ordering::Release);
        }
        if state.tcp_v2_sessions.get(&owner.stored.session.id)
            .is_some_and(|stored|stored.keyboard_owner.is_some()&&stored.listener_released){
            owner.listener_released.store(true,Ordering::Release);
        }
        Ok(())
    }
    async fn tcp_v2_mark_attempted(&self, owner: &Owner) -> Result<(), String> {
        if owner.stored.keyboard_owner.is_some(){return Err("keyboard forward requires typed attempt".into());}
        let mut state = self.state.lock().await;
        let stored = state
            .tcp_v2_sessions
            .get_mut(&owner.stored.session.id)
            .ok_or_else(|| "TCP admission record missing".to_string())?;
        if stored.generation != owner.stored.generation || stored.keyboard_owner.is_some() {
            return Err("TCP admission identity changed".into());
        }
        let previous = stored.remote_may_own_socket;
        stored.remote_may_own_socket = true;
        if let Err(error) = self.persist(&state) {
            state
                .tcp_v2_sessions
                .get_mut(&owner.stored.session.id)
                .expect("record held under state")
                .remote_may_own_socket = previous;
            return Err(error);
        }
        owner.request_attempted.store(true, Ordering::Release);
        Ok(())
    }
    async fn tcp_v2_record_ack(&self, owner: &Owner) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let record = state
            .tcp_v2_sessions
            .get_mut(&owner.stored.session.id)
            .ok_or_else(|| "TCP acknowledgement record missing".to_string())?;
        if record.generation != owner.stored.generation
            || record.keyboard_owner!=owner.stored.keyboard_owner
            || !record.local.as_ref().is_some_and(SocketJoin::confirms_join)
        {
            return Err("TCP acknowledgement precedes local join".into());
        }
        let previous = record.peer_received_local_join;
        record.peer_received_local_join = true;
        if let Err(error) = self.persist(&state) {
            state
                .tcp_v2_sessions
                .get_mut(&owner.stored.session.id)
                .expect("held record")
                .peer_received_local_join = previous;
            return Err(error);
        }
        owner
            .peer_received_local_join
            .store(true, Ordering::Release);
        Ok(())
    }
    async fn tcp_v2_release_listener_proof(&self, owner: &Owner) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let record = state
            .tcp_v2_sessions
            .get_mut(&owner.stored.session.id)
            .ok_or_else(|| "TCP listener settlement record missing".to_string())?;
        if record.generation != owner.stored.generation
            || record.keyboard_owner!=owner.stored.keyboard_owner || !record.confirmed() {
            return Err("TCP listener settlement is not durably confirmed".into());
        }
        if record.keyboard_owner.is_some()&&record.listener_released{
            owner.listener_released.store(true,Ordering::Release);
            return Ok(());
        }
        let previous = record.listener_released;
        record.listener_released = true;
        if let Err(error) = self.persist(&state) {
            state
                .tcp_v2_sessions
                .get_mut(&owner.stored.session.id)
                .expect("held record")
                .listener_released = previous;
            return Err(error);
        }
        owner.listener_released.store(true, Ordering::Release);
        Ok(())
    }
    async fn tcp_v2_socket(
        &self,
        owner: Arc<Owner>,
        socket: TcpStream,
        incoming: mpsc::Receiver<WireData>,
    ) -> SocketJoin {
        let capacity = owner.incoming.max_capacity();
        let (outgoing, outbound) = mpsc::channel(capacity);
        let pumps = super::tcp_v2::run_window(
            socket,
            incoming,
            outgoing,
            owner.stop.subscribe(),
            owner.window.load(Ordering::Acquire),
            capacity,
        );
        self.tcp_v2_coordinate_pumps(owner.clone(),outbound,pumps).await
    }
    async fn tcp_v2_keyboard_duplex<S>(&self,owner:Arc<Owner>,socket:S,
        incoming:mpsc::Receiver<WireData>)->SocketJoin
    where S:tokio::io::AsyncRead+tokio::io::AsyncWrite+Unpin
    {
        let capacity=owner.incoming.max_capacity();
        let (outgoing,outbound)=mpsc::channel(capacity);
        let pumps=super::tcp_v2::run_duplex_window(socket,incoming,outgoing,owner.stop.subscribe(),
            owner.window.load(Ordering::Acquire),capacity);
        self.tcp_v2_coordinate_pumps(owner.clone(),outbound,pumps).await
    }
    async fn tcp_v2_coordinate_pumps(
        &self,owner:Arc<Owner>,mut outbound:mpsc::Receiver<WireData>,
        pumps:impl std::future::Future<Output=SocketJoin>,
    )->SocketJoin {
        let sender = async {
            let mut stop = owner.stop.subscribe();
            loop {
                let data = tokio::select! { biased; _ = stopped(&mut stop) => return Ok(()), data = outbound.recv() => data };
                let Some(data) = data else {
                    return Ok(());
                };
                let send=async{
                    if owner.stored.keyboard_owner.is_some(){
                        self.tcp_v2_keyboard_data(&owner,data).await
                    }else{
                        self.tcp_v2_send(&owner,owner.binding,WireEvent::Data{data}).await
                    }
                };
                let sent=tokio::select!{biased;_=stopped(&mut stop)=>return Ok(()),sent=send=>sent};
                if let Err(error) = sent {
                    owner.stop();
                    return Err(error);
                }
            }
        };
        let (mut outcome, sent): (_, Result<(), String>) = tokio::join!(pumps, sender);
        drop(outbound); // Both original pumps and all payload receivers are gone.
        owner.release_window();
        if outcome.io_error.is_none() {
            outcome.io_error = closed(outcome.cancelled, sent.err()).io_error;
        }
        outcome
    }
    async fn tcp_v2_finish(&self, owner: &Arc<Owner>, outcome: SocketJoin) {
        // Physical closure is observable independently from durable write success.
        owner.local.send_replace(Some(outcome.clone()));
        if let Err(error) = self.tcp_v2_store_join(owner, true, outcome.clone()).await {
            tracing::error!(%error, "TCP socket joined but durable settlement update failed");
            return;
        }
        if owner.request_attempted.load(Ordering::Acquire)
            && let Some(binding) = self.tcp_v2_cleanup_binding(owner)
        {
            let _ = tokio::time::timeout(
                SETTLEMENT,
                self.tcp_v2_send(owner, binding, WireEvent::Joined { outcome }),
            )
            .await;
        }
    }
    pub(super) async fn run_persistent_tcp_stream(
        &self,
        app: String,
        target: Target,
        tunnel_id: String,
        socket: TcpStream,
        mut parent_stop: watch::Receiver<bool>,
    ) -> PersistentStreamOutcome {
        let session_id = new_id();
        let forward_id = new_id();
        let mut result = PersistentStreamOutcome {
            session_id: session_id.clone(),
            forward_id: forward_id.clone(),
            local_closed: false,
            remote_confirmed: false,
            error: None,
            failure_kind: None,
            transport: None,
        };
        let deadline = Instant::now() + ADMISSION;
        let binding = match self
            .tcp_v2_target(&target, deadline, &mut parent_stop)
            .await
        {
            Ok(binding) => binding,
            Err((kind, error)) => {
                drop(socket);
                result.local_closed = true;
                result.remote_confirmed = true;
                result.error = Some(error);
                result.failure_kind = Some(kind.into());
                return result;
            }
        };
        let permit = match self.active_tunnel_relays.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                drop(socket);
                result.local_closed = true;
                result.remote_confirmed = true;
                result.error = Some("active tunnel relay limit reached".into());
                result.failure_kind = Some(PersistentStreamFailure::Transient);
                return result;
            }
        };
        let account = self
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&binding.peer)
            .cloned();
        let Some(account) = account else {
            drop(socket);
            result.local_closed = true;
            result.remote_confirmed = true;
            result.error = Some("authenticated peer account disappeared".into());
            return result;
        };
        let window_permit = if self.tcp_v2.window_supported(binding) {
            self.tcp_v2.reserve_window()
        } else {
            None
        };
        let mut metadata = BTreeMap::from([("tunnel_id".into(), tunnel_id)]);
        if window_permit.is_some() {
            metadata.insert(
                WINDOW_KEY.into(),
                super::controlled_io::MAX_TCP_WINDOW.to_string(),
            );
        }
        let stored = Stored {
            session: SessionRecord {
                id: session_id,
                owner_app: app,
                target,
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                created_at: unix_millis(),
                metadata,
            },
            generation: new_id(),
            forward_id: Some(forward_id),
            account,
            device: hex::encode(binding.peer),
            initiated_here: true,
            keyboard_owner:None,
            remote_may_own_socket: false,
            peer_received_local_join: false,
            listener_released: false,
            local: None,
            remote: None,
        };
        let (owner, incoming) = Owner::with_window(stored, binding, None, window_permit);
        if let Err(error) = self.tcp_v2_store_new(&owner, false).await {
            drop(socket);
            drop(incoming);
            owner.release_window();
            result.local_closed = true;
            result.remote_confirmed = true;
            result.error = Some(error);
            return result;
        }
        result.transport = Some(PersistentTcpChildTransport {
            session_id: owner.stored.session.id.clone(),
            child_forward_id: owner
                .stored
                .forward_id
                .clone()
                .expect("persistent child forward"),
            account_public_key: owner.stored.account.clone(),
            device_id: owner.stored.device.clone(),
            generation: owner.binding.generation,
            start: None,
            end: None,
        });
        let completed = {
            let work = async {
                let mut abort = owner.stop.subscribe();
                let _admission = owner.admission.lock().await;
                if *abort.borrow() {
                    return Err(transient("TCP admission cancelled"));
                }
                self.tcp_v2_mark_attempted(&owner)
                    .await
                    .map_err(transient)?;
                tokio::select! { biased;
                    _ = stopped(&mut abort) => return Err(transient("TCP admission cancelled")),
                    _ = tokio::time::sleep_until(deadline) => return Err(transient("TCP admission timed out")),
                    sent = self.tcp_v2_send(&owner, binding, WireEvent::Request { session: owner.stored.session.clone() }) => sent.map_err(transient)?,
                }
                drop(_admission);
                let mut ready = owner.ready.subscribe();
                loop {
                    if let Some(value) = ready.borrow().clone() {
                        value?;
                        break;
                    }
                    tokio::select! { biased;
                        _ = stopped(&mut abort) => return Err(transient("TCP admission cancelled")),
                        _ = tokio::time::sleep_until(deadline) => return Err(transient("TCP admission timed out")),
                        changed = ready.changed() => if changed.is_err() { return Err(transient("TCP readiness owner disappeared")); },
                    }
                }
                let start = self.persistent_tcp_route_snapshot(owner.binding);
                let outcome = self.tcp_v2_socket(owner.clone(), socket, incoming).await;
                let end = self.persistent_tcp_route_snapshot(owner.binding);
                Ok((outcome, start, end))
            };
            tokio::pin!(work);
            tokio::select! { biased;
                _ = stopped(&mut parent_stop) => { owner.stop(); work.await },
                completed = &mut work => completed,
            }
        };
        // The accepted socket and incoming receiver belonged to work; its future
        // is gone also on admission failure, so replay metadata needs no credit.
        owner.release_window();
        let outcome = match completed {
            Ok((outcome, start, end)) => {
                let transport = result.transport.as_mut().expect("stored persistent child");
                transport.start = Some(start);
                transport.end = Some(end);
                outcome
            }
            Err((kind, error)) => {
                result.failure_kind = Some(kind.into());
                closed(true, Some(error))
            }
        };
        result.error = outcome.io_error.clone();
        self.tcp_v2_finish(&owner, outcome).await;
        if owner.request_attempted.load(Ordering::Acquire) && !owner.confirmed() {
            let _ = self.tcp_v2_abort_and_wait(&owner).await;
        }
        result.local_closed = owner
            .local
            .borrow()
            .as_ref()
            .is_some_and(SocketJoin::confirms_join);
        result.remote_confirmed = owner.confirmed();
        if result.remote_confirmed
            && let Err(error) = self.tcp_v2_release_listener_proof(&owner).await
        {
            result.remote_confirmed = false;
            result.error = Some(error);
        }
        if result.error.is_none() {
            result.error = owner
                .remote
                .borrow()
                .as_ref()
                .and_then(|joined| joined.io_error.clone());
        }
        drop(permit);
        result
    }
    async fn tcp_v2_abort_and_wait(&self, owner: &Arc<Owner>) -> Result<(), String> {
        owner.stop();
        let deadline = Instant::now() + SETTLEMENT;
        let mut local = owner.local.subscribe();
        let mut remote = owner.remote.subscribe();
        // Bind a cleanup retry to the exact same authenticated device, never a
        // sibling device or an account-level fallback. No bytes/Begin replay.
        let binding = self.tcp_v2_cleanup_binding(owner).unwrap_or(owner.binding);
        let own_join = owner.local.borrow().clone();
        if let Some(outcome) = own_join {
            if !owner.local_persisted.load(Ordering::Acquire) {
                self.tcp_v2_store_join(owner, true, outcome.clone()).await?;
            }
            let _ = tokio::time::timeout_at(
                deadline,
                self.tcp_v2_send(owner, binding, WireEvent::Joined { outcome }),
            )
            .await;
        }
        let _ = tokio::time::timeout_at(
            deadline,
            self.tcp_v2_send(owner, binding, WireEvent::Abort {}),
        )
        .await;
        loop {
            let joined = owner.local.borrow().clone();
            if !owner.local_persisted.load(Ordering::Acquire)
                && let Some(joined) = joined
            {
                self.tcp_v2_store_join(owner, true, joined).await?;
            }
            if owner.confirmed() {
                return Ok(());
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Err("TCP socket closed locally; remote socket join remains unconfirmed".into()),
                changed = local.changed() => if changed.is_err() { return Err("TCP local socket owner disappeared".into()); },
                changed = remote.changed() => if changed.is_err() { return Err("TCP remote settlement owner disappeared".into()); },
            }
        }
    }
    pub(super) async fn settle_persistent_tcp_stream(
        &self,
        app: &str,
        forward_id: &str,
    ) -> Result<(), String> {
        if let Some(owner) = self.tcp_v2.owners().into_iter().find(|owner| {
            owner.stored.keyboard_owner.is_none()
                && owner.stored.session.owner_app == app
                && owner.stored.forward_id.as_deref() == Some(forward_id)
        }) {
            self.tcp_v2_abort_and_wait(&owner).await?;
            return self.tcp_v2_release_listener_proof(&owner).await;
        }
        let stored = {
            self.state
                .lock()
                .await
                .tcp_v2_sessions
                .values()
                .find(|record| {
                    record.keyboard_owner.is_none()
                        && record.initiated_here
                        && record.session.owner_app == app
                        && record.forward_id.as_deref() == Some(forward_id)
                })
                .cloned()
        }
        .ok_or_else(|| "exact persistent TCP child ownership is unavailable".to_string())?;
        let peer = decode_public_key(&stored.device)?;
        let generation = self
            .tcp_v2
            .capabilities
            .observed(&peer)
            .map(|entry| entry.0)
            .unwrap_or(0);
        let (owner, _incoming) = Owner::new(stored, Binding { peer, generation }, None);
        if owner.confirmed() {
            return self.tcp_v2_release_listener_proof(&owner).await;
        }
        let _ = tokio::time::timeout(
            SETTLEMENT,
            self.tcp_v2_send(&owner, owner.binding, WireEvent::Abort {}),
        )
        .await;
        // The persisted lookup is intentionally not inserted as a live socket.
        // A later authenticated Joined updates the durable record via replay.
        Err(
            "TCP socket cleanup remains pending; retry this exact listener after peer settlement"
                .into(),
        )
    }
    pub(super) async fn handle_tcp_v2_frame(
        &self,
        peer: [u8; 32],
        app: &str,
        session_id: &str,
        generation: &str,
        event: WireEvent,
    ) {
        let Some((event_peer, transport_generation)) = self.peer_event_generation else {
            return;
        };
        if event_peer != peer
            || !self.peer_has_account_proof(peer)
            || !self.peer_is_trusted(peer).await
            || !self
                .network
                .as_ref()
                .is_some_and(|network| network.is_current_generation(&peer, transport_generation))
            || !self
                .tcp_v2
                .capabilities
                .supports(&peer, transport_generation)
        {
            return;
        }
        if let WireEvent::Request { session } = event {
            self.tcp_v2_incoming(
                peer,
                transport_generation,
                app,
                session_id,
                generation,
                session,
            )
            .await;
            return;
        }
        let Some(owner) = self.tcp_v2.owner(session_id) else {
            let binding = Binding {
                peer,
                generation: transport_generation,
            };
            if !self
                .tcp_v2_replay_stored(binding, app, session_id, generation, &event)
                .await
            {
                let remote = match &event {
                    WireEvent::Joined { outcome } if outcome.local_joined => Some(outcome.clone()),
                    _ => None,
                };
                if matches!(event, WireEvent::Abort {}) || remote.is_some() {
                    self.tcp_v2_cancel_unknown(binding, app, session_id, generation, remote)
                        .await;
                }
            }
            return;
        };
        if !owner.matches(app, session_id, generation, peer) {
            return;
        }
        let account_matches = self
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&peer)
            .is_some_and(|account| account == &owner.stored.account);
        if !account_matches {
            return;
        }
        let cleanup = matches!(
            event,
            WireEvent::Abort {} | WireEvent::Joined { .. } | WireEvent::AckJoined {}
        );
        if !cleanup && owner.stored.keyboard_owner.is_some() {
            self.tcp_v2_keyboard_live_event(&owner,transport_generation,event).await;
            return;
        }
        if !cleanup && transport_generation != owner.binding.generation {return;}
        match event {
            WireEvent::Ready { window } if owner.stored.initiated_here => {
                if let Err(error) =
                    owner.accept_ready(window, self.tcp_v2.window_supported(owner.binding))
                {
                    owner.ready.send_replace(Some(Err(transient(error))));
                    owner.stop();
                }
            }
            WireEvent::Rejected {
                reason: kind,
                message,
                outcome,
            } if owner.stored.initiated_here => {
                if !outcome.local_joined {
                    return;
                }
                if self
                    .tcp_v2_store_join(&owner, false, outcome.clone())
                    .await
                    .is_ok()
                {
                    owner.remote.send_replace(Some(outcome));
                    let _ = tokio::time::timeout(
                        SETTLEMENT,
                        self.tcp_v2_send(
                            &owner,
                            Binding {
                                peer,
                                generation: transport_generation,
                            },
                            WireEvent::AckJoined {},
                        ),
                    )
                    .await;
                }
                owner.ready.send_replace(Some(Err((kind, message))));
                owner.stop();
            }
            WireEvent::Data { data } => {
                if *owner.stop.borrow() || owner.local.borrow().is_some() {
                    return;
                }
                if !matches!(owner.ready.borrow().as_ref(), Some(Ok(()))) {
                    owner.stop();
                    return;
                }
                #[cfg(test)]
                let delivered = {
                    let sequence = match &data {
                        WireData::Consumed { sequence } => Some(*sequence),
                        _ => None,
                    };
                    if let (Some(observer), Some(sequence)) = (owner.timing.get(), sequence) {
                        observer.deliver_consumed(sequence, || owner.incoming.try_send(data))
                    } else {
                        owner.incoming.try_send(data)
                    }
                };
                #[cfg(not(test))]
                let delivered = owner.incoming.try_send(data);
                if delivered.is_err() {
                    owner.stop();
                }
            }
            WireEvent::Abort {} => {
                owner.stop();
                let joined = owner.local.borrow().clone();
                if let Some(outcome) = joined {
                    if !owner.local_persisted.load(Ordering::Acquire)
                        && self
                            .tcp_v2_store_join(&owner, true, outcome.clone())
                            .await
                            .is_err()
                    {
                        return;
                    }
                    let _ = tokio::time::timeout(
                        SETTLEMENT,
                        self.tcp_v2_send(
                            &owner,
                            Binding {
                                peer,
                                generation: transport_generation,
                            },
                            WireEvent::Joined { outcome },
                        ),
                    )
                    .await;
                }
            }
            WireEvent::AckJoined {} => {
                let _ = self.tcp_v2_record_ack(&owner).await;
            }
            WireEvent::Joined { mut outcome } => {
                if owner.stored.keyboard_owner.is_some() && outcome.io_error.is_some() {
                    outcome.io_error=Some("keyboard peer socket error".into());
                }
                if !outcome.local_joined {
                    return;
                }
                if self
                    .tcp_v2_store_join(&owner, false, outcome.clone())
                    .await
                    .is_err()
                {
                    return;
                }
                if outcome.cancelled || outcome.io_error.is_some() {
                    owner.stop();
                }
                owner.remote.send_replace(Some(outcome));
                let _ = tokio::time::timeout(
                    SETTLEMENT,
                    self.tcp_v2_send(
                        &owner,
                        Binding {
                            peer,
                            generation: transport_generation,
                        },
                        WireEvent::AckJoined {},
                    ),
                )
                .await;
            }
            _ => {}
        }
    }
    async fn tcp_v2_cancel_unknown(
        &self,
        binding: Binding,
        app: &str,
        session_id: &str,
        generation: &str,
        remote: Option<SocketJoin>,
    ) {
        // A close racing before Request is made durable BEFORE acknowledging no
        // owned socket. A later Request with this exact ID cannot reopen it.
        let account = self
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&binding.peer)
            .cloned();
        let Some(account) = account else {
            return;
        };
        let local_account = self.state.lock().await.local_public_key.clone();
        let has_remote_join = remote.is_some();
        let stored = Stored {
            session: SessionRecord {
                id: session_id.into(),
                owner_app: app.into(),
                target: Target::Account {
                    public_key: local_account,
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Closed,
                created_at: unix_millis(),
                metadata: BTreeMap::from([("tunnel_id".into(), "cancelled-before-request".into())]),
            },
            generation: generation.into(),
            forward_id: None,
            account,
            device: hex::encode(binding.peer),
            initiated_here: false,
            keyboard_owner:None,
            remote_may_own_socket: true,
            peer_received_local_join: false,
            listener_released: false,
            local: None,
            remote,
        };
        let (owner, _incoming) = Owner::new(stored, binding, None);
        if self.tcp_v2_store_new(&owner, true).await.is_err() {
            return;
        }
        self.tcp_v2_finish(&owner, closed(true, None)).await;
        if has_remote_join {
            let _ = tokio::time::timeout(
                SETTLEMENT,
                self.tcp_v2_send(&owner, binding, WireEvent::AckJoined {}),
            )
            .await;
        }
    }
    async fn tcp_v2_replay_stored(
        &self,
        binding: Binding,
        app: &str,
        session_id: &str,
        generation: &str,
        event: &WireEvent,
    ) -> bool {
        let stored = {
            self.state
                .lock()
                .await
                .tcp_v2_sessions
                .get(session_id)
                .cloned()
        };
        let Some(stored) = stored else {
            return false;
        };
        if stored.keyboard_owner.is_some() && matches!(event,WireEvent::Request{..}) {
            // Original local-only typed record is never an incoming request.
            return true;
        }
        // An existing ID with mismatching identity blocks reuse but grants no reply.
        let mapped = self
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&binding.peer)
            .cloned();
        if stored.session.owner_app != app
            || stored.generation != generation
            || stored.device != hex::encode(binding.peer)
            || mapped.as_deref() != Some(stored.account.as_str())
        {
            return true;
        }
        if let WireEvent::Request { session } = event
            && session != &stored.session
        {
            return true;
        }
        let (owner, _incoming) = Owner::new(stored, binding, None);
        match event {
            WireEvent::Abort {} | WireEvent::Request { .. } => {
                let local = owner.local.borrow().clone();
                if let Some(outcome) = local
                    && outcome.local_joined
                {
                    let reply = if matches!(event, WireEvent::Request { .. }) {
                        WireEvent::Rejected {
                            reason: RejectKind::Transient,
                            message: "TCP session is already closed; open a new local connection"
                                .into(),
                            outcome,
                        }
                    } else {
                        WireEvent::Joined { outcome }
                    };
                    let _ =
                        tokio::time::timeout(SETTLEMENT, self.tcp_v2_send(&owner, binding, reply))
                            .await;
                }
            }
            WireEvent::Joined { outcome } | WireEvent::Rejected { outcome, .. }
                if outcome.local_joined =>
            {
                let mut outcome=outcome.clone();
                if owner.stored.keyboard_owner.is_some() && outcome.io_error.is_some(){
                    outcome.io_error=Some("keyboard peer socket error".into());
                }
                if self
                    .tcp_v2_store_join(&owner, false, outcome.clone())
                    .await
                    .is_ok()
                {
                    let _ = tokio::time::timeout(
                        SETTLEMENT,
                        self.tcp_v2_send(&owner, binding, WireEvent::AckJoined {}),
                    )
                    .await;
                }
            }
            WireEvent::AckJoined {} => {
                let _ = self.tcp_v2_record_ack(&owner).await;
            }
            _ => {}
        }
        true
    }
    async fn tcp_v2_incoming(
        &self,
        peer: [u8; 32],
        transport_generation: u64,
        app: &str,
        session_id: &str,
        generation: &str,
        session: SessionRecord,
    ) {
        if session.id != session_id
            || session.owner_app != app
            || session.protocol != PROTOCOL
            || session.transport != SessionTransport::ReliableStream
            || session.status != SessionStatus::Requested
        {
            return;
        }
        let Some(tunnel_id) = session.metadata.get("tunnel_id").cloned() else {
            return;
        };
        if !validate_resource_id(&tunnel_id) {
            return;
        }
        let account = self
            .peer_accounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&peer)
            .cloned();
        let Some(account) = account else {
            return;
        };
        let binding = Binding {
            peer,
            generation: transport_generation,
        };
        let Ok(window_offer) = offered_window(&session) else {
            return;
        };
        if window_offer.is_some() && !self.tcp_v2.window_supported(binding) {
            return;
        }
        if let Some(existing) = self.tcp_v2.owner(session_id) {
            if existing.stored.keyboard_owner.is_some() {return;}
            if existing.matches(app, session_id, generation, peer)
                && existing.stored.session == session
            {
                let outcome = existing.local.borrow().clone();
                if let Some(outcome) = outcome {
                    if !existing.local_persisted.load(Ordering::Acquire)
                        && self
                            .tcp_v2_store_join(&existing, true, outcome.clone())
                            .await
                            .is_err()
                    {
                        return;
                    }
                    let _ = tokio::time::timeout(
                        SETTLEMENT,
                        self.tcp_v2_send(&existing, binding, WireEvent::Joined { outcome }),
                    )
                    .await;
                }
                // Duplicate requests never start another socket or replay bytes.
            }
            return;
        }
        if self
            .tcp_v2_replay_stored(
                binding,
                app,
                session_id,
                generation,
                &WireEvent::Request {
                    session: session.clone(),
                },
            )
            .await
        {
            return;
        }
        let stored = Stored {
            session,
            generation: generation.into(),
            forward_id: None,
            account,
            device: hex::encode(peer),
            initiated_here: false,
            keyboard_owner:None,
            remote_may_own_socket: true,
            peer_received_local_join: false,
            listener_released: false,
            local: None,
            remote: None,
        };
        let endpoint = {
            let state = self.state.lock().await;
            state
                .tunnels
                .iter()
                .find(|tunnel| tunnel.id == tunnel_id && tunnel.owner_app == app)
                .filter(|tunnel| endpoint_still_allowed(&state, &stored, Some(tunnel)))
                .cloned()
        };
        let window_permit = window_offer
            .filter(|window| *window > 1)
            .and_then(|_| self.tcp_v2.reserve_window());
        let selected_window = if window_permit.is_some() {
            window_offer.unwrap_or(1)
        } else {
            1
        };
        let (owner, incoming) =
            Owner::with_window(stored, binding, endpoint.clone(), window_permit);
        owner.window.store(selected_window, Ordering::Release);
        owner.request_attempted.store(true, Ordering::Release);
        let Some(endpoint) = endpoint else {
            drop(incoming);
            owner.release_window();
            self.tcp_v2_reject_admission(
                &owner,
                RejectKind::Denied,
                "TCP tunnel is not authorized".into(),
            )
            .await;
            return;
        };
        let permit = match self.active_tunnel_relays.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                drop(incoming);
                owner.release_window();
                self.tcp_v2_reject_admission(
                    &owner,
                    RejectKind::Transient,
                    "active tunnel relay limit reached".into(),
                )
                .await;
                return;
            }
        };
        if self.tcp_v2_store_new(&owner, false).await.is_err() {
            drop(incoming);
            owner.release_window();
            return;
        }
        let service = self.clone();
        let task_owner = owner.clone();
        if !self.tcp_v2.tasks.spawn(async move {
            let _permit = permit;
            service
                .tcp_v2_destination(task_owner, endpoint, incoming)
                .await;
        }) {
            // The rejected spawn dropped its original future and receiver.
            owner.release_window();
            self.tcp_v2_finish(&owner, closed(true, Some("Provider is stopping".into())))
                .await;
        }
    }
    async fn tcp_v2_reject_admission(&self, owner: &Arc<Owner>, kind: RejectKind, message: String) {
        // Negative admission is not authorization to open a socket. Its exact
        // immutable record exists solely to replay truthful closure on Abort.
        let retained = self.tcp_v2_store_new(owner, true).await.is_ok();
        if !retained {
            return;
        }
        let outcome = closed(false, None);
        self.tcp_v2_finish(owner, outcome.clone()).await;
        if !owner.local_persisted.load(Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(
            SETTLEMENT,
            self.tcp_v2_send(
                owner,
                owner.binding,
                WireEvent::Rejected {
                    reason: kind,
                    message,
                    outcome,
                },
            ),
        )
        .await;
    }
    async fn tcp_v2_destination(
        &self,
        owner: Arc<Owner>,
        endpoint: TunnelRecord,
        incoming: mpsc::Receiver<WireData>,
    ) {
        let mut stop = owner.stop.subscribe();
        let result = async {
            let socket = tokio::select! { biased;
                _ = stopped(&mut stop) => return Err(transient("TCP destination admission cancelled")),
                result = tokio::time::timeout(ADMISSION, TcpStream::connect((endpoint.host.as_str(), endpoint.port))) => result.map_err(|_| transient("TCP destination connect timed out"))?.map_err(|error| transient(error.to_string()))?,
            };
            {
                let _admission = self.controlled.registration_gate.lock().await;
                let state = self.state.lock().await;
                if *stop.borrow() || !endpoint_still_allowed(&state, &owner.stored, Some(&endpoint))
                    || !self.network.as_ref().is_some_and(|network| network.is_current_generation(&owner.binding.peer, owner.binding.generation)) {
                    drop(socket); return Err((RejectKind::Denied, "TCP authorization changed during destination connect".into()));
                }
                // Owner was installed before connect; mutation paths stop it
                // synchronously under this same state/admission ordering.
            }
            owner.ready.send_replace(Some(Ok(())));
            tokio::select! { biased;
                _ = stopped(&mut stop) => return Err(transient("TCP destination admission cancelled")),
                ready = self.tcp_v2_send(&owner, owner.binding, WireEvent::Ready {
                    window: offered_window(&owner.stored.session).map_err(transient)?.map(|_| owner.window.load(Ordering::Acquire)),
                }) => ready.map_err(transient)?,
            }
            Ok(self.tcp_v2_socket(owner.clone(), socket, incoming).await)
        }.await;
        // The destination work (including its receiver) is gone on all errors.
        owner.release_window();
        let (outcome, rejection) = match result {
            Ok(outcome) => (outcome, None),
            Err((kind, message)) => (closed(true, Some(message.clone())), Some((kind, message))),
        };
        self.tcp_v2_finish(&owner, outcome.clone()).await;
        if owner.local_persisted.load(Ordering::Acquire)
            && let Some((kind, message)) = rejection
        {
            let _ = tokio::time::timeout(
                SETTLEMENT,
                self.tcp_v2_send(
                    &owner,
                    owner.binding,
                    WireEvent::Rejected {
                        reason: kind,
                        message,
                        outcome,
                    },
                ),
            )
            .await;
        }
    }
}
impl From<RejectKind> for PersistentStreamFailure {
    fn from(kind: RejectKind) -> Self {
        match kind {
            RejectKind::Transient => Self::Transient,
            RejectKind::Denied => Self::Denied,
            RejectKind::Unsupported => Self::Unsupported,
        }
    }
}

#[cfg(test)]
#[path = "tcp_v2_bridge_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tcp_v2_integration_tests.rs"]
mod integration_tests;

#[cfg(test)]
#[path = "tcp_v2_timing.rs"]
mod timing;
