//! Negotiated terminal ownership. No public record contains a local capability.
use super::controlled_io::WireData;
use super::*;
use centeral_sdk::forward_lease::{
    ForwardLeaseMessage, MAX_FORWARD_ADMISSION_MS, write_forward_lease_message,
};
use centeral_sdk::host_control::{CleanupReason, ControlCapability, HostEndpoint};
use centeral_sdk::protocol::{PreparedLocalForward, TunnelEndpointProtocol};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};

mod publication;
pub(super) use publication::PublicationOwner;

pub(super) const GENERATION_KEY: &str = "centeral.stream_generation";
const REQUIRE_HOST_KEY: &str = "centeral.controlled_host";
const LOCAL_ECHO_KEY: &str = "centeral.local_echo";
const MAX_CONTROLLED_SLOTS: usize = 16;
const MAX_CONTROLLED_BYTES: usize = 4 * 1024 * 1024;
const CLOSE_PENDING: &str =
    "Connection closed locally; remote terminal cleanup is not yet confirmed.";
const CLOSE_REMOTE_FAILED: &str =
    "The remote terminal reported a cleanup failure; cleanup remains unconfirmed.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stored {
    generation: String,
    #[serde(default)]
    abort: bool,
    #[serde(default)]
    sent_eof: Option<u64>,
    #[serde(default)]
    received_eof: Option<u64>,
    #[serde(default)]
    cleanup: Option<Cleanup>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HostOwnership {
    #[default]
    MayHaveStarted,
    NotStarted,
}

impl HostOwnership {
    fn may_have_started(&self) -> bool {
        *self == Self::MayHaveStarted
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Cleanup {
    cancelled: bool,
    error: Option<String>,
    // Old persisted/wire outcomes remain conservative. Only a destination that
    // never reached host admission may separate its rejection from cleanup.
    #[serde(default, skip_serializing_if = "HostOwnership::may_have_started")]
    ownership: HostOwnership,
}

impl Cleanup {
    fn confirms_retirement(&self) -> bool {
        self.ownership == HostOwnership::NotStarted || self.error.is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "control", rename_all = "snake_case")]
pub(super) enum WireEvent {
    Ready { controlled_host: bool },
    Data { data: WireData },
    Abort,
    Settled { cleanup: Cleanup },
}

struct ForwardSetup {
    leased: bool,
    require_host: bool,
    local_echo: bool,
    binding: Option<PeerBinding>,
    deadline: Instant,
}

struct ForwardTask {
    listener: TcpListener,
    lease: Option<(TcpListener, ControlCapability)>,
    record: LocalForwardRecord,
    selected: Option<PeerBinding>,
    deadline: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PeerBinding {
    peer: [u8; 32],
    generation: u64,
}

struct CreditPool {
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Default for CreditPool {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_CONTROLLED_SLOTS)),
            bytes: Arc::new(Semaphore::new(MAX_CONTROLLED_BYTES)),
        }
    }
}

// Cancellation is an intentional stream stop, distinct from failed data IO.
// Only an independently acknowledged host cleanup can use it as retirement.
#[derive(Debug)]
enum SocketError {
    Cancelled,
    Failed(String),
}

impl From<String> for SocketError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for SocketError {
    fn from(error: &str) -> Self {
        Self::Failed(error.into())
    }
}

impl From<SocketError> for String {
    fn from(error: SocketError) -> Self {
        match error {
            SocketError::Cancelled => "terminal cancelled".into(),
            SocketError::Failed(error) => error,
        }
    }
}

fn record_socket_failure(
    result: &mut Option<Result<super::controlled_io::PumpOutcome, SocketError>>,
    error: SocketError,
) {
    // Late cancellation cannot erase an already observed IO failure.
    if !matches!(result, Some(Err(SocketError::Failed(_)))) {
        *result = Some(Err(error));
    }
}

struct Credit {
    sequence: u64,
    _pool: Arc<CreditPool>,
    _slot: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

#[derive(Clone, Debug, Default)]
struct Settlement {
    local_joined: bool,
    remote_started: bool,
    cleanup: Option<Cleanup>,
    error: Option<String>,
}

impl Settlement {
    fn confirmed(&self) -> bool {
        self.local_joined
            && self.error.is_none()
            && (!self.remote_started
                || self
                    .cleanup
                    .as_ref()
                    .is_some_and(Cleanup::confirms_retirement))
    }
}

struct Owner {
    session: SessionRecord,
    generation: String,
    forward_id: Option<String>,
    peer: std::sync::Mutex<Option<PeerBinding>>,
    abort: watch::Sender<bool>,
    ready: watch::Sender<Option<Result<bool, String>>>,
    settlement: watch::Sender<Settlement>,
    incoming: mpsc::Sender<WireData>,
    pending_credit: std::sync::Mutex<Option<Credit>>,
    received: std::sync::Mutex<(u64, bool)>,
    created: u64,
    durable: std::sync::atomic::AtomicBool,
    abort_delivery: std::sync::Mutex<AbortDeliveryState>,
    settled_replay_in_flight: std::sync::atomic::AtomicBool,
    admission_order: Mutex<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AbortDeliveryState {
    Retryable,
    InFlight { suppress_repeats: bool },
    // A successfully queued send or an authenticated peer Abort suppresses repeats.
    // Neither is evidence of completed host cleanup.
    SentOrReceived,
}

struct AbortDelivery {
    owner: Arc<Owner>,
}

impl AbortDelivery {
    fn begin(owner: Arc<Owner>, explicit_close: bool) -> Option<Self> {
        {
            let mut state = owner
                .abort_delivery
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let suppress_repeats = match *state {
                AbortDeliveryState::Retryable => false,
                AbortDeliveryState::SentOrReceived if explicit_close => true,
                _ => return None,
            };
            *state = AbortDeliveryState::InFlight { suppress_repeats };
        }
        Some(Self { owner })
    }

    fn sent(self) {
        let mut state = self
            .owner
            .abort_delivery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let AbortDeliveryState::InFlight { suppress_repeats } = &mut *state {
            *suppress_repeats = true;
        }
    }
}

impl Drop for AbortDelivery {
    fn drop(&mut self) {
        let mut state = self
            .owner
            .abort_delivery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Preserve prior send/peer intent when an explicit retry is cancelled.
        if let AbortDeliveryState::InFlight { suppress_repeats } = *state {
            *state = if suppress_repeats {
                AbortDeliveryState::SentOrReceived
            } else {
                AbortDeliveryState::Retryable
            };
        }
    }
}

struct SettledReplay(Arc<Owner>);

impl SettledReplay {
    fn begin(owner: Arc<Owner>) -> Option<Self> {
        owner
            .settled_replay_in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()?;
        Some(Self(owner))
    }
}

impl Drop for SettledReplay {
    fn drop(&mut self) {
        self.0
            .settled_replay_in_flight
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

impl Owner {
    fn new(
        session: SessionRecord,
        generation: String,
        forward_id: Option<String>,
    ) -> (Arc<Self>, mpsc::Receiver<WireData>) {
        let (incoming, receiver) = mpsc::channel(2);
        (
            Arc::new(Self {
                session,
                generation,
                forward_id,
                peer: std::sync::Mutex::new(None),
                abort: watch::channel(false).0,
                ready: watch::channel(None).0,
                settlement: watch::channel(Settlement::default()).0,
                incoming,
                pending_credit: std::sync::Mutex::new(None),
                received: std::sync::Mutex::new((0, false)),
                created: unix_millis(),
                durable: std::sync::atomic::AtomicBool::new(false),
                abort_delivery: std::sync::Mutex::new(AbortDeliveryState::Retryable),
                settled_replay_in_flight: std::sync::atomic::AtomicBool::new(false),
                admission_order: Mutex::new(()),
            }),
            receiver,
        )
    }

    fn binding(&self) -> Option<PeerBinding> {
        *self.peer.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn cancel(&self) {
        // Completed sessions never become cancelled when their lease later drops.
        if !self.settlement.borrow().confirmed() {
            self.abort.send_replace(true);
        }
    }

    fn frame(&self, event: WireEvent) -> PeerFrame {
        PeerFrame::ControlledStream {
            app_id: self.session.owner_app.clone(),
            session_id: self.session.id.clone(),
            generation: self.generation.clone(),
            event,
        }
    }
}

struct Publication {
    endpoint: HostEndpoint,
    owner: Option<Arc<PublicationOwner>>,
}

#[derive(Default)]
struct Tables {
    stopped: bool,
    // This map retains bounded settled owners, so close after output EOF can
    // report the actual cleanup rather than treating absence as confirmation.
    owners: HashMap<String, Arc<Owner>>,
    capabilities: HashMap<[u8; 32], (u64, bool)>,
    publications: HashMap<(String, String), Publication>,
    publication_tasks: HashMap<String, Arc<PublicationOwner>>,
    credits: HashMap<[u8; 32], std::sync::Weak<CreditPool>>,
}

#[cfg(test)]
#[derive(Debug)]
struct TerminalSendObservation {
    peer: [u8; 32],
    transport_generation: u64,
    app_id: String,
    session_id: String,
    stream_generation: String,
    event_kind: &'static str,
    send_succeeded: bool,
}

#[derive(Default)]
pub(super) struct Runtime {
    tables: std::sync::Mutex<Tables>,
    changed: Notify,
    tasks: OwnedServiceTasks,
    pub(super) registration_gate: Mutex<()>,
    #[cfg(test)]
    outgoing_fixture: std::sync::Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    #[cfg(test)]
    terminal_send_observer: std::sync::Mutex<Option<mpsc::Sender<TerminalSendObservation>>>,
}

impl Runtime {
    pub(super) fn package_forwards(&self, app: &str) -> Vec<(String, String)> {
        self.tables()
            .owners
            .values()
            .filter(|o| o.session.owner_app == app)
            .filter_map(|o| o.forward_id.clone().map(|id| (id, o.session.id.clone())))
            .collect()
    }

    fn tables(&self) -> std::sync::MutexGuard<'_, Tables> {
        self.tables
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn insert(&self, owner: Arc<Owner>) -> Result<(), String> {
        let mut tables = self.tables();
        if tables.stopped {
            return Err("Provider is stopping".into());
        }
        if tables.owners.contains_key(&owner.session.id) {
            return Err("session already has an owner".into());
        }
        if tables.owners.len() >= MAX_DURABLE_SESSIONS {
            let oldest = tables
                .owners
                .iter()
                .filter(|(_, owner)| owner.settlement.borrow().confirmed())
                .min_by_key(|(_, owner)| owner.created)
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                tables.owners.remove(&id);
            } else {
                return Err("terminal ownership limit reached".into());
            }
        }
        tables.owners.insert(owner.session.id.clone(), owner);
        Ok(())
    }

    fn owner(&self, session_id: &str) -> Option<Arc<Owner>> {
        self.tables().owners.get(session_id).cloned()
    }
    pub(super) fn has_session(&self, session_id: &str) -> bool {
        self.tables().owners.contains_key(session_id)
    }

    fn credit_pool(&self, peer: [u8; 32]) -> Arc<CreditPool> {
        let mut tables = self.tables();
        if let Some(pool) = tables.credits.get(&peer).and_then(std::sync::Weak::upgrade) {
            return pool;
        }
        tables.credits.retain(|_, pool| pool.strong_count() != 0);
        let pool = Arc::new(CreditPool::default());
        tables.credits.insert(peer, Arc::downgrade(&pool));
        pool
    }

    pub(super) fn hello(&self, peer: [u8; 32], generation: u64, supported: bool) {
        self.tables()
            .capabilities
            .insert(peer, (generation, supported));
        self.changed.notify_waiters();
    }

    pub(super) fn stop(&self) {
        let mut tables = self.tables();
        tables.stopped = true;
        for owner in tables.owners.values() {
            owner.cancel();
        }
        for owner in tables.publication_tasks.values() {
            owner.cancel();
        }
        tables.publications.clear();
        drop(tables);
        self.changed.notify_waiters();
    }

    pub(super) async fn join(&self) {
        self.stop();
        self.tasks.join().await;
    }

    pub(super) fn publication(&self, app_id: &str, tunnel_id: &str) -> Option<HostEndpoint> {
        self.tables()
            .publications
            .get(&(app_id.into(), tunnel_id.into()))
            .map(|publication| publication.endpoint.clone())
    }

    pub(super) fn revoke_app(&self, app_id: &str) {
        let mut tables = self.tables();
        for owner in tables
            .publication_tasks
            .values()
            .filter(|owner| owner.app_id == app_id)
        {
            owner.cancel();
        }
        tables.publications.retain(|(owner, _), _| owner != app_id);
        for owner in tables
            .owners
            .values()
            .filter(|owner| owner.session.owner_app == app_id)
        {
            owner.cancel();
        }
    }

    pub(super) fn set_publication(
        &self,
        app_id: &str,
        tunnel_id: &str,
        endpoint: Option<HostEndpoint>,
    ) {
        let mut tables = self.tables();
        let key = (app_id.into(), tunnel_id.into());
        match endpoint {
            Some(endpoint) if !tables.stopped => {
                let owner = tables.publications.get(&key).and_then(|publication| {
                    (publication.endpoint == endpoint)
                        .then(|| publication.owner.clone())
                        .flatten()
                });
                let previous = tables
                    .publications
                    .insert(key, Publication { endpoint, owner });
                if let Some(previous) = previous
                    && let Some(previous_owner) = previous.owner
                    && !tables.publications.values().any(|publication| {
                        publication
                            .owner
                            .as_ref()
                            .is_some_and(|owner| Arc::ptr_eq(owner, &previous_owner))
                    })
                {
                    previous_owner.cancel();
                }
            }
            Some(_) => {}
            None => {
                if let Some(publication) = tables.publications.remove(&key)
                    && let Some(owner) = publication.owner
                {
                    owner.cancel();
                }
            }
        }
    }
}

pub(super) async fn cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

pub(super) fn stored_shape(control: &Stored) -> bool {
    !control.generation.is_empty()
        && control.generation.len() <= MAX_SESSION_ID_BYTES
        && control
            .cleanup
            .as_ref()
            .is_none_or(|value| value.error.as_ref().is_none_or(|error| error.len() <= 1024))
}

pub(super) fn restart(route: &mut SessionRoute) -> bool {
    if let Some(control) = &mut route.controlled
        && control.cleanup.is_none()
        && !control.abort
    {
        control.abort = true;
        true
    } else {
        false
    }
}

impl CenteralService {
    async fn controlled_send_bytes(
        &self,
        binding: PeerBinding,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            let fixture = self
                .controlled
                .outgoing_fixture
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(fixture) = fixture {
                let observer = self
                    .controlled
                    .terminal_send_observer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let observed = observer.as_ref().and_then(|_| {
                    match serde_json::from_slice::<PeerFrame>(&bytes).ok()? {
                        PeerFrame::ControlledStream {
                            app_id,
                            session_id,
                            generation,
                            event,
                        } => {
                            let event_kind = match event {
                                WireEvent::Abort => "abort",
                                WireEvent::Settled { .. } => "settled",
                                _ => return None,
                            };
                            Some(TerminalSendObservation {
                                peer: binding.peer,
                                transport_generation: binding.generation,
                                app_id,
                                session_id,
                                stream_generation: generation,
                                event_kind,
                                send_succeeded: false,
                            })
                        }
                        _ => None,
                    }
                });
                let result = fixture
                    .send(bytes)
                    .await
                    .map_err(|_| "owned test frame receiver closed".to_string());
                if let (Some(observer), Some(mut observed)) = (observer, observed) {
                    observed.send_succeeded = result.is_ok();
                    // Test-only bounded completion proof, not remote delivery/ACK.
                    observer
                        .try_send(observed)
                        .expect("test terminal-send observer overflow or closure");
                }
                return result;
            }
        }
        self.network
            .as_ref()
            .ok_or_else(|| "network is unavailable".to_string())?
            .send_shared_on_generation(binding.peer, binding.generation, Arc::from(bytes))
            .await
    }

    async fn controlled_send(&self, owner: &Owner, event: WireEvent) -> Result<(), String> {
        let binding = owner
            .binding()
            .ok_or_else(|| "terminal has no admitted peer".to_string())?;
        let bytes = serialize_with_limit(&owner.frame(event), crate::net::MAX_PEER_FRAME_SIZE)
            .map_err(|_| "terminal frame exceeds the transport limit".to_string())?;
        self.controlled_send_bytes(binding, bytes).await
    }

    async fn controlled_store(
        &self,
        owner: &Owner,
        change: impl FnOnce(&mut Stored),
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let Some(routes) = state.session_routes.get_mut(&owner.session.id) else {
            return Err("terminal route disappeared".into());
        };
        let Some(route) = routes.iter_mut().find(|route| {
            route
                .controlled
                .as_ref()
                .is_some_and(|value| value.generation == owner.generation)
        }) else {
            return Err("terminal route generation changed".into());
        };
        let before = route.controlled.clone();
        change(route.controlled.as_mut().expect("matched controlled route"));
        if let Err(error) = self.persist(&state) {
            if let Some(route) =
                state
                    .session_routes
                    .get_mut(&owner.session.id)
                    .and_then(|routes| {
                        routes.iter_mut().find(|route| {
                            route
                                .controlled
                                .as_ref()
                                .is_some_and(|value| value.generation == owner.generation)
                        })
                    })
            {
                route.controlled = before;
            }
            return Err(error);
        }
        Ok(())
    }

    async fn controlled_abort(&self, owner: &Arc<Owner>) {
        self.controlled_abort_delivery(owner, false).await;
    }

    async fn controlled_abort_delivery(&self, owner: &Arc<Owner>, explicit_close: bool) {
        owner.cancel();
        if owner.settlement.borrow().confirmed() {
            return;
        }
        if owner.durable.load(std::sync::atomic::Ordering::Acquire)
            && let Err(error) = self
                .controlled_store(owner, |state| state.abort = true)
                .await
        {
            owner
                .settlement
                .send_modify(|state| state.error = Some(error.clone()));
        }
        if let Some(delivery) = AbortDelivery::begin(owner.clone(), explicit_close) {
            let service = self.clone();
            let owner = owner.clone();
            self.controlled.tasks.spawn(async move {
                // Independent control delivery cannot hold the caller's IPC
                // settlement waiter or the peer event dispatcher behind data IO.
                // The retained guard makes failure/cancellation retryable, not confirmed.
                if matches!(
                    tokio::time::timeout(
                        Duration::from_secs(20),
                        service.send_controlled_abort(&owner),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    delivery.sent();
                }
            });
        }
    }

    pub(super) async fn controlled_disconnect(&self, peer: [u8; 32]) {
        let owners = {
            let mut tables = self.controlled.tables();
            tables.capabilities.remove(&peer);
            tables
                .owners
                .values()
                .filter(|owner| owner.binding().is_some_and(|binding| binding.peer == peer))
                .cloned()
                .collect::<Vec<_>>()
        };
        self.controlled.changed.notify_waiters();
        for owner in owners {
            self.controlled_abort(&owner).await;
        }
    }

    pub(super) async fn controlled_cancel_session(&self, session_id: &str) -> bool {
        let Some(owner) = self.controlled.owner(session_id) else {
            return false;
        };
        self.controlled_abort(&owner).await;
        true
    }

    pub(super) async fn controlled_close_forward(
        &self,
        app_id: &str,
        forward_id: &str,
    ) -> Option<Response> {
        let owner = self
            .controlled
            .tables()
            .owners
            .values()
            .find(|owner| owner.forward_id.as_deref() == Some(forward_id))
            .cloned()?;
        if owner.session.owner_app != app_id {
            return Some(rejected(
                "permission_denied",
                "local forward belongs to another application",
            ));
        }
        let mut settlement = owner.settlement.subscribe();
        if !settlement.borrow().confirmed() {
            // Only an explicit exact-forward Close may solicit cached settlement
            // after a successful Abort send. Ordinary cancellation stays suppressed.
            self.controlled_abort_delivery(&owner, true).await;
        }
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                {
                    let state = settlement.borrow();
                    if state.confirmed() {
                        return Ok(());
                    }
                    if state.local_joined {
                        if state.error.is_some() {
                            return Err(CLOSE_PENDING);
                        }
                        if state
                            .cleanup
                            .as_ref()
                            .is_some_and(|cleanup| !cleanup.confirms_retirement())
                        {
                            // Preserve the negative ACK without waiting for a
                            // timeout or exposing a remote error body. The exact
                            // owner remains available for explicit reconciliation.
                            return Err(CLOSE_REMOTE_FAILED);
                        }
                    }
                }
                if settlement.changed().await.is_err() {
                    return Err(CLOSE_PENDING);
                }
            }
        })
        .await;
        Some(match result {
            Ok(Ok(())) => Response::Applied,
            Ok(Err(message)) => rejected("cleanup_pending", message),
            Err(_) => rejected("cleanup_pending", CLOSE_PENDING),
        })
    }

    pub(super) async fn handle_controlled_frame(
        &self,
        peer: [u8; 32],
        app_id: &str,
        session_id: &str,
        generation: &str,
        event: WireEvent,
    ) {
        let Some(owner) = self.controlled.owner(session_id) else {
            return;
        };
        let Some(binding) = owner.binding() else {
            return;
        };
        if owner.generation != generation
            || owner.session.owner_app != app_id
            || binding.peer != peer
        {
            return;
        }
        let original_transport = self.peer_event_generation == Some((peer, binding.generation));
        let terminal_replay = matches!(&event, WireEvent::Abort | WireEvent::Settled { .. })
            && self
                .peer_event_generation
                .is_some_and(|(event_peer, event_generation)| {
                    event_peer == peer
                        && self.controlled.tables().capabilities.get(&peer)
                            == Some(&(event_generation, true))
                });
        if !original_transport && !terminal_replay {
            return;
        }
        let valid = {
            let state = self.state.lock().await;
            state
                .sessions
                .iter()
                .any(|session| Self::same_session_identity(session, &owner.session))
                && state.session_routes.get(session_id).is_some_and(|routes| {
                    routes.iter().any(|route| {
                        route
                            .controlled
                            .as_ref()
                            .is_some_and(|value| value.generation == generation)
                            && self.session_route_matches_peer(route, &owner.session.target, peer)
                    })
                })
        };
        if !valid {
            return;
        }
        match event {
            WireEvent::Abort => {
                owner.cancel();
                // Receipt of Abort is terminal intent, not another Abort echo.
                {
                    let mut state = owner
                        .abort_delivery
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    *state = match *state {
                        AbortDeliveryState::InFlight { .. } => AbortDeliveryState::InFlight {
                            suppress_repeats: true,
                        },
                        _ => AbortDeliveryState::SentOrReceived,
                    };
                }
                if let Err(error) = self
                    .controlled_store(&owner, |state| state.abort = true)
                    .await
                {
                    owner
                        .settlement
                        .send_modify(|state| state.error = Some(error.clone()));
                }
                // Authentication and route/generation checks above also apply to
                // reconciliation. Replay only this destination's cached outcome;
                // never restart admission or echo Abort back to its sender.
                if owner.forward_id.is_none() {
                    let cleanup = owner.settlement.borrow().cleanup.clone();
                    if let Some(cleanup) = cleanup
                        && let Some(delivery) = SettledReplay::begin(owner.clone())
                    {
                        let service = self.clone();
                        let owner = owner.clone();
                        let reply_binding = PeerBinding {
                            peer,
                            generation: self.peer_event_generation.unwrap().1,
                        };
                        self.controlled.tasks.spawn(async move {
                            let _delivery = delivery;
                            // A full transport queue must not block peer dispatch.
                            let _ = tokio::time::timeout(Duration::from_secs(20), async {
                                let bytes = serialize_with_limit(
                                    &owner.frame(WireEvent::Settled { cleanup }),
                                    crate::net::MAX_PEER_FRAME_SIZE,
                                )
                                .map_err(|_| {
                                    "terminal frame exceeds the transport limit".to_string()
                                })?;
                                service.controlled_send_bytes(reply_binding, bytes).await
                            })
                            .await;
                        });
                    }
                }
            }
            WireEvent::Ready { controlled_host } => {
                if owner.forward_id.is_some() && !*owner.abort.borrow() {
                    owner.ready.send_replace(Some(Ok(controlled_host)));
                }
            }
            WireEvent::Settled { cleanup } => {
                if cleanup
                    .error
                    .as_ref()
                    .is_some_and(|error| error.len() > 1024)
                {
                    return;
                }
                if owner.forward_id.is_some() {
                    if let Some(error) = cleanup.error.as_ref() {
                        owner.ready.send_if_modified(|ready| {
                            if ready.is_none() {
                                *ready = Some(Err(error.clone()));
                                true
                            } else {
                                false
                            }
                        });
                    }
                    if let Err(error) = self
                        .controlled_store(&owner, |state| state.cleanup = Some(cleanup.clone()))
                        .await
                    {
                        owner
                            .settlement
                            .send_modify(|state| state.error = Some(error.clone()));
                    }
                    owner
                        .settlement
                        .send_modify(|state| state.cleanup = Some(cleanup.clone()));
                }
            }
            WireEvent::Data { data } => {
                if *owner.abort.borrow() || owner.settlement.borrow().local_joined {
                    return;
                }
                if !matches!(*owner.ready.borrow(), Some(Ok(true))) {
                    self.controlled_abort(&owner).await;
                    return;
                }
                let valid = match &data {
                    WireData::Payload { sequence, bytes } => {
                        let mut received = owner
                            .received
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        let valid = !received.1
                            && !bytes.is_empty()
                            && bytes.len() <= MAX_TUNNEL_STREAM_CHUNK
                            && received.0.checked_add(1) == Some(*sequence);
                        if valid {
                            received.0 = *sequence;
                        }
                        valid
                    }
                    WireData::Consumed { sequence } => {
                        let mut pending = owner
                            .pending_credit
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if pending
                            .as_ref()
                            .is_some_and(|credit| credit.sequence == *sequence)
                        {
                            pending.take();
                            true
                        } else {
                            return;
                        }
                    }
                    WireData::Eof { last_sequence } => {
                        let mut received = owner
                            .received
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        let valid = !received.1 && received.0 == *last_sequence;
                        if valid {
                            received.1 = true;
                        }
                        valid
                    }
                };
                if valid
                    && let WireData::Eof { last_sequence } = &data
                    && let Err(error) = self
                        .controlled_store(&owner, |state| state.received_eof = Some(*last_sequence))
                        .await
                {
                    owner
                        .settlement
                        .send_modify(|state| state.error = Some(error.clone()));
                    self.controlled_abort(&owner).await;
                    return;
                }
                if !valid || owner.incoming.try_send(data).is_err() {
                    self.controlled_abort(&owner).await;
                }
            }
        }
    }
}

impl CenteralService {
    async fn controlled_target(
        &self,
        target: &Target,
        deadline: Instant,
        require: bool,
    ) -> Result<Option<PeerBinding>, String> {
        loop {
            let changed = self.controlled.changed.notified();
            let state_changed = self.event_notify.notified();
            let peers = {
                let state = self.state.lock().await;
                Self::validate_target(&state, target)
                    .map_err(|_| "terminal target is no longer available".to_string())?;
                if matches!(target, Target::Group { .. }) {
                    return Err("a terminal must target one account or device".into());
                }
                self.resolve_target_transports(&state, target)
            };
            let network = self
                .network
                .as_ref()
                .ok_or_else(|| "network is unavailable".to_string())?;
            // Once an exact selected transport exists, never substitute a sibling
            // merely because its Hello arrived sooner.
            if let Some(peer) = peers.first() {
                let tables = self.controlled.tables();
                if let Some((generation, supported)) = tables.capabilities.get(peer)
                    && network.is_current_generation(peer, *generation)
                {
                    return if *supported {
                        Ok(Some(PeerBinding {
                            peer: *peer,
                            generation: *generation,
                        }))
                    } else if require {
                        Err("The selected device does not support terminal cleanup; update Centeral on that device.".into())
                    } else {
                        Ok(None)
                    };
                }
                if tables.stopped {
                    return Err("Provider is stopping".into());
                }
            }
            tokio::select! {
                _ = changed => {},
                _ = state_changed => {},
                _ = tokio::time::sleep_until(deadline) => return Err("Could not confirm terminal support on the selected device before admission timed out.".into()),
            }
        }
    }

    async fn persist_controlled_outgoing(
        &self,
        owner: &Arc<Owner>,
        binding: PeerBinding,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        if *owner.abort.borrow() {
            return Err("terminal admission cancelled".into());
        }
        Self::validate_target(&state, &owner.session.target)
            .map_err(|_| "terminal target changed before admission".to_string())?;
        let mut routes = Self::target_session_routes(&state, &owner.session.target);
        routes.retain(|route| {
            self.session_route_matches_peer(route, &owner.session.target, binding.peer)
        });
        if routes.is_empty() {
            return Err("selected terminal device is no longer authorized".into());
        }
        // Pin this session to the authenticated selected transport, including
        // account-target callers which have selected their first eligible device.
        for route in &mut routes {
            route.device_id = Some(hex::encode(binding.peer));
            route.controlled = Some(Stored {
                generation: owner.generation.clone(),
                abort: false,
                sent_eof: None,
                received_eof: None,
                cleanup: None,
            });
        }
        let capacity = Self::ensure_session_capacity(&mut state)
            .ok_or_else(|| "durable session limit reached".to_string())?;
        let previous_routes = state
            .session_routes
            .insert(owner.session.id.clone(), routes);
        state.sessions.push(owner.session.clone());
        let event = push_event_with_rollback(
            &mut state,
            &owner.session.owner_app,
            Event::SessionChanged(owner.session.clone()),
        );
        if let Err(error) = local_integration::persist_session(self, &mut state, &owner.session) {
            restore_new_session(
                &mut state,
                NewSessionRollback {
                    session_id: owner.session.id.clone(),
                    previous_routes,
                    capacity,
                    event,
                },
            );
            return Err(error);
        }
        owner
            .durable
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn controlled_payload_send(
        &self,
        owner: Arc<Owner>,
        sequence: u64,
        bytes: Vec<u8>,
    ) -> Result<(), SocketError> {
        let binding = owner
            .binding()
            .ok_or_else(|| "terminal peer is absent".to_string())?;
        let frame = owner.frame(WireEvent::Data {
            data: WireData::Payload { sequence, bytes },
        });
        let bytes = serialize_with_limit(&frame, MAX_CONTROLLED_BYTES)
            .map_err(|_| "terminal payload exceeds aggregate credit".to_string())?;
        let pool = self.controlled.credit_pool(binding.peer);
        let mut abort = owner.abort.subscribe();
        let reserve = async {
            let slot = pool
                .slots
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "terminal credit closed".to_string())?;
            let byte_count = u32::try_from(bytes.len())
                .map_err(|_| "terminal frame size overflow".to_string())?;
            let byte_permit = pool
                .bytes
                .clone()
                .acquire_many_owned(byte_count)
                .await
                .map_err(|_| "terminal byte credit closed".to_string())?;
            {
                let mut pending = owner
                    .pending_credit
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if pending.is_some() {
                    return Err("terminal sent a second unconsumed payload".into());
                }
                *pending = Some(Credit {
                    sequence,
                    _pool: pool,
                    _slot: slot,
                    _bytes: byte_permit,
                });
            }
            self.controlled_send_bytes(binding, bytes)
                .await
                .map_err(SocketError::from)
        };
        tokio::select! {
            biased;
            _ = cancelled(&mut abort) => Err(SocketError::Cancelled),
            result = reserve => result,
        }
    }

    async fn run_controlled_socket(
        &self,
        owner: Arc<Owner>,
        socket: TcpStream,
        incoming: mpsc::Receiver<WireData>,
        finish_write: watch::Receiver<bool>,
    ) -> Result<super::controlled_io::PumpOutcome, SocketError> {
        let (outgoing, mut outbound) = mpsc::channel(2);
        let (finish_read, read_finished) = watch::channel(
            owner.forward_id.is_some() && owner.settlement.borrow().cleanup.is_some(),
        );
        let mut settlement = owner.settlement.subscribe();
        let mut abort = owner.abort.subscribe();
        let pump = super::controlled_io::run(
            socket,
            incoming,
            outgoing,
            abort.clone(),
            read_finished,
            finish_write,
        );
        tokio::pin!(pump);
        let mut send_tasks = tokio::task::JoinSet::new();
        let mut result = None;
        let mut outbound_closed = false;
        let mut pending_payload = None;
        loop {
            if send_tasks.is_empty()
                && let Some((sequence, bytes)) = pending_payload.take()
            {
                let service = self.clone();
                let owner = owner.clone();
                send_tasks.spawn(async move {
                    service
                        .controlled_payload_send(owner, sequence, bytes)
                        .await
                });
            }
            if result.is_some() && outbound_closed && send_tasks.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                _ = cancelled(&mut abort) => {
                    record_socket_failure(&mut result, SocketError::Cancelled);
                    break;
                }
                changed = settlement.changed(), if owner.forward_id.is_some() => {
                    if changed.is_err() { record_socket_failure(&mut result, "terminal settlement owner disappeared".into()); break; }
                    if settlement.borrow().cleanup.is_some() { finish_read.send_replace(true); }
                }
                done = &mut pump, if result.is_none() => {
                    result = Some(match done {
                        Ok(_) if *owner.abort.borrow() => Err(SocketError::Cancelled),
                        other => other.map_err(SocketError::from),
                    });
                }
                done = send_tasks.join_next(), if !send_tasks.is_empty() => {
                    match done {
                        Some(Ok(Ok(()))) => {},
                        Some(Ok(Err(error))) => { record_socket_failure(&mut result, error); break; }
                        Some(Err(error)) => { record_socket_failure(&mut result, SocketError::Failed(error.to_string())); break; }
                        None => {},
                    }
                }
                data = outbound.recv(), if !outbound_closed => {
                    match data {
                        Some(WireData::Payload { sequence, bytes }) => {
                            if pending_payload.replace((sequence, bytes)).is_some() { record_socket_failure(&mut result, "more than one terminal payload is awaiting delivery".into()); break; }
                        }
                        Some(data) => {
                            if let WireData::Eof { last_sequence } = &data
                                && let Err(error) = self.controlled_store(&owner, |state| state.sent_eof = Some(*last_sequence)).await { record_socket_failure(&mut result, SocketError::Failed(error)); break; }
                            let send = self.controlled_send(&owner, WireEvent::Data { data });
                            let sent = tokio::select! { biased; _ = cancelled(&mut abort) => Err(SocketError::Cancelled), result = send => result.map_err(SocketError::from) };
                            if let Err(error) = sent { record_socket_failure(&mut result, error); break; }
                        }
                        None => outbound_closed = true,
                    }
                }
            }
        }
        send_tasks.abort_all();
        while send_tasks.join_next().await.is_some() {}
        owner
            .pending_credit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        result.unwrap_or_else(|| Err("terminal pumps ended without a result".into()))
    }

    pub(super) async fn prepare_controlled_local_forward(
        &self,
        app_id: &str,
        target: Target,
        tunnel_id: String,
        local_echo: bool,
    ) -> Response {
        let deadline = Instant::now() + Duration::from_millis(u64::from(MAX_FORWARD_ADMISSION_MS));
        self.create_controlled_forward(
            app_id,
            target,
            tunnel_id,
            ForwardSetup {
                leased: true,
                require_host: true,
                local_echo,
                binding: None,
                deadline,
            },
        )
        .await
    }

    pub(super) async fn open_local_tcp_forward(
        &self,
        app_id: &str,
        target: Target,
        tunnel_id: String,
        require: bool,
    ) -> Response {
        let deadline = Instant::now() + Duration::from_millis(u64::from(MAX_FORWARD_ADMISSION_MS));
        let selected = self.controlled_target(&target, deadline, require).await;
        match selected {
            Ok(Some(binding)) => {
                let response = self
                    .create_controlled_forward(
                        app_id,
                        target.clone(),
                        tunnel_id.clone(),
                        ForwardSetup {
                            leased: false,
                            require_host: require,
                            local_echo: false,
                            binding: Some(binding),
                            deadline,
                        },
                    )
                    .await;
                if !require
                    && matches!(&response, Response::Error { code, .. } if code == "raw_tunnel")
                {
                    // Pin the selected peer without changing own-device authorization.
                    let exact = match target {
                        Target::Device { .. } => Target::Device {
                            device_id: hex::encode(binding.peer),
                        },
                        _ => Target::AccountDevice {
                            public_key: self.peer_account_id(binding.peer),
                            device_id: hex::encode(binding.peer),
                        },
                    };
                    self.open_raw_local_tcp_forward(app_id, exact, tunnel_id)
                        .await
                } else {
                    response
                }
            }
            Ok(None) | Err(_) if !require => {
                self.open_raw_local_tcp_forward(app_id, target, tunnel_id)
                    .await
            }
            Err(error) => rejected("terminal_support", &error),
            Ok(None) => rejected(
                "terminal_support",
                "Update Centeral on the selected device before opening this terminal.",
            ),
        }
    }

    async fn create_controlled_forward(
        &self,
        app_id: &str,
        target: Target,
        tunnel_id: String,
        setup: ForwardSetup,
    ) -> Response {
        let reservation = self.controlled.registration_gate.lock().await;
        let ForwardSetup {
            leased,
            require_host,
            local_echo,
            binding,
            deadline,
        } = setup;
        if !validate_resource_id(&tunnel_id) {
            return rejected("tunnel", "invalid remote tunnel id");
        }
        {
            let state = self.state.lock().await;
            if let Err(response) = Self::validate_target(&state, &target) {
                return *response;
            }
            if matches!(target, Target::Group { .. }) {
                return rejected("target", "a terminal must select one account or device");
            }
        }
        let permit = match self.active_tunnel_relays.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return rejected("tunnel_limit", "active tunnel relay limit reached"),
        };
        if Instant::now() >= deadline {
            return rejected("terminal_admission", "terminal admission timed out");
        }
        let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await {
            Ok(listener) => listener,
            Err(error) => return rejected("network", &error.to_string()),
        };
        let port = match listener.local_addr() {
            Ok(address) => address.port(),
            Err(error) => return rejected("network", &error.to_string()),
        };
        let lease = if leased {
            let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await {
                Ok(listener) => listener,
                Err(error) => return rejected("network", &error.to_string()),
            };
            let capability = match ControlCapability::generate() {
                Ok(value) => value,
                Err(error) => return rejected("runtime", &error.to_string()),
            };
            Some((listener, capability))
        } else {
            None
        };
        let generation = new_id();
        let forward_id = new_id();
        let session = SessionRecord {
            id: new_id(),
            owner_app: app_id.into(),
            target: target.clone(),
            protocol: "centeral.tunnel.tcp".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Requested,
            created_at: unix_millis(),
            metadata: BTreeMap::from([
                ("tunnel_id".into(), tunnel_id.clone()),
                ("centeral.local_forward".into(), "true".into()),
                (GENERATION_KEY.into(), generation.clone()),
                (REQUIRE_HOST_KEY.into(), require_host.to_string()),
                (LOCAL_ECHO_KEY.into(), local_echo.to_string()),
            ]),
        };
        let record = LocalForwardRecord {
            stream_control_v1: true,
            id: forward_id.clone(),
            session_id: session.id.clone(),
            target,
            tunnel_id,
            host: "127.0.0.1".into(),
            port,
        };
        let prepared = lease
            .as_ref()
            .map(|(listener, capability)| PreparedLocalForward {
                forward_id,
                session_id: session.id.clone(),
                generation: generation.clone(),
                lease: HostEndpoint {
                    port: listener
                        .local_addr()
                        .map(|address| address.port())
                        .unwrap_or(0),
                    capability: capability.clone(),
                },
                admission_timeout_ms: u32::try_from(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis(),
                )
                .unwrap_or(MAX_FORWARD_ADMISSION_MS)
                .clamp(1, MAX_FORWARD_ADMISSION_MS),
            });
        let (owner, incoming) = Owner::new(session, generation, Some(record.id.clone()));
        {
            // Replicated app removal commits and revokes runtime owners under
            // the same state lock; reservation cannot straddle that boundary.
            let mut state = self.state.lock().await;
            if let Err(error) =
                local_integration::retain_forward(self, &mut state, app_id, &record.id)
            {
                return rejected("package_ownership", &error);
            }
            if let Err(error) = self.controlled.insert(owner.clone()) {
                return rejected("tunnel_limit", &error);
            }
        }
        drop(reservation);
        let mut ready = owner.ready.subscribe();
        let service = self.clone();
        let task_owner = owner.clone();
        let task_record = record.clone();
        if !self.controlled.tasks.spawn(async move {
            let _permit = permit;
            service
                .run_controlled_source(
                    task_owner.clone(),
                    incoming,
                    ForwardTask {
                        listener,
                        lease,
                        record: task_record,
                        selected: binding,
                        deadline,
                    },
                )
                .await;
            task_owner
                .settlement
                .send_modify(|state| state.local_joined = true);
        }) {
            owner.settlement.send_modify(|state| {
                state.local_joined = true;
                state.error = Some("Provider is stopping".into());
            });
            return rejected("runtime", "Provider is stopping");
        }
        if let Some(prepared) = prepared {
            return Response::PreparedLocalForward(prepared);
        }
        let admission = tokio::time::timeout_at(deadline, async {
            loop {
                if let Some(result) = ready.borrow().clone() {
                    return result;
                }
                if ready.changed().await.is_err() {
                    return Err("terminal admission owner stopped".into());
                }
            }
        })
        .await;
        match admission {
            Ok(Ok(true)) => Response::LocalForward(record),
            Ok(Ok(false)) => {
                self.controlled_abort(&owner).await;
                rejected(
                    "raw_tunnel",
                    "The selected tunnel is a raw TCP endpoint, not a hosted terminal.",
                )
            }
            Ok(Err(error)) => {
                self.controlled_abort(&owner).await;
                rejected("terminal_admission", &error)
            }
            Err(_) => {
                self.controlled_abort(&owner).await;
                rejected("terminal_admission", "terminal admission timed out")
            }
        }
    }

    async fn send_controlled_abort(&self, owner: &Owner) -> Result<(), String> {
        // A source Request must enqueue first or be permanently dropped before
        // Abort. Destination-origin control never waits on source admission.
        let _order = if owner.forward_id.is_some() {
            Some(owner.admission_order.lock().await)
        } else {
            None
        };
        self.controlled_send(owner, WireEvent::Abort).await
    }

    async fn send_controlled_request(
        &self,
        owner: &Arc<Owner>,
        binding: PeerBinding,
    ) -> Result<(), String> {
        let _order = owner.admission_order.lock().await;
        if *owner.abort.borrow() {
            return Err("terminal admission cancelled".into());
        }
        *owner.peer.lock().unwrap_or_else(|error| error.into_inner()) = Some(binding);
        self.persist_controlled_outgoing(owner, binding).await?;
        if *owner.abort.borrow() {
            return Err("terminal admission cancelled".into());
        }
        owner
            .settlement
            .send_modify(|state| state.remote_started = true);
        let bytes = serialize_with_limit(
            &PeerFrame::SessionRequest {
                app_id: owner.session.owner_app.clone(),
                session: owner.session.clone(),
            },
            crate::net::MAX_PEER_FRAME_SIZE,
        )
        .map_err(|_| "terminal request exceeds limit".to_string())?;
        self.controlled_send_bytes(binding, bytes).await
    }

    async fn run_controlled_source(
        &self,
        owner: Arc<Owner>,
        incoming: mpsc::Receiver<WireData>,
        task: ForwardTask,
    ) {
        let ForwardTask {
            listener,
            lease,
            record,
            selected,
            deadline,
        } = task;
        let mut abort = owner.abort.subscribe();
        let mut lease_tasks = tokio::task::JoinSet::new();
        let mut lease_writer = None;
        let mut lease_ready_sent = false;
        let work = async {
            if let Some((lease_listener, capability)) = lease {
                let authenticate = async {
                    loop {
                        let (mut socket, address) = lease_listener.accept().await.map_err(|error| error.to_string())?;
                        if !address.ip().is_loopback() { continue; }
                        let mut token = [0u8; 32];
                        socket.read_exact(&mut token).await.map_err(|error| error.to_string())?;
                        if token == *capability.as_bytes() { return Ok::<_, String>(socket); }
                    }
                };
                let socket = tokio::select! {
                    biased; _ = cancelled(&mut abort) => return Err("terminal admission cancelled".into()),
                    result = tokio::time::timeout_at(deadline, authenticate) => result.map_err(|_| "terminal lifetime attachment timed out".to_string())??,
                };
                let (mut reader, writer) = socket.into_split(); lease_writer = Some(writer);
                let lease_owner = owner.clone();
                lease_tasks.spawn(async move {
                    let mut byte = [0u8; 1];
                    // EOF or any unexpected post-authentication byte relinquishes
                    // this exact lease. It never observes the data socket's FIN.
                    let _ = reader.read(&mut byte).await;
                    lease_owner.cancel();
                });
            }
            let admit = async {
                let binding = match selected { Some(binding) => binding, None => self.controlled_target(&owner.session.target, deadline, true).await?.ok_or_else(|| "selected Provider lacks terminal support".to_string())? };
                self.send_controlled_request(&owner, binding).await?;
                let mut ready = owner.ready.subscribe();
                loop {
                    let current_ready = ready.borrow().clone();
                    if let Some(result) = current_ready {
                        let controlled_host = result?;
                        if !controlled_host { return Err("The selected tunnel is a raw TCP endpoint, not a hosted terminal.".into()); }
                        self.record_session_status(&owner.session.owner_app, &owner.session.id, SessionStatus::Open).await?;
                        return Ok::<_, String>(());
                    }
                    ready.changed().await.map_err(|_| "terminal admission ended".to_string())?;
                }
            };
            tokio::select! {
                biased; _ = cancelled(&mut abort) => return Err("terminal admission cancelled".into()),
                result = tokio::time::timeout_at(deadline, admit) => result.map_err(|_| "terminal admission timed out".to_string())??,
            }
            if let Some(writer) = &mut lease_writer {
                tokio::time::timeout_at(deadline, write_forward_lease_message(writer, &ForwardLeaseMessage::Ready { generation: owner.generation.clone(), forward: record })).await
                    .map_err(|_| "terminal lifetime response timed out".to_string())?.map_err(|error| error.to_string())?;
                lease_ready_sent = true;
            }
            let accept = tokio::time::timeout(Duration::from_secs(120), listener.accept());
            let (socket, _) = tokio::select! {
                biased; _ = cancelled(&mut abort) => return Err("terminal cancelled".into()),
                result = accept => result.map_err(|_| "local terminal data attachment timed out".to_string())?.map_err(|error| error.to_string())?,
            };
            let (_finish_write, write_finished) = watch::channel(false);
            let outcome = self.run_controlled_socket(owner.clone(), socket, incoming, write_finished).await?;
            if let Some(error) = outcome.write_error { return Err(error); }
            Ok::<_, String>(())
        }.await;
        if let Err(error) = work {
            owner.ready.send_if_modified(|ready| {
                if ready.is_none() {
                    *ready = Some(Err(error.clone()));
                    true
                } else {
                    false
                }
            });
            if !lease_ready_sent && let Some(writer) = &mut lease_writer {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    write_forward_lease_message(
                        writer,
                        &ForwardLeaseMessage::Failed {
                            code: "terminal_admission".into(),
                            message: error.clone(),
                        },
                    ),
                )
                .await;
            }
            self.controlled_abort(&owner).await;
        }
        // Neither an absent peer ACK nor a caller's dropped IPC future can keep
        // local shutdown waiting. A late exact Settled frame updates this watch.
        lease_tasks.abort_all();
        while lease_tasks.join_next().await.is_some() {}
        drop(lease_writer);
        if owner.durable.load(std::sync::atomic::Ordering::Acquire)
            && let Err(error) = self
                .record_session_status(
                    &owner.session.owner_app,
                    &owner.session.id,
                    SessionStatus::Closed,
                )
                .await
        {
            owner
                .settlement
                .send_modify(|state| state.error = Some(error.clone()));
        }
    }
}

impl CenteralService {
    pub(super) async fn handle_controlled_tunnel_request(
        &self,
        peer: [u8; 32],
        app_id: &str,
        session: SessionRecord,
        tunnel: TunnelRecord,
    ) {
        let Some(generation) = session
            .metadata
            .get(GENERATION_KEY)
            .filter(|value| !value.is_empty() && value.len() <= MAX_SESSION_ID_BYTES)
            .cloned()
        else {
            // An old peer cannot reinterpret the controlled host's control port
            // as a raw shell. Reject before making any local connection.
            let _ = self
                .send_transport_frame_to(
                    &[peer],
                    PeerFrame::SessionState {
                        app_id: app_id.into(),
                        session_id: session.id,
                        status: SessionStatus::Rejected,
                    },
                )
                .await;
            return;
        };
        let Some((event_peer, transport_generation)) = self.peer_event_generation else {
            return;
        };
        if event_peer != peer
            || self.controlled.tables().capabilities.get(&peer)
                != Some(&(transport_generation, true))
        {
            return;
        }
        let binding = PeerBinding {
            peer,
            generation: transport_generation,
        };
        if let Some(existing) = self.controlled.owner(&session.id) {
            if existing.generation == generation
                && existing.binding() == Some(binding)
                && Self::same_session_identity(&existing.session, &session)
            {
                let cleanup = existing.settlement.borrow().cleanup.clone();
                let ready = existing.ready.borrow().clone();
                if let Some(cleanup) = cleanup {
                    let _ = self
                        .controlled_send(&existing, WireEvent::Settled { cleanup })
                        .await;
                } else if let Some(Ok(controlled_host)) = ready {
                    let _ = self
                        .controlled_send(&existing, WireEvent::Ready { controlled_host })
                        .await;
                }
            }
            return;
        }
        let permit = match self.active_tunnel_relays.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return,
        };
        let (owner, incoming) = Owner::new(session.clone(), generation.clone(), None);
        *owner.peer.lock().unwrap_or_else(|error| error.into_inner()) = Some(binding);
        if self.controlled.insert(owner.clone()).is_err() {
            return;
        }
        let route = SessionRoute {
            account_public_key: self.peer_account_id(peer),
            device_id: Some(hex::encode(peer)),
            initiated_by_local: false,
            status: SessionStatus::Requested,
            controlled: Some(Stored {
                generation,
                abort: false,
                sent_eof: None,
                received_eof: None,
                cleanup: None,
            }),
        };
        if let Err(error) = self.persist_incoming_tunnel_session(&session, route).await {
            owner.settlement.send_modify(|state| {
                state.local_joined = true;
                state.error = Some(error.clone());
            });
            let _ = self
                .controlled_send(
                    &owner,
                    WireEvent::Settled {
                        cleanup: Cleanup {
                            cancelled: true,
                            ownership: HostOwnership::NotStarted,
                            error: Some("terminal admission was rejected".into()),
                        },
                    },
                )
                .await;
            return;
        }
        owner
            .durable
            .store(true, std::sync::atomic::Ordering::Release);
        let service = self.clone();
        let task_owner = owner.clone();
        if !self.controlled.tasks.spawn(async move {
            let _permit = permit;
            service
                .run_controlled_destination(task_owner.clone(), incoming, tunnel)
                .await;
            task_owner
                .settlement
                .send_modify(|state| state.local_joined = true);
        }) {
            owner.cancel();
            owner.settlement.send_modify(|state| {
                state.local_joined = true;
                state.error = Some("Provider is stopping".into());
            });
        }
    }

    async fn finish_controlled_destination(&self, owner: &Arc<Owner>, mut cleanup: Cleanup) {
        if let Some(error) = &mut cleanup.error
            && error.len() > 1024
        {
            let mut end = 1024;
            while !error.is_char_boundary(end) {
                end -= 1;
            }
            error.truncate(end);
        }
        if let Err(error) = self
            .controlled_store(owner, |state| state.cleanup = Some(cleanup.clone()))
            .await
        {
            owner
                .settlement
                .send_modify(|state| state.error = Some(error.clone()));
        }
        owner
            .settlement
            .send_modify(|state| state.cleanup = Some(cleanup.clone()));
        if let Err(error) = self
            .record_session_status(
                &owner.session.owner_app,
                &owner.session.id,
                SessionStatus::Closed,
            )
            .await
        {
            owner
                .settlement
                .send_modify(|state| state.error = Some(error.clone()));
        }
        let _ = self
            .controlled_send(owner, WireEvent::Settled { cleanup })
            .await;
    }

    async fn run_controlled_destination(
        &self,
        owner: Arc<Owner>,
        incoming: mpsc::Receiver<WireData>,
        tunnel: TunnelRecord,
    ) {
        if tunnel.endpoint_protocol == TunnelEndpointProtocol::Raw {
            // No host is started for endpoint-kind negotiation. Only default
            // legacy callers may subsequently open a separate raw session.
            owner.ready.send_replace(Some(Ok(false)));
            let _ = self
                .controlled_send(
                    &owner,
                    WireEvent::Ready {
                        controlled_host: false,
                    },
                )
                .await;
            self.finish_controlled_destination(
                &owner,
                Cleanup {
                    cancelled: false,
                    ownership: HostOwnership::NotStarted,
                    error: None,
                },
            )
            .await;
            return;
        }
        let Some(endpoint) = self
            .controlled
            .publication(&owner.session.owner_app, &tunnel.id)
        else {
            self.finish_controlled_destination(
                &owner,
                Cleanup {
                    cancelled: true,
                    ownership: HostOwnership::NotStarted,
                    error: Some("The selected shell publication is no longer running.".into()),
                },
            )
            .await;
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(u64::from(MAX_FORWARD_ADMISSION_MS));
        let mut abort = owner.abort.subscribe();
        let connected = tokio::select! {
            biased;
            _ = cancelled(&mut abort) => Err("terminal admission cancelled".into()),
            result = tokio::time::timeout_at(deadline, super::controlled_host::HostControl::connect(&endpoint, &owner.session.id, &owner.generation)) => result.map_err(|_| "local host connection timed out".to_string()).and_then(|result| result),
        };
        let mut host = match connected {
            Ok(host) => host,
            Err(error) => {
                self.finish_controlled_destination(
                    &owner,
                    Cleanup {
                        cancelled: true,
                        ownership: HostOwnership::NotStarted,
                        error: Some(error),
                    },
                )
                .await;
                return;
            }
        };
        let local_echo = owner
            .session
            .metadata
            .get(LOCAL_ECHO_KEY)
            .is_some_and(|value| value == "true");
        let socket = match host
            .admit(&endpoint, local_echo, deadline, &mut abort)
            .await
        {
            Ok(socket) => socket,
            Err(error) => {
                let result = host.cancel_and_retire().await;
                let cleanup = match result {
                    Ok((reason, error)) => Cleanup {
                        cancelled: reason == CleanupReason::Cancelled,
                        ownership: HostOwnership::MayHaveStarted,
                        error,
                    },
                    Err(cleanup_error) => Cleanup {
                        cancelled: true,
                        ownership: HostOwnership::MayHaveStarted,
                        error: Some(format!("{error}; {cleanup_error}")),
                    },
                };
                self.finish_controlled_destination(&owner, cleanup).await;
                return;
            }
        };
        owner
            .settlement
            .send_modify(|state| state.remote_started = true);
        if let Err(error) = self
            .record_session_status(
                &owner.session.owner_app,
                &owner.session.id,
                SessionStatus::Open,
            )
            .await
        {
            owner.cancel();
            let cleanup = match host.cancel_and_retire().await {
                Ok((_, error)) => Cleanup {
                    cancelled: true,
                    ownership: HostOwnership::MayHaveStarted,
                    error,
                },
                Err(cleanup_error) => Cleanup {
                    cancelled: true,
                    ownership: HostOwnership::MayHaveStarted,
                    error: Some(cleanup_error),
                },
            };
            owner
                .settlement
                .send_modify(|state| state.error = Some(error.clone()));
            self.finish_controlled_destination(&owner, cleanup).await;
            return;
        }
        owner.ready.send_replace(Some(Ok(true)));
        if self
            .controlled_send(
                &owner,
                WireEvent::Ready {
                    controlled_host: true,
                },
            )
            .await
            .is_err()
        {
            owner.cancel();
        }
        let (finish_write, write_finished) = watch::channel(false);
        let pumps = self.run_controlled_socket(owner.clone(), socket, incoming, write_finished);
        tokio::pin!(pumps);
        let mut pump_result = None;
        let cleanup = {
            let natural = host.cleanup(false);
            tokio::pin!(natural);
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled(&mut abort) => break None,
                    result = &mut natural => break Some(result),
                    result = &mut pumps, if pump_result.is_none() => {
                        let failed = result.is_err(); pump_result = Some(result);
                        if failed { owner.cancel(); }
                    }
                }
            }
        };
        let cleanup = match cleanup {
            Some(Ok((reason, error))) => {
                // Child cleanup and data EOF travel independently. End only the
                // now-unneeded stdin writer; stdout still drains and earns ACKs.
                finish_write.send_replace(true);
                let outcome = match pump_result {
                    Some(result) => result,
                    None => pumps.await,
                };
                let cancelled = reason == CleanupReason::Cancelled
                    || matches!(&outcome, Err(SocketError::Cancelled));
                let error = error.or(match outcome {
                    Err(SocketError::Failed(error)) => Some(error),
                    // Host cleanup was already acknowledged; late cancellation
                    // discards remaining output without reopening process ownership.
                    Err(SocketError::Cancelled) | Ok(_) => None,
                });
                host.retire().await;
                Cleanup {
                    cancelled,
                    ownership: HostOwnership::MayHaveStarted,
                    error,
                }
            }
            Some(Err(error)) => {
                owner.cancel();
                if pump_result.is_none() {
                    let _ = pumps.await;
                }
                host.retire().await;
                Cleanup {
                    cancelled: true,
                    ownership: HostOwnership::MayHaveStarted,
                    error: Some(error),
                }
            }
            None => {
                // Keep the data socket owned while Cancel reaches the independent
                // host and its bounded cleanup ACK is observed. Dropping data first
                // can turn intentional cancellation into a host input EOF error.
                // The host's Cancel path does not require data EOF to finish.
                let host_cleanup = host.cancel_and_retire().await;
                let outcome = match pump_result {
                    Some(result) => result,
                    None => pumps.await,
                };
                let mut cleanup = match host_cleanup {
                    Ok((reason, error)) => Cleanup {
                        cancelled: reason == CleanupReason::Cancelled,
                        ownership: HostOwnership::MayHaveStarted,
                        error,
                    },
                    Err(error) => Cleanup {
                        cancelled: true,
                        ownership: HostOwnership::MayHaveStarted,
                        error: Some(error),
                    },
                };
                // A clean host ACK cannot erase an earlier real pump failure.
                if cleanup.error.is_none()
                    && let Err(SocketError::Failed(error)) = outcome
                {
                    cleanup.error = Some(error);
                }
                cleanup
            }
        };
        self.finish_controlled_destination(&owner, cleanup).await;
    }

    pub(super) fn controlled_replay_current(
        &self,
        state: &ServiceState,
        peer: [u8; 32],
        app_id: &str,
        session_id: &str,
        generation: &str,
        event: &WireEvent,
    ) -> bool {
        state
            .sessions
            .iter()
            .find(|session| session.id == session_id && session.owner_app == app_id)
            .is_some_and(|session| {
                state.session_routes.get(session_id).is_some_and(|routes| {
                    routes.iter().any(|route| {
                        self.session_route_matches_peer(route, &session.target, peer)
                            && route.controlled.as_ref().is_some_and(|stored| {
                                stored.generation == generation
                                    && match event {
                                        WireEvent::Abort => stored.cleanup.is_none(),
                                        WireEvent::Settled { cleanup } => {
                                            stored.cleanup.as_ref() == Some(cleanup)
                                        }
                                        WireEvent::Ready { .. } | WireEvent::Data { .. } => false,
                                    }
                            })
                    })
                })
            })
    }

    pub(super) async fn replay_controlled_session(
        &self,
        peer: [u8; 32],
        session_id: &str,
    ) -> Result<bool, String> {
        let frame = {
            let state = self.state.lock().await;
            let Some(session) = state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
            else {
                return Ok(false);
            };
            let Some(route) = state.session_routes.get(session_id).and_then(|routes| {
                routes
                    .iter()
                    .find(|route| self.session_route_matches_peer(route, &session.target, peer))
            }) else {
                return Ok(false);
            };
            let Some(stored) = &route.controlled else {
                return Ok(false);
            };
            if !stored.abort
                && stored.cleanup.is_none()
                && self.controlled.owner(session_id).is_some_and(|owner| {
                    !*owner.abort.borrow()
                        && owner.binding().is_some_and(|binding| {
                            binding.peer == peer
                                && self.controlled.tables().capabilities.get(&peer)
                                    == Some(&(binding.generation, true))
                        })
                })
            {
                return Ok(true); // An ordinary replay refresh does not cancel a live generation.
            }
            let event = if let Some(cleanup) = &stored.cleanup {
                WireEvent::Settled {
                    cleanup: cleanup.clone(),
                }
            } else {
                // Never replay a Begin, a payload, or even a fresh Open for a
                // previously admitted process after transport replacement.
                WireEvent::Abort
            };
            PeerFrame::ControlledStream {
                app_id: session.owner_app.clone(),
                session_id: session_id.into(),
                generation: stored.generation.clone(),
                event,
            }
        };
        // Only positively negotiated peers understand this frame. A replacement
        // legacy peer is not probed by sending an unknown variant.
        let supported = self
            .controlled
            .tables()
            .capabilities
            .get(&peer)
            .is_some_and(|(_, supported)| *supported);
        if supported {
            self.send_transport_frame_to(&[peer], frame).await?;
        }
        Ok(true)
    }

    pub(super) fn controlled_incoming_still_allowed(
        state: &ServiceState,
        session: &SessionRecord,
        route: &SessionRoute,
    ) -> bool {
        if route.controlled.is_none() {
            return true;
        }
        let Some(device) = route.device_id.as_ref() else {
            return false;
        };
        if !Self::incoming_target_allowed(state, &route.account_public_key, &session.target) {
            return false;
        }
        let Some(id) = session.metadata.get("tunnel_id") else {
            return false;
        };
        state
            .tunnels
            .iter()
            .filter(|tunnel| {
                tunnel.owner_app == session.owner_app
                    && tunnel.id == *id
                    && tunnel.transport == TunnelTransport::Tcp
            })
            .any(|tunnel| {
                tunnel.allowed.iter().any(|target| match target {
                    Target::Account { public_key } => public_key == &route.account_public_key,
                    Target::AccountDevice {
                        public_key,
                        device_id,
                    } => public_key == &route.account_public_key && device_id == device,
                    Target::Device { device_id } => device_id == device,
                    Target::Group { group_id } => state.groups.iter().any(|group| {
                        group.id == *group_id
                            && group
                                .members
                                .iter()
                                .any(|member| member.public_key == route.account_public_key)
                    }),
                }) || state
                    .devices
                    .iter()
                    .any(|entry| entry.id == *device && !entry.revoked)
            })
    }
}

impl CenteralService {
    pub(super) async fn controlled_legacy_terminal(
        &self,
        peer: [u8; 32],
        app_id: &str,
        session_id: &str,
    ) -> bool {
        let Some(owner) = self.controlled.owner(session_id) else {
            return false;
        };
        let generation = owner.generation.clone();
        self.handle_controlled_frame(peer, app_id, session_id, &generation, WireEvent::Abort)
            .await;
        if *owner.abort.borrow() {
            owner.ready.send_if_modified(|ready| {
                if ready.is_none() {
                    *ready = Some(Err(
                        "The selected terminal session was closed or rejected.".into()
                    ));
                    true
                } else {
                    false
                }
            });
        }
        true
    }
}

#[cfg(test)]
mod tests {
    // Insert this fragment inside service::controlled::tests.
    use centeral_sdk::protocol::PreparedTunnelPublication;
    use centeral_sdk::publication_lease::{
        PublicationLeaseMessage, read_publication_lease_message,
    };

    const PUBLICATION_TEST_APP: &str = "owned.publication.tests";

    async fn with_publication_service<F, Fut>(scenario: F)
    where
        F: FnOnce(CenteralService, PathBuf) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        with_publication_service_timeout(Duration::from_secs(30), scenario).await;
    }

    async fn with_publication_service_timeout<F, Fut>(scenario_timeout: Duration, scenario: F)
    where
        F: FnOnce(CenteralService, PathBuf) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let service = CenteralService::open(base.clone()).unwrap();
        let mut task = tokio::spawn(scenario(service.clone(), base));
        let scenario_started = std::time::Instant::now();
        let outcome = match tokio::time::timeout(scenario_timeout, &mut task).await {
            Ok(outcome) => Some(outcome),
            Err(_) => {
                let timeout_observed = scenario_started.elapsed();
                let abort_started = std::time::Instant::now();
                task.abort();
                let _ = task.await;
                let abort_join_elapsed = abort_started.elapsed();
                {
                    use std::io::Write as _;
                    let mut stderr = std::io::stderr().lock();
                    let _ = writeln!(
                        stderr,
                        "publication_scenario_timeout timeout_observed_elapsed_ms={} abort_join_elapsed_ms={}",
                        timeout_observed.as_millis(),
                        abort_join_elapsed.as_millis(),
                    );
                }
                None
            }
        };
        // Retain the scenario failure until all its socket owners and the
        // dedicated backend have had their ordinary shutdown barrier.
        let joined = tokio::time::timeout(Duration::from_secs(10), service.controlled.join()).await;
        if joined.is_err() {
            // Failure cleanup is confined to this fixture's retained tasks.
            // Keep the original join timeout below as a failing assertion.
            service.controlled.tasks.shutdown().await;
        }
        let backend =
            tokio::time::timeout(Duration::from_secs(10), service.backends.shutdown()).await;
        assert!(joined.is_ok(), "publication workers did not join");
        backend.expect("backend shutdown timed out").unwrap();
        assert!(service.controlled.tasks.is_finished());
        assert!(service.controlled.tables().publication_tasks.is_empty());
        outcome.expect("publication scenario timed out").unwrap();
    }

    async fn publication_test_registration(id: &str) -> (TunnelRegistration, TcpListener) {
        let host = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let registration = TunnelRegistration {
            id: id.into(),
            display_name: "Owned shell".into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: host.local_addr().unwrap().port(),
            control_capability: Some(ControlCapability::generate().unwrap()),
        };
        (registration, host)
    }

    async fn prepare_publication_test(
        service: &CenteralService,
        registration: TunnelRegistration,
    ) -> PreparedTunnelPublication {
        match service
            .handle(
                PUBLICATION_TEST_APP,
                Request::PrepareControlledTunnelPublication(registration),
            )
            .await
        {
            Response::PreparedTunnelPublication(prepared) => prepared,
            Response::Error { code, message } => panic!("prepare failed ({code}): {message}"),
            _ => panic!("prepare returned the wrong response kind"),
        }
    }

    async fn connect_publication_test(prepared: &PreparedTunnelPublication) -> TcpStream {
        tokio::time::timeout(
            Duration::from_secs(3),
            TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, prepared.lease.port)),
        )
        .await
        .expect("lease connection timed out")
        .unwrap()
    }

    async fn authenticate_publication_test(
        socket: &mut TcpStream,
        prepared: &PreparedTunnelPublication,
    ) -> PublicationLeaseMessage {
        tokio::time::timeout(Duration::from_secs(3), async {
            socket
                .write_all(prepared.lease.capability.as_bytes())
                .await
                .unwrap();
            read_publication_lease_message(socket)
                .await
                .unwrap()
                .expect("lease closed before its admission receipt")
        })
        .await
        .expect("publication admission timed out")
    }

    async fn admit_publication_test(
        service: &CenteralService,
        registration: TunnelRegistration,
    ) -> (PreparedTunnelPublication, TcpStream, Arc<PublicationOwner>) {
        let prepared = prepare_publication_test(service, registration).await;
        let mut socket = connect_publication_test(&prepared).await;
        let reply = authenticate_publication_test(&mut socket, &prepared).await;
        assert!(matches!(
            reply,
            PublicationLeaseMessage::Ready { generation, tunnel_id }
                if generation == prepared.generation && tunnel_id == prepared.tunnel.id
        ));
        let owner = service
            .controlled
            .publication_owner(PUBLICATION_TEST_APP, &prepared.tunnel.id)
            .expect("admitted publication has no runtime owner");
        assert_eq!(owner.generation, prepared.generation);
        (prepared, socket, owner)
    }

    async fn publication_test_tunnels(service: &CenteralService) -> Vec<TunnelRecord> {
        match service
            .handle(PUBLICATION_TEST_APP, Request::ListTunnels)
            .await
        {
            Response::Tunnels(tunnels) => tunnels,
            _ => panic!("tunnel list returned the wrong response kind"),
        }
    }

    async fn retire_publication_test(
        service: &CenteralService,
        registration: &TunnelRegistration,
        prepared: &PreparedTunnelPublication,
        retirement: Option<TunnelRetirement>,
    ) -> Response {
        service
            .handle(
                PUBLICATION_TEST_APP,
                Request::RetireTunnelPublication {
                    tunnel_id: registration.id.clone(),
                    control_capability: registration.control_capability.clone().unwrap(),
                    generation: prepared.generation.clone(),
                    retirement,
                },
            )
            .await
    }

    async fn publication_test_finished(owner: &PublicationOwner) -> Result<(), String> {
        tokio::time::timeout(Duration::from_secs(5), owner.wait_finished())
            .await
            .expect("publication worker did not finish")
    }

    struct PublicationPersistenceBlock {
        base: PathBuf,
        backup: PathBuf,
        restored: bool,
    }

    impl PublicationPersistenceBlock {
        fn new(base: &Path) -> Self {
            let source = base.join("service");
            let backup = base.join("service.publication-test-backup");
            std::fs::rename(&source, &backup).unwrap();
            if let Err(error) = std::fs::write(&source, b"not a directory") {
                std::fs::rename(&backup, &source).unwrap();
                panic!("could not obstruct isolated registry persistence: {error}");
            }
            Self {
                base: base.into(),
                backup,
                restored: false,
            }
        }

        fn restore(&mut self) {
            if !self.restored {
                std::fs::remove_file(self.base.join("service")).unwrap();
                std::fs::rename(&self.backup, self.base.join("service")).unwrap();
                self.restored = true;
            }
        }
    }

    impl Drop for PublicationPersistenceBlock {
        fn drop(&mut self) {
            self.restore();
        }
    }

    #[tokio::test]
    async fn owned_publication_competing_leases_admit_exactly_one_runtime() {
        with_publication_service(|service, _| async move {
            let (first_registration, _first_host) =
                publication_test_registration("competing").await;
            let (second_registration, _second_host) =
                publication_test_registration("competing").await;
            let first = prepare_publication_test(&service, first_registration.clone()).await;
            let second = prepare_publication_test(&service, second_registration.clone()).await;
            let mut first_socket = connect_publication_test(&first).await;
            let mut second_socket = connect_publication_test(&second).await;
            let barrier = tokio::sync::Barrier::new(2);
            let (first_reply, second_reply) = tokio::join!(
                async {
                    barrier.wait().await;
                    authenticate_publication_test(&mut first_socket, &first).await
                },
                async {
                    barrier.wait().await;
                    authenticate_publication_test(&mut second_socket, &second).await
                },
            );
            let first_won = matches!(&first_reply, PublicationLeaseMessage::Ready { .. });
            let second_won = matches!(&second_reply, PublicationLeaseMessage::Ready { .. });
            assert_ne!(
                first_won, second_won,
                "both competing runtime claims had the same outcome"
            );
            let (winner, registration, loser_reply) = if first_won {
                (&first, &first_registration, &second_reply)
            } else {
                (&second, &second_registration, &first_reply)
            };
            assert!(matches!(
                loser_reply,
                PublicationLeaseMessage::Failed { code, .. } if code == "publication_owned"
            ));
            let owner = service
                .controlled
                .publication_owner(PUBLICATION_TEST_APP, "competing")
                .unwrap();
            assert_eq!(owner.generation, winner.generation);
            assert_eq!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, "competing")
                    .unwrap(),
                HostEndpoint {
                    port: registration.port,
                    capability: registration.control_capability.clone().unwrap(),
                },
            );
            let tunnels = publication_test_tunnels(&service).await;
            assert_eq!(tunnels.len(), 1);
            assert_eq!(tunnels[0].port, registration.port);
            assert_eq!(
                retire_publication_test(&service, registration, winner, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&owner).await.is_ok());
            assert!(publication_test_tunnels(&service).await.is_empty());
            // Neither candidate socket was dropped before arbitration finished.
            drop((first_socket, second_socket));
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_unattached_reservation_never_registers_a_tunnel() {
        with_publication_service(|service, _| async move {
            let (never_attached, _unused_host) =
                publication_test_registration("never-attached").await;
            let never_prepared = prepare_publication_test(&service, never_attached.clone()).await;
            let never_owner = service
                .controlled
                .tables()
                .publication_tasks
                .get(&never_prepared.generation)
                .unwrap()
                .clone();
            assert_eq!(
                retire_publication_test(&service, &never_attached, &never_prepared, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&never_owner).await.is_ok());
            assert!(
                !service
                    .controlled
                    .tables()
                    .publication_tasks
                    .contains_key(&never_prepared.generation)
            );
            assert!(publication_test_tunnels(&service).await.is_empty());

            let (registration, _host) = publication_test_registration("unattached").await;
            let prepared = prepare_publication_test(&service, registration.clone()).await;
            let pending = service
                .controlled
                .tables()
                .publication_tasks
                .get(&prepared.generation)
                .unwrap()
                .clone();
            assert!(publication_test_tunnels(&service).await.is_empty());
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, "unattached")
                    .is_none()
            );
            assert!(
                service
                    .controlled
                    .publication_owner(PUBLICATION_TEST_APP, "unattached")
                    .is_none()
            );
            // Keep an incomplete authentication token on a real open socket;
            // retirement must not wait for the sender to finish or disconnect.
            let mut socket = connect_publication_test(&prepared).await;
            socket
                .write_all(&prepared.lease.capability.as_bytes()[..8])
                .await
                .unwrap();
            assert_eq!(
                retire_publication_test(&service, &registration, &prepared, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&pending).await.is_ok());
            assert!(publication_test_tunnels(&service).await.is_empty());
            assert!(
                !service
                    .controlled
                    .tables()
                    .publication_tasks
                    .contains_key(&prepared.generation)
            );
            assert!(service.controlled.tasks.is_finished());
            let mut byte = [0u8; 1];
            let closed = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut byte))
                .await
                .expect("partially authenticated lease socket remained open");
            assert!(matches!(closed, Ok(0) | Err(_)));
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_socket_exit_allows_same_endpoint_successor_and_fences_old_generation()
     {
        with_publication_service(|service, _| async move {
            let (registration, _host) = publication_test_registration("same-endpoint").await;
            let resource_id = "hosts/owned-device/same-endpoint";
            assert!(matches!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::RegisterResource(ResourceRegistration {
                            id: resource_id.into(),
                            display_name: "Shell".into(),
                            kind: ResourceKind::KeyValue,
                            metadata: BTreeMap::new(),
                        }),
                    )
                    .await,
                Response::Resource(_),
            ));
            assert_eq!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::KvPut {
                            resource_id: resource_id.into(),
                            key: "service".into(),
                            value: b"successor-active".to_vec(),
                        }
                    )
                    .await,
                Response::Applied,
            );
            let (first, first_socket, first_owner) =
                admit_publication_test(&service, registration.clone()).await;
            drop(first_socket);
            assert!(publication_test_finished(&first_owner).await.is_ok());
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, &registration.id)
                    .is_none()
            );
            assert!(publication_test_tunnels(&service).await.is_empty());

            // Keep both the host port and capability identical; generation is
            // the only identity that can distinguish this successor.
            let (second, second_socket, second_owner) =
                admit_publication_test(&service, registration.clone()).await;
            assert_ne!(first.generation, second.generation);
            assert_eq!(
                first_owner.endpoint, second_owner.endpoint,
                "test did not preserve the same endpoint capability",
            );
            let stale = retire_publication_test(
                &service,
                &registration,
                &first,
                Some(TunnelRetirement {
                    resource_id: resource_id.into(),
                    key: "service".into(),
                    value: b"stale-inactive".to_vec(),
                }),
            )
            .await;
            assert!(matches!(
                stale,
                Response::Error { code, .. } if code == "publication_replaced"
            ));
            assert!(!second_owner.is_cancelled());
            assert_eq!(
                service
                    .controlled
                    .publication_owner(PUBLICATION_TEST_APP, &registration.id)
                    .unwrap()
                    .generation,
                second.generation,
            );
            assert_eq!(publication_test_tunnels(&service).await.len(), 1);
            assert_eq!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::KvGet {
                            resource_id: resource_id.into(),
                            key: "service".into(),
                        }
                    )
                    .await,
                Response::Value(Some(b"successor-active".to_vec())),
            );
            assert_eq!(
                retire_publication_test(&service, &registration, &second, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&second_owner).await.is_ok());
            drop(second_socket);
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_metadata_retry_keeps_lease_and_rejects_unowned_replacement() {
        with_publication_service(|service, _| async move {
            let (mut registration, _host) = publication_test_registration("metadata").await;
            let (prepared, socket, owner) =
                admit_publication_test(&service, registration.clone()).await;
            // A real legacy metadata update and its idempotent retry keep the
            // existing owned lease rather than creating a second owner.
            registration.display_name = "Renamed shell".into();
            for _ in 0..2 {
                assert!(matches!(
                    service.handle(
                        PUBLICATION_TEST_APP,
                        Request::RegisterTunnel(registration.clone()),
                    ).await,
                    Response::Tunnel(tunnel) if tunnel.display_name == "Renamed shell",
                ));
                assert_eq!(
                    service
                        .controlled
                        .publication_owner(PUBLICATION_TEST_APP, &registration.id)
                        .unwrap()
                        .generation,
                    prepared.generation,
                );
            }
            let (replacement, _replacement_host) =
                publication_test_registration(&registration.id).await;
            let replies = [
                service
                    .handle(PUBLICATION_TEST_APP, Request::RegisterTunnel(replacement))
                    .await,
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::RemoveTunnel {
                            tunnel_id: registration.id.clone(),
                        },
                    )
                    .await,
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::RemoveControlledTunnel {
                            tunnel_id: registration.id.clone(),
                            control_capability: registration.control_capability.clone().unwrap(),
                            retirement: None,
                        },
                    )
                    .await,
            ];
            for reply in replies {
                assert!(matches!(
                    reply,
                    Response::Error { code, .. } if code == "publication_owned"
                ));
            }
            assert!(!owner.is_cancelled());
            let record = publication_test_tunnels(&service).await;
            assert_eq!(record.len(), 1);
            assert_eq!(record[0].display_name, "Renamed shell");
            assert_eq!(record[0].port, registration.port);
            assert_eq!(
                retire_publication_test(&service, &registration, &prepared, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&owner).await.is_ok());
            drop(socket);
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_preserves_legacy_replacement_and_explicit_exact_owner_upgrade() {
        with_publication_service(|service, _| async move {
            let (first, _first_host) = publication_test_registration("legacy").await;
            let (second, _second_host) = publication_test_registration("legacy").await;
            for registration in [&first, &second] {
                assert!(matches!(
                    service
                        .handle(
                            PUBLICATION_TEST_APP,
                            Request::RegisterTunnel(registration.clone()),
                        )
                        .await,
                    Response::Tunnel(_),
                ));
            }
            assert_eq!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, "legacy")
                    .unwrap()
                    .capability,
                second.control_capability.clone().unwrap(),
            );
            let (prepared, socket, owner) = admit_publication_test(&service, second.clone()).await;
            assert_eq!(owner.generation, prepared.generation);
            assert_eq!(publication_test_tunnels(&service).await.len(), 1);
            assert_eq!(
                retire_publication_test(&service, &second, &prepared, None).await,
                Response::Applied,
            );
            drop(socket);

            // A persisted raw registration has no controlled owner capability
            // and is never silently taken over by a claimed shell.
            let (mut raw, _raw_host) = publication_test_registration("raw").await;
            raw.control_capability = None;
            assert!(matches!(
                service
                    .handle(PUBLICATION_TEST_APP, Request::RegisterTunnel(raw.clone()))
                    .await,
                Response::Tunnel(_),
            ));
            let (new_controlled, _new_host) = publication_test_registration("raw").await;
            let candidate = prepare_publication_test(&service, new_controlled).await;
            let mut candidate_socket = connect_publication_test(&candidate).await;
            assert!(matches!(
                authenticate_publication_test(&mut candidate_socket, &candidate).await,
                PublicationLeaseMessage::Failed { code, .. } if code == "publication_owned"
            ));
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, "raw")
                    .is_none()
            );
            let records = publication_test_tunnels(&service).await;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].endpoint_protocol, TunnelEndpointProtocol::Raw);
            assert_eq!(records[0].port, raw.port);
            assert_eq!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::RemoveTunnel {
                            tunnel_id: "raw".into()
                        },
                    )
                    .await,
                Response::Applied,
            );
            drop(candidate_socket);
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_admission_storage_failure_does_not_publish_or_strand_a_claim() {
        with_publication_service(|service, base| async move {
            // Create the ordinary registry through the production request path.
            assert!(matches!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                            display_name: "Publication tests".into(),
                            protocols: Vec::new(),
                        },)
                    )
                    .await,
                Response::App(_),
            ));
            let (registration, _host) = publication_test_registration("storage-admission").await;
            let prepared = prepare_publication_test(&service, registration.clone()).await;
            let pending = service
                .controlled
                .tables()
                .publication_tasks
                .get(&prepared.generation)
                .unwrap()
                .clone();
            let mut obstruction = PublicationPersistenceBlock::new(&base);
            let mut socket = connect_publication_test(&prepared).await;
            let reply = authenticate_publication_test(&mut socket, &prepared).await;
            let worker_result = publication_test_finished(&pending).await;
            obstruction.restore();
            assert!(matches!(
                reply,
                PublicationLeaseMessage::Failed { code, .. } if code == "storage"
            ));
            assert!(worker_result.is_err());
            assert!(publication_test_tunnels(&service).await.is_empty());
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, &registration.id)
                    .is_none()
            );
            assert!(
                service
                    .controlled
                    .publication_owner(PUBLICATION_TEST_APP, &registration.id)
                    .is_none()
            );
            assert!(
                !service
                    .controlled
                    .tables()
                    .publication_tasks
                    .contains_key(&prepared.generation)
            );
            drop(socket);

            let (successor, successor_socket, successor_owner) =
                admit_publication_test(&service, registration.clone()).await;
            assert_ne!(prepared.generation, successor.generation);
            assert_eq!(
                retire_publication_test(&service, &registration, &successor, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&successor_owner).await.is_ok());
            drop(successor_socket);
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_exit_with_storage_failure_releases_runtime_and_allows_successor() {
        with_publication_service(|service, base| async move {
            let (registration, _host) = publication_test_registration("storage-exit").await;
            let (prepared, socket, owner) =
                admit_publication_test(&service, registration.clone()).await;
            let mut obstruction = PublicationPersistenceBlock::new(&base);
            drop(socket);
            let worker_result = publication_test_finished(&owner).await;
            obstruction.restore();
            assert!(
                worker_result.is_err(),
                "failed persistence was reported as clean retirement"
            );
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, &registration.id)
                    .is_none()
            );
            assert!(
                service
                    .controlled
                    .publication_owner(PUBLICATION_TEST_APP, &registration.id)
                    .is_none()
            );
            // The failed disk mutation remains visible as a historical record;
            // it cannot act as a live publication or strand the next runtime.
            assert_eq!(publication_test_tunnels(&service).await.len(), 1);
            let (successor, successor_socket, successor_owner) =
                admit_publication_test(&service, registration.clone()).await;
            assert_ne!(prepared.generation, successor.generation);
            assert_eq!(publication_test_tunnels(&service).await.len(), 1);
            assert_eq!(
                retire_publication_test(&service, &registration, &successor, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&successor_owner).await.is_ok());
            drop(successor_socket);
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_provider_stop_joins_live_and_pending_leases() {
        with_publication_service(|service, _| async move {
            let (live_registration, _live_host) = publication_test_registration("stop-live").await;
            let (_live_prepared, mut live_socket, live_owner) =
                admit_publication_test(&service, live_registration).await;
            let (pending_registration, _pending_host) =
                publication_test_registration("stop-pending").await;
            let pending = prepare_publication_test(&service, pending_registration.clone()).await;
            let pending_owner = service
                .controlled
                .tables()
                .publication_tasks
                .get(&pending.generation)
                .unwrap()
                .clone();
            let mut pending_socket = connect_publication_test(&pending).await;
            pending_socket
                .write_all(&pending.lease.capability.as_bytes()[..8])
                .await
                .unwrap();
            // Keep a real, incomplete authentication connection open during stop.
            tokio::time::timeout(Duration::from_secs(5), service.controlled.join())
                .await
                .expect("Provider stop left publication workers running");
            assert!(service.controlled.tasks.is_finished());
            assert!(service.controlled.tables().publication_tasks.is_empty());
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, "stop-live")
                    .is_none()
            );
            assert!(live_owner.is_cancelled());
            assert!(pending_owner.is_cancelled());
            let _ = publication_test_finished(&live_owner).await;
            assert!(publication_test_finished(&pending_owner).await.is_ok());
            let mut byte = [0u8; 1];
            let live_read =
                tokio::time::timeout(Duration::from_secs(3), live_socket.read(&mut byte))
                    .await
                    .expect("live publication socket remained open");
            assert!(matches!(live_read, Ok(0) | Err(_)));
            let pending_read =
                tokio::time::timeout(Duration::from_secs(3), pending_socket.read(&mut byte))
                    .await
                    .expect("pending publication socket remained open");
            assert!(matches!(pending_read, Ok(0) | Err(_)));
            assert!(matches!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::PrepareControlledTunnelPublication(pending_registration),
                    )
                    .await,
                Response::Error { .. },
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_absence_does_not_confirm_a_late_retirement_record_write() {
        with_publication_service(|service, _| async move {
            let (registration, _host) = publication_test_registration("retirement-record").await;
            let resource_id = "hosts/owned-device/retirement-record";
            assert!(matches!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::RegisterResource(ResourceRegistration {
                            id: resource_id.into(),
                            display_name: "Shell".into(),
                            kind: ResourceKind::KeyValue,
                            metadata: BTreeMap::new(),
                        },)
                    )
                    .await,
                Response::Resource(_),
            ));
            assert_eq!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::KvPut {
                            resource_id: resource_id.into(),
                            key: "service".into(),
                            value: b"prior-active-record".to_vec(),
                        }
                    )
                    .await,
                Response::Applied,
            );
            let (prepared, socket, owner) =
                admit_publication_test(&service, registration.clone()).await;
            assert_eq!(
                retire_publication_test(&service, &registration, &prepared, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&owner).await.is_ok());
            assert!(publication_test_tunnels(&service).await.is_empty());
            let late = retire_publication_test(
                &service,
                &registration,
                &prepared,
                Some(TunnelRetirement {
                    resource_id: resource_id.into(),
                    key: "service".into(),
                    value: b"late-inactive-record".to_vec(),
                }),
            )
            .await;
            assert!(matches!(
                late,
                Response::Error { code, .. } if code == "publication_retirement_unconfirmed"
            ));
            assert_eq!(
                service
                    .handle(
                        PUBLICATION_TEST_APP,
                        Request::KvGet {
                            resource_id: resource_id.into(),
                            key: "service".into(),
                        }
                    )
                    .await,
                Response::Value(Some(b"prior-active-record".to_vec())),
            );
            drop(socket);
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_compact_admission_preserves_a_large_existing_acl() {
        struct PublicationProgress {
            phase: &'static str,
            completed_grants: usize,
            started: std::time::Instant,
            phase_started: std::time::Instant,
            completed_create_group_phase: std::time::Duration,
            completed_set_access_phase: std::time::Duration,
        }

        impl PublicationProgress {
            fn enter_phase(&mut self, phase: &'static str) {
                let observed = std::time::Instant::now();
                let elapsed = observed.duration_since(self.phase_started);
                match self.phase {
                    "create_group" => self.completed_create_group_phase += elapsed,
                    "set_access" => self.completed_set_access_phase += elapsed,
                    _ => {}
                }
                self.phase = phase;
                self.phase_started = observed;
            }
        }

        impl Drop for PublicationProgress {
            fn drop(&mut self) {
                use std::io::Write as _;

                let observed = std::time::Instant::now();
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(
                    stderr,
                    "large_acl_publication_progress phase={} completed_grants={} elapsed_ms={} phase_elapsed_ms={} completed_create_group_phase_ms={} completed_set_access_phase_ms={}",
                    self.phase,
                    self.completed_grants,
                    observed.duration_since(self.started).as_millis(),
                    observed.duration_since(self.phase_started).as_millis(),
                    self.completed_create_group_phase.as_millis(),
                    self.completed_set_access_phase.as_millis(),
                );
            }
        }

        // This functional fixture needs 173 ordinary ACL grants (347 durable writes)
        // before admission. Keep its setup inside a finite watchdog without changing
        // the product admission deadline or the fixture's separate shutdown budgets.
        with_publication_service_timeout(Duration::from_secs(120), |service, base| {
            crate::service::publication_timing::observe(base, async move {
                let started = std::time::Instant::now();
                let mut progress = PublicationProgress {
                    phase: "registration_setup",
                    completed_grants: 0,
                    started,
                    phase_started: started,
                    completed_create_group_phase: std::time::Duration::ZERO,
                    completed_set_access_phase: std::time::Duration::ZERO,
                };
                let (registration, _host) = publication_test_registration("large-acl").await;
                progress.enter_phase("register_tunnel");
                assert!(matches!(
                    service
                        .handle(
                            PUBLICATION_TEST_APP,
                            Request::RegisterTunnel(registration.clone()),
                        )
                        .await,
                    Response::Tunnel(_),
                ));
                let mut grants = Vec::new();
                // Populate the ACL through ordinary local group/access requests.
                // Stop as soon as the actual ACL exceeds the lease-frame budget.
                for index in 0..MAX_TUNNEL_ACL_TARGETS {
                    progress.enter_phase("create_group");
                    let group = match service
                        .handle(
                            PUBLICATION_TEST_APP,
                            Request::CreateGroup {
                                name: format!("Owned publication grant {index}"),
                            },
                        )
                        .await
                    {
                        Response::Group(group) => group,
                        _ => panic!("owned test group creation failed"),
                    };
                    let target = Target::Group { group_id: group.id };
                    progress.enter_phase("set_access");
                    assert_eq!(
                        service
                            .handle(
                                PUBLICATION_TEST_APP,
                                Request::SetTunnelAccess {
                                    tunnel_id: registration.id.clone(),
                                    target: target.clone(),
                                    allowed: true,
                                }
                            )
                            .await,
                        Response::Applied,
                    );
                    grants.push(target);
                    progress.completed_grants = grants.len();
                    progress.enter_phase("acl_size_check");
                    if serde_json::to_vec(&grants).unwrap().len()
                        > centeral_sdk::publication_lease::MAX_PUBLICATION_LEASE_FRAME_BYTES
                    {
                        break;
                    }
                }
                assert!(
                    serde_json::to_vec(&grants).unwrap().len()
                        > centeral_sdk::publication_lease::MAX_PUBLICATION_LEASE_FRAME_BYTES,
                    "fixture ACL never exceeded the lease frame limit",
                );
                progress.enter_phase("list_before");
                let before = publication_test_tunnels(&service).await;
                assert_eq!(before.len(), 1);
                assert_eq!(before[0].allowed, grants);
                progress.enter_phase("admit");
                let (prepared, socket, owner) =
                    admit_publication_test(&service, registration.clone()).await;
                assert!(
                    prepared.tunnel.allowed.is_empty(),
                    "receipt was mistaken for an ACL snapshot"
                );
                progress.enter_phase("list_after");
                let after = publication_test_tunnels(&service).await;
                assert_eq!(
                    after, before,
                    "compact admission changed the existing tunnel or its ACL"
                );
                progress.enter_phase("retire");
                assert_eq!(
                    retire_publication_test(&service, &registration, &prepared, None).await,
                    Response::Applied,
                );
                progress.enter_phase("worker_finish");
                assert!(publication_test_finished(&owner).await.is_ok());
                drop(socket);
                progress.enter_phase("complete");
            })
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_concurrent_close_and_successor_admission_preserve_each_owner() {
        with_publication_service(|service, _| async move {
            let (registration, _host) = publication_test_registration("close-race").await;
            let (first, first_socket, first_owner) =
                admit_publication_test(&service, registration.clone()).await;
            let second = prepare_publication_test(&service, registration.clone()).await;
            let mut second_socket = connect_publication_test(&second).await;
            let barrier = tokio::sync::Barrier::new(2);
            let (closed, admitted) = tokio::join!(
                async {
                    barrier.wait().await;
                    retire_publication_test(&service, &registration, &first, None).await
                },
                async {
                    barrier.wait().await;
                    authenticate_publication_test(&mut second_socket, &second).await
                },
            );
            assert_eq!(closed, Response::Applied);
            assert!(publication_test_finished(&first_owner).await.is_ok());
            // Either arbitration order is valid. This covers real overlap
            // without pretending to force the worker's final-retirement order.
            let (successor, successor_socket, successor_owner) = match admitted {
                PublicationLeaseMessage::Ready {
                    generation,
                    tunnel_id,
                } => {
                    assert_eq!(generation, second.generation);
                    assert_eq!(tunnel_id, registration.id);
                    let owner = service
                        .controlled
                        .publication_owner(PUBLICATION_TEST_APP, &registration.id)
                        .unwrap();
                    (second, second_socket, owner)
                }
                PublicationLeaseMessage::Failed { code, .. } => {
                    assert_eq!(code, "publication_owned");
                    drop(second_socket);
                    admit_publication_test(&service, registration.clone()).await
                }
            };
            assert_ne!(successor.generation, first.generation);
            assert_eq!(successor_owner.generation, successor.generation);
            assert!(!successor_owner.is_cancelled());
            assert_eq!(publication_test_tunnels(&service).await.len(), 1);
            assert_eq!(
                retire_publication_test(&service, &registration, &successor, None).await,
                Response::Applied,
            );
            assert!(publication_test_finished(&successor_owner).await.is_ok());
            drop((first_socket, successor_socket));
        })
        .await;
    }

    #[tokio::test]
    async fn owned_publication_queued_pending_retirement_prevents_late_authentication_publication()
    {
        with_publication_service(|service, _| async move {
            let (registration, _host) =
                publication_test_registration("cancel-authentication").await;
            let prepared = prepare_publication_test(&service, registration.clone()).await;
            let owner = service
                .controlled
                .tables()
                .publication_tasks
                .get(&prepared.generation)
                .unwrap()
                .clone();
            let mut socket = connect_publication_test(&prepared).await;
            let gate = service.controlled.registration_gate.lock().await;
            let retirement = retire_publication_test(&service, &registration, &prepared, None);
            tokio::pin!(retirement);
            // Poll the real retirement request into the FIFO registration gate.
            // This guarantees retirement admission precedes any late publication,
            // without assuming whether the worker has consumed authentication yet.
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(retirement.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            socket
                .write_all(prepared.lease.capability.as_bytes())
                .await
                .unwrap();
            drop(gate);
            assert_eq!(retirement.await, Response::Applied);
            assert!(publication_test_finished(&owner).await.is_ok());
            assert!(publication_test_tunnels(&service).await.is_empty());
            assert!(
                service
                    .controlled
                    .publication(PUBLICATION_TEST_APP, &registration.id)
                    .is_none()
            );
            assert!(
                !service
                    .controlled
                    .tables()
                    .publication_tasks
                    .contains_key(&prepared.generation)
            );
            let reply = tokio::time::timeout(
                Duration::from_secs(3),
                read_publication_lease_message(&mut socket),
            )
            .await
            .expect("canceled lease socket remained open");
            assert!(
                !matches!(reply, Ok(Some(PublicationLeaseMessage::Ready { .. }))),
                "a retired pending lease was published",
            );
        })
        .await;
    }

    use super::*;
    use centeral_sdk::host_control::{
        CONTROL_VERSION, CleanupReason, ControlFrame, read_control_frame, write_control_frame,
    };
    use centeral_sdk::protocol::{ResourceRegistration, TunnelRegistration, TunnelRetirement};
    use tokio::io::AsyncWriteExt;

    async fn pending(service: &CenteralService, label: &str) -> PreparedLocalForward {
        pending_with_local_echo(service, label, false).await
    }

    async fn pending_with_local_echo(
        service: &CenteralService,
        label: &str,
        local_echo: bool,
    ) -> PreparedLocalForward {
        let device = service.state.lock().await.current_device_id.clone();
        match service
            .handle(
                "owned.ssh",
                Request::PrepareControlledLocalForward {
                    target: Target::device(device),
                    tunnel_id: label.into(),
                    local_echo,
                },
            )
            .await
        {
            Response::PreparedLocalForward(prepared) => prepared,
            response => panic!("prepare failed: {response:?}"),
        }
    }

    async fn fixture_owner(
        service: &CenteralService,
    ) -> (Arc<Owner>, mpsc::Receiver<WireData>, [u8; 32]) {
        let peer = peeroxide::KeyPair::from_seed([191; 32]).public_key;
        let account = hex::encode(peeroxide::KeyPair::from_seed([192; 32]).public_key);
        let generation = "owned-stream-generation".to_string();
        let session = SessionRecord {
            id: "owned-session".into(),
            owner_app: "owned.ssh".into(),
            target: Target::account_device(&account, hex::encode(peer)),
            protocol: "centeral.tunnel.tcp".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Open,
            metadata: BTreeMap::from([
                ("tunnel_id".into(), "owned-shell".into()),
                (GENERATION_KEY.into(), generation.clone()),
            ]),
            created_at: 1,
        };
        {
            let mut state = service.state.lock().await;
            upsert_person(&mut state.people, &account, ConnectionStatus::Connected);
            state.sessions.push(session.clone());
            state.session_routes.insert(
                session.id.clone(),
                vec![SessionRoute {
                    account_public_key: account.clone(),
                    device_id: Some(hex::encode(peer)),
                    initiated_by_local: true,
                    status: SessionStatus::Open,
                    controlled: Some(Stored {
                        generation: generation.clone(),
                        abort: false,
                        sent_eof: None,
                        received_eof: None,
                        cleanup: None,
                    }),
                }],
            );
            service.persist(&state).unwrap();
        }
        service.peer_accounts.write().unwrap().insert(peer, account);
        service.controlled.hello(peer, 7, true);
        let (owner, incoming) = Owner::new(session, generation, Some("owned-forward".into()));
        owner
            .durable
            .store(true, std::sync::atomic::Ordering::Release);
        *owner.peer.lock().unwrap() = Some(PeerBinding {
            peer,
            generation: 7,
        });
        owner.ready.send_replace(Some(Ok(true)));
        owner
            .settlement
            .send_modify(|state| state.remote_started = true);
        service.controlled.insert(owner.clone()).unwrap();
        (owner, incoming, peer)
    }

    #[test]
    fn cleanup_no_start_keeps_diagnostics_and_legacy_errors_uncertain() {
        let error = "The selected shell publication is no longer running.";
        let legacy = format!(r#"{{"cancelled":true,"error":"{error}"}}"#);
        let uncertain: Cleanup = serde_json::from_str(&legacy).unwrap();
        assert_eq!(uncertain.ownership, HostOwnership::MayHaveStarted);
        assert_eq!(serde_json::to_string(&uncertain).unwrap(), legacy);
        let mut settlement = Settlement {
            local_joined: true,
            remote_started: true,
            cleanup: Some(uncertain),
            error: None,
        };
        assert!(!settlement.confirmed());
        settlement.cleanup.as_mut().unwrap().ownership = HostOwnership::NotStarted;
        assert!(settlement.confirmed());
        assert_eq!(
            settlement.cleanup.as_ref().unwrap().error.as_deref(),
            Some(error)
        );
        let encoded = serde_json::to_vec(settlement.cleanup.as_ref().unwrap()).unwrap();
        let decoded: Cleanup = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, *settlement.cleanup.as_ref().unwrap());
        settlement.local_joined = false;
        assert!(
            !settlement.confirmed(),
            "no-start does not bypass the local join barrier"
        );
        settlement.local_joined = true;
        settlement.error = Some("registry write failed".into());
        assert!(
            !settlement.confirmed(),
            "no-start does not hide persistence failure"
        );
        settlement.error = None;
        settlement.cleanup = Some(Cleanup {
            cancelled: false,
            ownership: HostOwnership::MayHaveStarted,
            error: None,
        });
        assert!(
            settlement.confirmed(),
            "normal successful host cleanup is unchanged"
        );
    }

    #[test]
    fn owner_capacity_reclaims_proven_no_start_but_preserves_uncertain_cleanup() {
        let runtime = Runtime::default();
        let template = SessionRecord {
            id: String::new(),
            owner_app: "owned.ssh".into(),
            target: Target::device("owned-device"),
            protocol: "centeral.tunnel.tcp".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Closed,
            created_at: 1,
            metadata: BTreeMap::new(),
        };
        for index in 0..MAX_DURABLE_SESSIONS {
            let mut session = template.clone();
            session.id = format!("retired-{index}");
            let (owner, _incoming) = Owner::new(session, "generation".into(), None);
            owner.settlement.send_replace(Settlement {
                local_joined: true,
                remote_started: true,
                cleanup: Some(Cleanup {
                    cancelled: true,
                    ownership: if index == 0 {
                        HostOwnership::NotStarted
                    } else {
                        HostOwnership::MayHaveStarted
                    },
                    // Identical diagnostics must not determine ownership.
                    error: Some("The selected shell publication is no longer running.".into()),
                }),
                error: None,
            });
            runtime.insert(owner).unwrap();
        }
        let mut session = template.clone();
        session.id = "next-owner".into();
        let (next, _incoming) = Owner::new(session, "next-generation".into(), None);
        runtime.insert(next).unwrap();
        assert!(runtime.owner("retired-0").is_none());
        assert!(runtime.owner("retired-1").is_some());
        assert!(runtime.owner("next-owner").is_some());
        assert_eq!(runtime.tables().owners.len(), MAX_DURABLE_SESSIONS);
        let mut session = template;
        session.id = "blocked-owner".into();
        let (blocked, _incoming) = Owner::new(session, "blocked-generation".into(), None);
        assert!(runtime.insert(blocked).is_err());
        assert!(runtime.owner("retired-1").is_some());
        assert_eq!(runtime.tables().owners.len(), MAX_DURABLE_SESSIONS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cross_account_group_raw_forward_negotiates_with_ordered_peer_dispatch() {
        const APP: &str = "owned.cross-account.raw-forward";
        const TUNNEL: &str = "group-raw-host";
        async fn start_swarm(
            bootstrap: Vec<String>,
            seed: [u8; 32],
            account: [u8; 32],
        ) -> Result<(Arc<crate::net::Swarm>, u16), String> {
            let mut config = peeroxide::SwarmConfig::default();
            config.key_pair = Some(peeroxide::KeyPair::from_seed(seed));
            config.dht.dht.bootstrap = bootstrap;
            config.dht.dht.nodes.clear();
            config.dht.dht.host = "127.0.0.1".into();
            config.dht.dht.port = 0;
            config.dht.dht.filter_node = None;
            config.dht.dht.ephemeral = Some(false);
            config.dht.dht.firewalled = false;
            config.dht.network_watch_interval = None;
            config.local_connection = false;
            crate::net::start_owned_loopback_for_test(config, account).await
        }

        let temp = tempfile::tempdir().unwrap();
        let mut swarms = Vec::new();
        let mut services = Vec::new();
        let mut stops = Vec::new();
        let mut drivers = tokio::task::JoinSet::new();
        let phase = std::cell::Cell::new("fixture_start");
        let phase_started = std::cell::Cell::new(Instant::now());
        let set_phase = |name| {
            phase.set(name);
            phase_started.set(Instant::now());
        };
        let result = tokio::time::timeout(Duration::from_secs(90), async {
            let account_seeds = [[211; 32], [212; 32]];
            let accounts = account_seeds.map(|seed| peeroxide::KeyPair::from_seed(seed).public_key);
            let bootstrap_key = peeroxide::KeyPair::from_seed([210; 32]).public_key;
            set_phase("bootstrap_start");
            let (bootstrap, bootstrap_port) =
                start_swarm(Vec::new(), [210; 32], bootstrap_key).await?;
            swarms.push(bootstrap);
            let bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
            set_phase("source_swarm_start");
            let (source_swarm, _) = start_swarm(bootstrap.clone(), [213; 32], accounts[0]).await?;
            swarms.push(source_swarm);
            set_phase("destination_swarm_start");
            let (destination_swarm, destination_port) =
                start_swarm(bootstrap, [214; 32], accounts[1]).await?;
            swarms.push(destination_swarm);
            let peers = [swarms[1].local_public_key(), swarms[2].local_public_key()];
            for index in 0..2 {
                set_phase(if index == 0 {
                    "initialize_source_service"
                } else {
                    "initialize_destination_service"
                });
                let service = CenteralService::open(temp.path().join(index.to_string()))?
                    .with_network(swarms[index + 1].clone())
                    .with_pairing_seed(Some(account_seeds[index]));
                // Retain the backend owner before any fallible initialization await.
                services.push(service);
                let service = &services[index];
                service
                    .set_local_public_key(hex::encode(accounts[index]))
                    .await?;
                service
                    .set_current_device_identity(hex::encode(peers[index]))
                    .await?;
                {
                    // Saved approved connection fixture; authenticated device/account
                    // binding and control capabilities must still arrive over the wire.
                    let mut state = service.state.lock().await;
                    upsert_person(
                        &mut state.people,
                        &hex::encode(accounts[1 - index]),
                        ConnectionStatus::Connected,
                    );
                    service.persist(&state)?;
                }
            }
            set_phase("raw_listener_bind");
            let raw_host = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|error| error.to_string())?;
            let raw_address = raw_host.local_addr().map_err(|error| error.to_string())?;
            set_phase("create_group");
            let group = match services[1]
                .handle(
                    APP,
                    Request::CreateGroup {
                        name: "Owned cross-account raw fixture".into(),
                    },
                )
                .await
            {
                Response::Group(group) => group,
                _ => return Err("fixture group creation failed".into()),
            };
            set_phase("add_group_member");
            if services[1]
                .handle(
                    APP,
                    Request::AddGroupMember {
                        group_id: group.id.clone(),
                        public_key: hex::encode(accounts[0]),
                        role: GroupRole::Member,
                    },
                )
                .await
                != Response::Applied
            {
                return Err("fixture group member creation failed".into());
            }
            set_phase("register_raw_tunnel");
            if !matches!(
                services[1]
                    .handle(
                        APP,
                        Request::RegisterTunnel(TunnelRegistration {
                            id: TUNNEL.into(),
                            display_name: "Owned group raw endpoint".into(),
                            transport: TunnelTransport::Tcp,
                            host: "127.0.0.1".into(),
                            port: raw_address.port(),
                            control_capability: None,
                        })
                    )
                    .await,
                Response::Tunnel(_)
            ) {
                return Err("fixture raw endpoint registration failed".into());
            }
            let grant = Target::Group {
                group_id: group.id.clone(),
            };
            set_phase("grant_group_access");
            if services[1]
                .handle(
                    APP,
                    Request::SetTunnelAccess {
                        tunnel_id: TUNNEL.into(),
                        target: grant.clone(),
                        allowed: true,
                    },
                )
                .await
                != Response::Applied
            {
                return Err("fixture group tunnel grant failed".into());
            }
            set_phase("start_event_drivers");
            for service in &services {
                let (stop, stopped) = tokio::sync::oneshot::channel();
                stops.push(stop);
                let service = service.clone();
                drivers.spawn(async move {
                    service
                        .run_peer_events_until(async {
                            let _ = stopped.await;
                        })
                        .await;
                });
            }
            set_phase("connect_peer_at");
            swarms[1]
                .connect_peer_at(peers[1], &[format!("127.0.0.1:{destination_port}")])
                .await?;
            set_phase("await_signed_peer_binding_and_capability");
            loop {
                let ready = (0..2).all(|index| {
                    services[index]
                        .peer_accounts
                        .read()
                        .unwrap()
                        .get(&peers[1 - index])
                        == Some(&hex::encode(accounts[1 - index]))
                        && services[index]
                            .controlled
                            .tables()
                            .capabilities
                            .get(&peers[1 - index])
                            .is_some_and(|(_, capable)| *capable)
                });
                if ready {
                    break;
                }
                if !drivers.is_empty() && drivers.try_join_next().is_some() {
                    return Err("production peer event driver ended during handshake".into());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let source = &services[0];
            let destination = &services[1];
            let target = Target::account_device(hex::encode(accounts[1]), hex::encode(peers[1]));
            set_phase("open_controlled_then_raw_forward");
            let response = source
                .open_local_tcp_forward(APP, target.clone(), TUNNEL.into(), false)
                .await;
            let negotiation = source
                .controlled
                .tables()
                .owners
                .values()
                .find(|owner| {
                    owner.session.owner_app == APP
                        && owner.session.target == target
                        && owner.session.metadata.get("tunnel_id").map(String::as_str)
                            == Some(TUNNEL)
                        && *owner.ready.borrow() == Some(Ok(false))
                })
                .cloned()
                .ok_or("actual controlled raw-endpoint negotiation not observed")?;
            let Response::LocalForward(forward) = response else {
                return Err("cross-account controlled-to-raw forward did not open".into());
            };
            if forward.target != target || forward.stream_control_v1 {
                return Err("raw fallback changed selected device or endpoint kind".into());
            }
            set_phase("verify_source_route");
            {
                let state = source.state.lock().await;
                let routes = state
                    .session_routes
                    .get(&forward.session_id)
                    .ok_or("raw forward route missing")?;
                if routes.len() != 1
                    || routes[0].account_public_key != hex::encode(accounts[1])
                    || routes[0].device_id.as_deref() != Some(hex::encode(peers[1]).as_str())
                    || !source.session_route_matches_peer(&routes[0], &target, peers[1])
                    || source.session_route_matches_peer(&routes[0], &target, peers[0])
                {
                    return Err("raw forward lost exact authenticated external device route".into());
                }
            }
            set_phase("verify_destination_acl");
            {
                let state = destination.state.lock().await;
                let tunnel = state
                    .tunnels
                    .iter()
                    .find(|t| t.owner_app == APP && t.id == TUNNEL)
                    .ok_or("destination tunnel disappeared")?;
                if tunnel.allowed != [grant]
                    || tunnel.endpoint_protocol != TunnelEndpointProtocol::Raw
                {
                    return Err("fixture did not retain its sole group ACL and raw endpoint".into());
                }
            }
            set_phase("connect_local_client");
            let mut client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, forward.port))
                .await
                .map_err(|error| error.to_string())?;
            set_phase("accept_raw_host");
            let (mut host_socket, _) =
                raw_host.accept().await.map_err(|error| error.to_string())?;
            let challenge = b"owned cross-account raw payload\0\xff\x80\r\n";
            set_phase("write_client_challenge");
            client
                .write_all(challenge)
                .await
                .map_err(|error| error.to_string())?;
            let mut received = vec![0; challenge.len()];
            set_phase("read_host_challenge");
            host_socket
                .read_exact(&mut received)
                .await
                .map_err(|error| error.to_string())?;
            if received != challenge {
                return Err("destination payload differs".into());
            }
            let reply: Vec<u8> = received.iter().rev().map(|byte| byte ^ 0x5a).collect();
            set_phase("write_host_reply");
            host_socket
                .write_all(&reply)
                .await
                .map_err(|error| error.to_string())?;
            let mut returned = vec![0; reply.len()];
            set_phase("read_client_reply");
            client
                .read_exact(&mut returned)
                .await
                .map_err(|error| error.to_string())?;
            if returned != reply || returned == challenge {
                return Err("computed reply differs".into());
            }
            set_phase("close_raw_forward");
            if source
                .handle(
                    APP,
                    Request::CloseLocalForward {
                        forward_id: forward.id.clone(),
                    },
                )
                .await
                != Response::Applied
            {
                return Err("normal raw forward close failed".into());
            }
            set_phase("join_source_relays");
            source.relay_tasks.join().await;
            set_phase("read_socket_eofs");
            let mut byte = [0; 1];
            if host_socket
                .read(&mut byte)
                .await
                .map_err(|error| error.to_string())?
                != 0
                || client
                    .read(&mut byte)
                    .await
                    .map_err(|error| error.to_string())?
                    != 0
            {
                return Err("normal close did not deliver both socket EOFs".into());
            }
            set_phase("join_destination_relays");
            destination.relay_tasks.join().await;
            set_phase("await_controlled_settlement");
            loop {
                let remote = destination
                    .controlled
                    .owner(&negotiation.session.id)
                    .ok_or("destination controlled negotiation owner missing")?;
                if negotiation.settlement.borrow().confirmed()
                    && remote.settlement.borrow().local_joined
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            set_phase("check_retired_forward_inputs");
            if source.local_forwards.lock().await.contains_key(&forward.id)
                || source
                    .tunnel_inputs
                    .lock()
                    .await
                    .contains_key(&forward.session_id)
                || destination
                    .tunnel_inputs
                    .lock()
                    .await
                    .contains_key(&forward.session_id)
            {
                return Err("normal close retained a forward task or input".into());
            }
            set_phase("rebind_local_listener");
            let rebound = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, forward.port))
                .await
                .map_err(|error| format!("normal close retained listener: {error}"))?;
            drop(rebound);
            drop(client);
            drop(host_socket);
            drop(raw_host);
            set_phase("rebind_raw_listener");
            let raw_rebound = TcpListener::bind(raw_address)
                .await
                .map_err(|error| format!("fixture retained raw host listener: {error}"))?;
            drop(raw_rebound);
            Ok::<(), String>(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            // Snapshot only bounded readiness facts, without awaiting a lock or
            // consuming driver completions. None means the lock was unavailable.
            // Capture before teardown disconnects peers and changes these facts.
            let facts: Vec<_> = services.iter().enumerate().map(|(index, service)| {
                let remote = swarms.get(2 - index).map(|swarm| swarm.local_public_key());
                let expected = hex::encode(peeroxide::KeyPair::from_seed(
                    if index == 0 { [212; 32] } else { [211; 32] }
                ).public_key);
                let account_binding = service.peer_accounts.try_read().ok().map(|accounts| {
                    remote.is_some_and(|peer| accounts.get(&peer) == Some(&expected))
                });
                let control = service.controlled.tables.try_lock().ok().map(|tables| {
                    serde_json::json!({
                        "peer_capability": remote.and_then(|peer| tables.capabilities.get(&peer).copied()),
                        "owner_count": tables.owners.len(),
                        "stopped": tables.stopped,
                    })
                });
                let state = service.state.try_lock().ok().map(|state| {
                    serde_json::json!({
                        "connected_people": state.people.iter().filter(|person| person.status == ConnectionStatus::Connected).count(),
                        "sessions": state.sessions.iter().filter(|session| session.owner_app == APP).count(),
                        "tunnels": state.tunnels.iter().filter(|tunnel| tunnel.owner_app == APP).count(),
                    })
                });
                serde_json::json!({"index": index, "exact_account_binding": account_binding, "control": control, "state": state})
            }).collect();
            eprintln!(
                "cross-account raw failure diagnostics: {}",
                serde_json::json!({
                    "phase": phase.get(),
                    "phase_elapsed_ms": phase_started.get().elapsed().as_millis(),
                    "swarm_count": swarms.len(),
                    "drivers_not_yet_joined": drivers.len(),
                    "services": facts,
                })
            );
        }
        // Always join owned drivers, relays, backends and transports while retaining
        // the original scenario failure. No live user account or phone is involved.
        let cleanup = tokio::time::timeout(Duration::from_secs(30), async {
            let mut errors = Vec::new();
            for stop in stops.drain(..) {
                let _ = stop.send(());
            }
            for service in &services {
                service.controlled.stop();
            }
            // All swarms here are private loopback fixtures. End their admission
            // before joining tasks so a queued send need not exhaust its 30s wait.
            // Normal socket/settlement assertions above must pass before this.
            for swarm in &swarms {
                for peer in swarm.connected_keys() {
                    swarm.disconnect(peer);
                }
            }
            while let Some(joined) = drivers.join_next().await {
                if let Err(error) = joined {
                    errors.push(format!("owned event driver join: {error}"));
                }
            }
            for service in &services {
                service.controlled.join().await;
                service.relay_tasks.shutdown().await;
                if let Err(error) = service.backends.shutdown().await {
                    errors.push(error);
                }
            }
            services.clear();
            for swarm in swarms.drain(..).rev() {
                match Arc::try_unwrap(swarm) {
                    Ok(mut swarm) => {
                        if let Err(error) = swarm.shutdown_owned_for_test().await {
                            errors.push(error);
                        }
                    }
                    Err(_) => errors.push("owned transport retained after service cleanup".into()),
                }
            }
            if errors.is_empty() {
                Ok::<(), String>(())
            } else {
                Err(errors.join("; "))
            }
        })
        .await;
        // An elapsed cleanup deadline is a failure with unqualified closure,
        // never evidence that owners joined; preserve the scenario result too.
        assert!(
            matches!(cleanup, Ok(Ok(()))),
            "cross-account raw cleanup: {cleanup:?}; scenario: {result:?}"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "cross-account raw negotiation: {result:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn linked_device_raw_forward_keeps_device_scope_after_controlled_negotiation() {
        async fn start_swarm(
            bootstrap: Vec<String>,
            seed: [u8; 32],
            account: [u8; 32],
        ) -> Result<(Arc<crate::net::Swarm>, u16), String> {
            let mut config = peeroxide::SwarmConfig::default();
            config.key_pair = Some(peeroxide::KeyPair::from_seed(seed));
            config.dht.dht.bootstrap = bootstrap;
            config.dht.dht.nodes.clear();
            config.dht.dht.host = "127.0.0.1".into();
            config.dht.dht.port = 0;
            config.dht.dht.filter_node = None;
            config.dht.dht.ephemeral = Some(false);
            config.dht.dht.firewalled = false;
            config.dht.network_watch_interval = None;
            config.local_connection = false;
            crate::net::start_owned_loopback_for_test(config, account).await
        }

        async fn drive(
            swarms: &[Arc<crate::net::Swarm>],
            services: &[CenteralService],
            generations: &mut [HashMap<[u8; 32], u64>; 2],
            replays: &mut [PeerReplayTasks; 2],
        ) -> Result<(), String> {
            let (index, incoming) = tokio::select! {
                event = swarms[1].receive_admitted() => (0, event),
                event = swarms[2].receive_admitted() => (1, event),
            };
            let incoming = incoming.ok_or("owned raw-forward event stream closed")?;
            services[index]
                .handle_peer_event(incoming.event, &mut generations[index], &mut replays[index])
                .await;
            drop(incoming.admission);
            Ok(())
        }

        let temp = tempfile::tempdir().unwrap();
        let mut swarms = Vec::new();
        let mut services = Vec::new();
        let mut generations = [HashMap::new(), HashMap::new()];
        let mut replays = [PeerReplayTasks::default(), PeerReplayTasks::default()];
        let result = tokio::time::timeout(Duration::from_secs(90), async {
            let account_seed = [201; 32];
            let account = peeroxide::KeyPair::from_seed(account_seed).public_key;
            let bootstrap_key = peeroxide::KeyPair::from_seed([200; 32]).public_key;
            let (bootstrap, bootstrap_port) =
                start_swarm(Vec::new(), [200; 32], bootstrap_key).await?;
            swarms.push(bootstrap);
            let bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
            let (source_swarm, _) = start_swarm(bootstrap.clone(), [202; 32], account).await?;
            swarms.push(source_swarm);
            let (destination_swarm, destination_port) =
                start_swarm(bootstrap, [203; 32], account).await?;
            swarms.push(destination_swarm);
            let peers = [swarms[1].local_public_key(), swarms[2].local_public_key()];
            for index in 0..2 {
                let service = CenteralService::open(temp.path().join(index.to_string()))?
                    .with_network(swarms[index + 1].clone())
                    .with_pairing_seed(Some(account_seed));
                service.set_local_public_key(hex::encode(account)).await?;
                service
                    .set_current_device_identity(hex::encode(peers[index]))
                    .await?;
                {
                    let mut state = service.state.lock().await;
                    state.devices.push(DeviceRecord {
                        id: hex::encode(peers[1 - index]),
                        name: "Owned linked raw-forward fixture".into(),
                        platform: "test".into(),
                        added_at: 1,
                        last_seen_at: 1,
                        current: false,
                        revoked: false,
                    });
                    service.persist(&state)?;
                }
                services.push(service);
            }
            let raw_host = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|error| error.to_string())?;
            if !matches!(
                services[1]
                    .handle(
                        "owned.raw-forward",
                        Request::RegisterTunnel(TunnelRegistration {
                            id: "raw-host".into(),
                            display_name: "Owned raw endpoint".into(),
                            transport: TunnelTransport::Tcp,
                            host: "127.0.0.1".into(),
                            port: raw_host
                                .local_addr()
                                .map_err(|error| error.to_string())?
                                .port(),
                            control_capability: None,
                        })
                    )
                    .await,
                Response::Tunnel(_)
            ) {
                return Err("raw endpoint registration failed".into());
            }
            swarms[1]
                .connect_peer_at(peers[1], &[format!("127.0.0.1:{destination_port}")])
                .await?;
            while !(generations[0].contains_key(&peers[1])
                && generations[1].contains_key(&peers[0]))
            {
                drive(&swarms, &services, &mut generations, &mut replays).await?;
            }
            let source = services[0].clone();
            let target = Target::device(hex::encode(peers[1]));
            let opening = source.open_local_tcp_forward(
                "owned.raw-forward",
                target.clone(),
                "raw-host".into(),
                false,
            );
            tokio::pin!(opening);
            let response = loop {
                tokio::select! {
                    response = &mut opening => break response,
                    event = drive(&swarms, &services, &mut generations, &mut replays) => event?,
                }
            };
            let negotiated_raw = source.controlled.tables().owners.values().any(|owner| {
                owner.session.target == target
                    && owner.session.metadata.get("tunnel_id").map(String::as_str)
                        == Some("raw-host")
                    && *owner.ready.borrow() == Some(Ok(false))
            });
            if !negotiated_raw {
                return Err(
                    "test did not reach the actual controlled raw-endpoint response".into(),
                );
            }
            let Response::LocalForward(forward) = response else {
                return Err(format!(
                    "negotiated linked-device raw forward failed: {response:?}"
                ));
            };
            if forward.target != target || forward.stream_control_v1 {
                return Err("raw fallback changed device scope or endpoint kind".into());
            }
            {
                let state = source.state.lock().await;
                if !state.people.is_empty() {
                    return Err("fixture unexpectedly acquired a People connection".into());
                }
                let routes = state
                    .session_routes
                    .get(&forward.session_id)
                    .ok_or("raw forward route missing")?;
                if routes.len() != 1
                    || routes[0].account_public_key != hex::encode(account)
                    || routes[0].device_id.as_deref() != Some(hex::encode(peers[1]).as_str())
                    || !source.session_route_matches_peer(&routes[0], &target, peers[1])
                    || source.session_route_matches_peer(&routes[0], &target, [204; 32])
                {
                    return Err("raw fallback did not retain the exact linked-device route".into());
                }
            }
            let accepted = raw_host.accept();
            tokio::pin!(accepted);
            let (mut host_socket, _) = loop {
                tokio::select! {
                    accepted = &mut accepted => break accepted.map_err(|error| error.to_string())?,
                    event = drive(&swarms, &services, &mut generations, &mut replays) => event?,
                }
            };
            if source
                .handle(
                    "owned.raw-forward",
                    Request::CloseLocalForward {
                        forward_id: forward.id.clone(),
                    },
                )
                .await
                != Response::Applied
            {
                return Err("normal raw forward close failed".into());
            }
            let mut byte = [0; 1];
            let eof = host_socket.read(&mut byte);
            tokio::pin!(eof);
            let bytes_read = loop {
                tokio::select! {
                    read = &mut eof => break read.map_err(|error| error.to_string())?,
                    event = drive(&swarms, &services, &mut generations, &mut replays) => event?,
                }
            };
            if bytes_read != 0 {
                return Err("raw endpoint received unexpected data instead of normal close".into());
            }
            if source.local_forwards.lock().await.contains_key(&forward.id)
                || source
                    .tunnel_inputs
                    .lock()
                    .await
                    .contains_key(&forward.session_id)
            {
                return Err("closed forward retained its local task/input".into());
            }
            let account_scope = source
                .open_local_tcp_forward(
                    "owned.raw-forward",
                    Target::account_device(hex::encode(account), hex::encode(peers[1])),
                    "raw-host".into(),
                    false,
                )
                .await;
            if !matches!(&account_scope, Response::Error { code, .. } if code == "not_connected") {
                return Err(format!(
                    "expected not_connected for account-scoped fallback: {account_scope:?}"
                ));
            }
            {
                let mut state = source.state.lock().await;
                state
                    .devices
                    .iter_mut()
                    .find(|device| device.id == hex::encode(peers[1]))
                    .ok_or("linked device disappeared")?
                    .revoked = true;
            }
            if !matches!(source.open_local_tcp_forward(
                "owned.raw-forward", target, "raw-host".into(), false,
            ).await, Response::Error { code, .. } if code == "not_found")
            {
                return Err("revoked linked device was admitted".into());
            }
            // Joining closes the roster to future admissions. Exercise both
            // ACL denials above while raw forwards can still be requested.
            source.relay_tasks.join().await;
            services[1].relay_tasks.join().await;
            let rebound = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, forward.port))
                .await
                .map_err(|error| format!("normal close retained listener: {error}"))?;
            drop(rebound);
            Ok::<(), String>(())
        })
        .await;
        // Keep the original failure until every fixture-owned task, backend, and
        // transport is closed; no shared account or device is involved.
        let cleanup = tokio::time::timeout(Duration::from_secs(30), async {
            for replay in &mut replays {
                replay.tasks.shutdown().await;
                replay.active.clear();
            }
            for service in &services {
                service.controlled.join().await;
                service.relay_tasks.shutdown().await;
                service.backends.shutdown().await?;
            }
            services.clear();
            for swarm in swarms.drain(..).rev() {
                let mut swarm = Arc::try_unwrap(swarm)
                    .map_err(|_| "owned transport retained after service cleanup")?;
                swarm.shutdown_owned_for_test().await?;
            }
            Ok::<(), String>(())
        })
        .await;
        assert!(
            matches!(cleanup, Ok(Ok(()))),
            "raw-forward cleanup: {cleanup:?}; scenario: {result:?}"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "linked-device raw fallback: {result:?}"
        );
    }

    #[tokio::test]
    async fn missing_publication_settles_source_close_without_losing_admission_error() {
        let source_temp = tempfile::tempdir().unwrap();
        let destination_temp = tempfile::tempdir().unwrap();
        let source = CenteralService::open(source_temp.path().to_path_buf()).unwrap();
        let destination = CenteralService::open(destination_temp.path().to_path_buf()).unwrap();
        let source_scenario = source.clone();
        let destination_scenario = destination.clone();
        let outcome = tokio::spawn(async move {
            let mut source = source_scenario;
            let destination = destination_scenario;
            let (source_owner, _source_incoming, peer) = fixture_owner(&source).await;
            source.peer_event_generation = Some((peer, 7));
            source_owner.ready.send_replace(None);
            let (old_destination_owner, _old_incoming, _) = fixture_owner(&destination).await;
            let (destination_owner, incoming) = Owner::new(
                old_destination_owner.session.clone(),
                old_destination_owner.generation.clone(),
                None,
            );
            *destination_owner.peer.lock().unwrap() = old_destination_owner.binding();
            destination_owner
                .durable
                .store(true, std::sync::atomic::Ordering::Release);
            destination.controlled.tables().owners.insert(
                destination_owner.session.id.clone(),
                destination_owner.clone(),
            );
            drop(old_destination_owner);
            let (frames, mut captured) = mpsc::channel(8);
            *destination.controlled.outgoing_fixture.lock().unwrap() = Some(frames);
            let tunnel = TunnelRecord {
                id: "owned-shell".into(),
                owner_app: "owned.ssh".into(),
                display_name: "Missing shell".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 1,
                endpoint_protocol: TunnelEndpointProtocol::ControlledStreamV1,
                allowed: Vec::new(),
            };
            destination
                .run_controlled_destination(destination_owner.clone(), incoming, tunnel)
                .await;
            destination_owner
                .settlement
                .send_modify(|state| state.local_joined = true);
            assert!(!destination_owner.settlement.borrow().remote_started);
            assert!(destination_owner.settlement.borrow().confirmed());
            let cleanup = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let frame = captured
                        .recv()
                        .await
                        .expect("destination frame stream ended");
                    if let PeerFrame::ControlledStream {
                        event: WireEvent::Settled { cleanup },
                        ..
                    } = serde_json::from_slice::<PeerFrame>(&frame).unwrap()
                    {
                        break cleanup;
                    }
                }
            })
            .await
            .unwrap();
            let expected_error = "The selected shell publication is no longer running.";
            assert_eq!(cleanup.ownership, HostOwnership::NotStarted);
            assert_eq!(cleanup.error.as_deref(), Some(expected_error));
            source
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Settled { cleanup },
                )
                .await;
            assert_eq!(
                *source_owner.ready.borrow(),
                Some(Err(expected_error.into()))
            );
            assert!(!source_owner.settlement.borrow().confirmed());
            source_owner
                .settlement
                .send_modify(|state| state.local_joined = true);
            assert!(source_owner.settlement.borrow().confirmed());
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(1),
                    source.controlled_close_forward("owned.ssh", "owned-forward")
                )
                .await
                .unwrap(),
                Some(Response::Applied),
            );
            assert_eq!(
                source_owner
                    .settlement
                    .borrow()
                    .cleanup
                    .as_ref()
                    .unwrap()
                    .error
                    .as_deref(),
                Some(expected_error)
            );
        })
        .await;
        source.controlled.join().await;
        destination.controlled.join().await;
        source.backends.shutdown().await.unwrap();
        destination.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn pending_lease_close_retires_listener_before_any_remote_session() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let service = scenario;
            let prepared = pending(&service, "owned-shell").await;
            assert!(service.state.lock().await.sessions.is_empty());
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                service.handle(
                    "owned.ssh",
                    Request::CloseLocalForward {
                        forward_id: prepared.forward_id.clone(),
                    },
                ),
            )
            .await
            .unwrap();
            assert_eq!(response, Response::Applied);
            assert!(
                TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, prepared.lease.port))
                    .await
                    .is_err()
            );
            assert!(service.state.lock().await.sessions.is_empty());
            assert_eq!(
                service.active_tunnel_relays.available_permits(),
                MAX_ACTIVE_TUNNEL_RELAYS
            );
            // A successful late close observes its retained completed owner.
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: prepared.forward_id
                        }
                    )
                    .await,
                Response::Applied
            );
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn closing_one_prepared_lease_preserves_the_sibling_owner_and_token() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let service = scenario;
            let first = pending(&service, "same-name").await;
            let second = pending_with_local_echo(&service, "same-name", true).await;
            for (prepared, expected) in [(&first, "false"), (&second, "true")] {
                assert_eq!(
                    service
                        .controlled
                        .owner(&prepared.session_id)
                        .unwrap()
                        .session
                        .metadata
                        .get(LOCAL_ECHO_KEY)
                        .map(String::as_str),
                    Some(expected),
                );
            }
            assert_ne!(first.generation, second.generation);
            assert_ne!(first.lease.capability, second.lease.capability);
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: first.forward_id
                        }
                    )
                    .await,
                Response::Applied
            );
            let mut second_socket =
                TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, second.lease.port))
                    .await
                    .unwrap();
            assert_eq!(
                service
                    .controlled
                    .owner(&second.session_id)
                    .unwrap()
                    .session
                    .metadata
                    .get(LOCAL_ECHO_KEY)
                    .map(String::as_str),
                Some("true"),
            );
            // A partial authentication is still an owned pending attachment, with no
            // remote request. Closing its exact forward must interrupt read_exact.
            second_socket
                .write_all(&second.lease.capability.as_bytes()[..7])
                .await
                .unwrap();
            assert!(
                !*service
                    .controlled
                    .owner(&second.session_id)
                    .unwrap()
                    .abort
                    .borrow()
            );
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    service.handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: second.forward_id
                        }
                    )
                )
                .await
                .unwrap(),
                Response::Applied
            );
            let mut byte = [0; 1];
            let closed =
                tokio::time::timeout(Duration::from_secs(2), second_socket.read(&mut byte))
                    .await
                    .unwrap();
            // Cancellation can close the socket before its partial token is read.
            // Accept either TCP closure outcome, but no payload or other error.
            match closed {
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => {
                    panic!("cancelled partial-authentication socket was not retired: {other:?}")
                }
            }
            assert!(service.state.lock().await.sessions.is_empty());
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    async fn wait_for_abort_delivery_tasks(service: &CenteralService) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !service.controlled.tasks.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owned Abort delivery did not retire");
    }

    #[tokio::test]
    async fn blocked_abort_delivery_is_single_owned_and_cancelled_delivery_can_retry() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let service = scenario;
            let (owner, _incoming, peer) = fixture_owner(&service).await;
            let (frames, mut received) = mpsc::channel(1);
            frames.send(b"occupied-fixture-slot".to_vec()).await.unwrap();
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(frames);
            let (observations, mut observed) = mpsc::channel(4);
            *service.controlled.terminal_send_observer.lock().unwrap() = Some(observations);
            service.controlled_abort(&owner).await;
            service.controlled_abort(&owner).await;
            // Cancellation is confined to this service's owned test delivery tasks.
            service.controlled.tasks.state.lock().unwrap().tasks.abort_all();
            wait_for_abort_delivery_tasks(&service).await;
            assert_eq!(received.recv().await.unwrap(), b"occupied-fixture-slot");
            assert!(received.try_recv().is_err());
            assert!(observed.try_recv().is_err(), "blocked delivery must not claim completion");

            service.controlled_abort(&owner).await;
            service.controlled_abort(&owner).await;
            let bytes = tokio::time::timeout(Duration::from_secs(2), received.recv()).await.unwrap().unwrap();
            assert!(matches!(serde_json::from_slice::<PeerFrame>(&bytes).unwrap(),
                PeerFrame::ControlledStream { app_id, session_id, generation, event: WireEvent::Abort }
                if app_id == "owned.ssh" && session_id == "owned-session" && generation == "owned-stream-generation"));
            let result = tokio::time::timeout(Duration::from_secs(2), observed.recv()).await.unwrap().unwrap();
            assert_eq!(result.peer, peer);
            assert_eq!(result.transport_generation, 7);
            assert_eq!(result.event_kind, "abort");
            assert!(result.send_succeeded);
            wait_for_abort_delivery_tasks(&service).await;
            service.controlled_abort(&owner).await;
            wait_for_abort_delivery_tasks(&service).await;
            assert!(received.try_recv().is_err(), "concurrent or completed delivery was duplicated");
            assert!(observed.try_recv().is_err());
            assert!(!owner.settlement.borrow().confirmed(), "send success is not remote cleanup");
            assert!(Arc::ptr_eq(&owner, &service.controlled.owner("owned-session").unwrap()));
        }).await;
        service.controlled.tasks.shutdown().await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn authenticated_peer_abort_is_not_reopened_by_cancelled_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let (owner, _incoming, peer) = fixture_owner(&service).await;
            service.peer_event_generation = Some((peer, 7));
            let (frames, mut received) = mpsc::channel(1);
            frames
                .send(b"occupied-fixture-slot".to_vec())
                .await
                .unwrap();
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(frames);
            service.controlled_abort(&owner).await;
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Abort,
                )
                .await;
            service
                .controlled
                .tasks
                .state
                .lock()
                .unwrap()
                .tasks
                .abort_all();
            wait_for_abort_delivery_tasks(&service).await;
            assert_eq!(received.recv().await.unwrap(), b"occupied-fixture-slot");
            service.controlled_abort(&owner).await;
            wait_for_abort_delivery_tasks(&service).await;
            assert!(
                received.try_recv().is_err(),
                "peer Abort must not be echoed after cancellation"
            );
            assert!(!owner.settlement.borrow().confirmed());
            assert!(owner.settlement.borrow().cleanup.is_none());
            assert!(Arc::ptr_eq(
                &owner,
                &service.controlled.owner("owned-session").unwrap()
            ));
        })
        .await;
        service.controlled.tasks.shutdown().await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn failed_abort_send_then_exact_forward_retry_recovers_terminal_settlement() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let waits = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
        let scenario = service.clone();
        let scenario_waits = waits.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let (owner, _incoming, peer) = fixture_owner(&service).await;
            service.peer_event_generation = Some((peer, 7));
            let original = owner.clone();
            let (observations, mut observed) = mpsc::channel(4);
            *service.controlled.terminal_send_observer.lock().unwrap() = Some(observations);
            let (failed_route, unavailable_receiver) = mpsc::channel(1);
            drop(unavailable_receiver);
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(failed_route);

            let closer = service.clone();
            scenario_waits.lock().await.spawn(async move {
                closer
                    .handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: "owned-forward".into(),
                        },
                    )
                    .await
            });
            let failed = tokio::time::timeout(Duration::from_secs(2), observed.recv())
                .await
                .expect("first Abort send did not finish")
                .expect("send observer closed");
            assert_eq!(failed.peer, peer);
            assert_eq!(failed.transport_generation, 7);
            assert_eq!(failed.app_id, "owned.ssh");
            assert_eq!(failed.session_id, "owned-session");
            assert_eq!(failed.stream_generation, "owned-stream-generation");
            assert_eq!(failed.event_kind, "abort");
            assert!(
                !failed.send_succeeded,
                "fixture must exercise a real failed queue send"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while !service.controlled.tasks.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("failed send task did not retire");
            assert!(*owner.abort.borrow());
            assert!(!owner.settlement.borrow().confirmed());
            {
                let state = service.state.lock().await;
                let stored = state.session_routes["owned-session"][0]
                    .controlled
                    .as_ref()
                    .unwrap();
                assert!(stored.abort);
                assert!(stored.cleanup.is_none());
            }
            {
                // Model cancellation of the caller's wait, never cancellation of delivery ownership.
                let mut pending = scenario_waits.lock().await;
                assert!(pending.try_join_next().is_none());
                pending.abort_all();
                assert!(
                    pending
                        .join_next()
                        .await
                        .unwrap()
                        .unwrap_err()
                        .is_cancelled()
                );
                assert!(pending.is_empty());
            }

            let (healthy_route, mut received) = mpsc::channel(4);
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(healthy_route);
            let closer = service.clone();
            scenario_waits.lock().await.spawn(async move {
                closer
                    .handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: "owned-forward".into(),
                        },
                    )
                    .await
            });
            let bytes = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .expect("explicit same-forward retry did not recover the failed Abort delivery")
                .expect("healthy route closed");
            let frame: PeerFrame = serde_json::from_slice(&bytes).unwrap();
            match frame {
                PeerFrame::ControlledStream {
                    app_id,
                    session_id,
                    generation,
                    event: WireEvent::Abort,
                } => {
                    assert_eq!(app_id, "owned.ssh");
                    assert_eq!(session_id, "owned-session");
                    assert_eq!(generation, "owned-stream-generation");
                }
                _ => panic!("Retry admitted a new session or sent a non-terminal frame"),
            }
            let retried = tokio::time::timeout(Duration::from_secs(2), observed.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(retried.send_succeeded);
            assert_eq!(retried.peer, failed.peer);
            assert_eq!(retried.transport_generation, failed.transport_generation);
            assert_eq!(retried.app_id, failed.app_id);
            assert_eq!(retried.session_id, failed.session_id);
            assert_eq!(retried.stream_generation, failed.stream_generation);
            assert_eq!(retried.event_kind, "abort");
            assert!(Arc::ptr_eq(
                &original,
                &service.controlled.owner("owned-session").unwrap()
            ));
            assert!(scenario_waits.lock().await.try_join_next().is_none());
            let cleanup = Cleanup {
                cancelled: true,
                ownership: HostOwnership::MayHaveStarted,
                error: None,
            };
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "wrong-generation",
                    WireEvent::Settled {
                        cleanup: cleanup.clone(),
                    },
                )
                .await;
            assert!(owner.settlement.borrow().cleanup.is_none());
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Settled { cleanup },
                )
                .await;
            assert!(owner.settlement.borrow().cleanup.is_some());
            assert!(
                !owner.settlement.borrow().confirmed(),
                "remote ACK alone cannot confirm local join"
            );
            assert!(scenario_waits.lock().await.try_join_next().is_none());
            owner
                .settlement
                .send_modify(|state| state.local_joined = true);
            let response = tokio::time::timeout(Duration::from_secs(2), async {
                scenario_waits.lock().await.join_next().await
            })
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            assert_eq!(response, Response::Applied);
            assert!(owner.settlement.borrow().confirmed());
            assert!(
                received.try_recv().is_err(),
                "unexpected extra retry/admission/payload frame"
            );
            assert!(
                observed.try_recv().is_err(),
                "unexpected additional terminal send"
            );
            assert_eq!(service.controlled.tables().owners.len(), 1);
            assert_eq!(owner.forward_id.as_deref(), Some("owned-forward"));
        })
        .await;
        // The original assertion survives cleanup; no fake ACK is injected on failure.
        {
            let mut pending = waits.lock().await;
            pending.abort_all();
            while pending.join_next().await.is_some() {}
        }
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn explicit_close_reconciliation_is_single_flight_and_cancellation_keeps_suppression() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let (owner, _incoming, peer) = fixture_owner(&service).await;
            service.peer_event_generation = Some((peer, 7));
            let (frames, mut received) = mpsc::channel(1);
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(frames.clone());
            service.controlled_abort(&owner).await;
            let first = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                serde_json::from_slice::<PeerFrame>(&first).unwrap(),
                PeerFrame::ControlledStream {
                    event: WireEvent::Abort,
                    ..
                }
            ));
            wait_for_abort_delivery_tasks(&service).await;

            frames.send(b"occupied".to_vec()).await.unwrap();
            service.controlled_abort_delivery(&owner, true).await;
            service.controlled_abort_delivery(&owner, true).await;
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Abort,
                )
                .await;
            // Peer intent must not reopen an already in-flight explicit retry.
            service.controlled_abort_delivery(&owner, true).await;
            assert!(matches!(
                *owner.abort_delivery.lock().unwrap(),
                AbortDeliveryState::InFlight {
                    suppress_repeats: true
                }
            ));
            assert_eq!(
                service.controlled.tasks.state.lock().unwrap().tasks.len(),
                1
            );
            service
                .controlled
                .tasks
                .state
                .lock()
                .unwrap()
                .tasks
                .abort_all();
            wait_for_abort_delivery_tasks(&service).await;
            assert_eq!(received.recv().await.unwrap(), b"occupied");
            service.controlled_abort(&owner).await;
            wait_for_abort_delivery_tasks(&service).await;
            assert!(
                received.try_recv().is_err(),
                "ordinary Abort was reopened by cancelled retry"
            );

            service.controlled_abort_delivery(&owner, true).await;
            let retried = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                serde_json::from_slice::<PeerFrame>(&retried).unwrap(),
                PeerFrame::ControlledStream {
                    event: WireEvent::Abort,
                    ..
                }
            ));
            wait_for_abort_delivery_tasks(&service).await;
            assert!(
                received.try_recv().is_err(),
                "in-flight retry was duplicated"
            );
            assert!(!owner.settlement.borrow().confirmed());
            assert!(owner.settlement.borrow().cleanup.is_none());
        })
        .await;
        service.controlled.tasks.shutdown().await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn cached_settled_replay_is_authenticated_single_flight_and_cancel_retryable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let (original, _incoming, peer) = fixture_owner(&service).await;
            let (owner, _destination_incoming) =
                Owner::new(original.session.clone(), original.generation.clone(), None);
            owner
                .durable
                .store(true, std::sync::atomic::Ordering::Release);
            *owner.peer.lock().unwrap() = original.binding();
            service
                .controlled
                .tables()
                .owners
                .insert("owned-session".into(), owner.clone());
            service.peer_event_generation = Some((peer, 7));
            let cleanup = Cleanup {
                cancelled: true,
                ownership: HostOwnership::MayHaveStarted,
                error: Some("owned negative cleanup outcome".into()),
            };
            service
                .controlled_store(&owner, |stored| stored.cleanup = Some(cleanup.clone()))
                .await
                .unwrap();
            owner.settlement.send_modify(|state| {
                // This fixture models a destination that admitted host work.
                state.remote_started = true;
                state.cleanup = Some(cleanup.clone());
                state.local_joined = true;
            });
            let (frames, mut received) = mpsc::channel(1);
            frames.send(b"occupied".to_vec()).await.unwrap();
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(frames);

            for (candidate_peer, app, generation, transport) in [
                ([0; 32], "owned.ssh", "owned-stream-generation", 7),
                (peer, "other.app", "owned-stream-generation", 7),
                (peer, "owned.ssh", "stale-stream", 7),
                (peer, "owned.ssh", "owned-stream-generation", 99),
            ] {
                service.peer_event_generation = Some((candidate_peer, transport));
                service
                    .handle_controlled_frame(
                        candidate_peer,
                        app,
                        "owned-session",
                        generation,
                        WireEvent::Abort,
                    )
                    .await;
                assert!(
                    !owner
                        .settled_replay_in_flight
                        .load(std::sync::atomic::Ordering::Acquire)
                );
                assert!(!*owner.abort.borrow());
            }
            service.peer_event_generation = Some((peer, 7));
            for _ in 0..2 {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    service.handle_controlled_frame(
                        peer,
                        "owned.ssh",
                        "owned-session",
                        "owned-stream-generation",
                        WireEvent::Abort,
                    ),
                )
                .await
                .expect("full outgoing queue blocked peer dispatcher");
            }
            assert!(
                owner
                    .settled_replay_in_flight
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert_eq!(
                service.controlled.tasks.state.lock().unwrap().tasks.len(),
                1
            );
            service
                .controlled
                .tasks
                .state
                .lock()
                .unwrap()
                .tasks
                .abort_all();
            wait_for_abort_delivery_tasks(&service).await;
            assert!(
                !owner
                    .settled_replay_in_flight
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert_eq!(received.recv().await.unwrap(), b"occupied");
            assert!(received.try_recv().is_err());

            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Abort,
                )
                .await;
            let bytes = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap();
            match serde_json::from_slice::<PeerFrame>(&bytes).unwrap() {
                PeerFrame::ControlledStream {
                    app_id,
                    session_id,
                    generation,
                    event: WireEvent::Settled { cleanup: replayed },
                } => {
                    assert_eq!(app_id, "owned.ssh");
                    assert_eq!(session_id, "owned-session");
                    assert_eq!(generation, "owned-stream-generation");
                    assert_eq!(replayed.error, cleanup.error);
                    assert!(replayed.cancelled);
                    assert!(matches!(replayed.ownership, HostOwnership::MayHaveStarted));
                }
                _ => panic!("reconciliation must send only cached Settled"),
            }
            wait_for_abort_delivery_tasks(&service).await;
            service.controlled_abort(&owner).await;
            wait_for_abort_delivery_tasks(&service).await;
            assert!(
                received.try_recv().is_err(),
                "cached replay echoed Abort or duplicated delivery"
            );
            assert!(!owner.settlement.borrow().confirmed());
            assert_eq!(service.controlled.tables().owners.len(), 1);
            assert!(Arc::ptr_eq(
                &owner,
                &service.controlled.owner("owned-session").unwrap()
            ));
        })
        .await;
        service.controlled.tasks.shutdown().await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn successful_abort_then_failed_settled_delivery_exact_retry_recovers_cached_cleanup() {
        for host_error in [None, Some("owned host cleanup failed")] {
            let source_temp = tempfile::tempdir().unwrap();
            let destination_temp = tempfile::tempdir().unwrap();
            let source = CenteralService::open(source_temp.path().to_path_buf()).unwrap();
            let destination = CenteralService::open(destination_temp.path().to_path_buf()).unwrap();
            let waits = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
            let mut source_case = source.clone();
            let mut destination_case = destination.clone();
            let scenario_waits = waits.clone();
            let outcome = tokio::spawn(async move {
                let (source_owner, _source_incoming, source_peer) = fixture_owner(&source_case).await;
                let (template, _template_incoming, destination_peer) = fixture_owner(&destination_case).await;
                source_case.peer_event_generation = Some((source_peer, 7));
                destination_case.peer_event_generation = Some((destination_peer, 7));
                // Same bounded fake-frame protocol fixture, but a destination owner has no local forward.
                // This is not a real account/network/PTY admission claim.
                let (destination_owner, _destination_incoming) = Owner::new(
                    template.session.clone(), template.generation.clone(), None,
                );
                destination_owner.durable.store(true, std::sync::atomic::Ordering::Release);
                *destination_owner.peer.lock().unwrap() = template.binding();
                destination_owner.ready.send_replace(Some(Ok(true)));
                destination_case.controlled.tables().owners.insert(
                    "owned-session".into(), destination_owner.clone(),
                );
                let (source_route, mut from_source) = mpsc::channel(4);
                *source_case.controlled.outgoing_fixture.lock().unwrap() = Some(source_route);
                let (source_observer, mut source_observed) = mpsc::channel(4);
                *source_case.controlled.terminal_send_observer.lock().unwrap() = Some(source_observer);
                let (failed_route, unavailable_receiver) = mpsc::channel(1);
                drop(unavailable_receiver);
                *destination_case.controlled.outgoing_fixture.lock().unwrap() = Some(failed_route);
                let (destination_observer, mut destination_observed) = mpsc::channel(4);
                *destination_case.controlled.terminal_send_observer.lock().unwrap() = Some(destination_observer);
                let closer = source_case.clone();
                scenario_waits.lock().await.spawn(async move {
                    closer.handle("owned.ssh", Request::CloseLocalForward { forward_id: "owned-forward".into() }).await
                });
                let bytes = tokio::time::timeout(Duration::from_secs(2), from_source.recv()).await.unwrap().unwrap();
                let PeerFrame::ControlledStream { app_id, session_id, generation, event: WireEvent::Abort } = serde_json::from_slice(&bytes).unwrap() else {
                    panic!("Initial close must emit only the owned terminal Abort");
                };
                assert_eq!((&*app_id, &*session_id, &*generation), ("owned.ssh", "owned-session", "owned-stream-generation"));
                let sent = tokio::time::timeout(Duration::from_secs(2), source_observed.recv()).await.unwrap().unwrap();
                assert!(sent.send_succeeded);
                assert_eq!(sent.event_kind, "abort");
                destination_case.handle_controlled_frame(destination_peer, &app_id, &session_id, &generation, WireEvent::Abort).await;
                assert!(*destination_owner.abort.borrow());
                // Fixture host authority reports its actual modeled outcome once. No second cleanup is fabricated.
                let cleanup = Cleanup { cancelled: true, ownership: HostOwnership::MayHaveStarted, error: host_error.map(str::to_owned) };
                destination_case.finish_controlled_destination(&destination_owner, cleanup).await;
                destination_owner.settlement.send_modify(|state| state.local_joined = true);
                let failed = tokio::time::timeout(Duration::from_secs(2), destination_observed.recv()).await.unwrap().unwrap();
                assert_eq!(failed.event_kind, "settled");
                assert!(!failed.send_succeeded, "First Settled must fail its actual queue send");
                assert_eq!(failed.app_id, app_id);
                assert_eq!(failed.session_id, session_id);
                assert_eq!(failed.stream_generation, generation);
                assert!(destination_owner.settlement.borrow().cleanup.is_some());
                assert!(source_owner.settlement.borrow().cleanup.is_none());
                assert!(!source_owner.settlement.borrow().confirmed());
                // Cancel/join only the first fixture caller. Provider delivery ownership remains independent.
                {
                    let mut pending = scenario_waits.lock().await;
                    assert!(pending.try_join_next().is_none());
                    pending.abort_all();
                    assert!(pending.join_next().await.unwrap().unwrap_err().is_cancelled());
                }
                let (healthy_route, mut from_destination) = mpsc::channel(4);
                *destination_case.controlled.outgoing_fixture.lock().unwrap() = Some(healthy_route);
                let closer = source_case.clone();
                scenario_waits.lock().await.spawn(async move {
                    closer.handle("owned.ssh", Request::CloseLocalForward { forward_id: "owned-forward".into() }).await
                });
                // Pump only a frame emitted by exact Close. Never call replay_controlled_session to manufacture recovery.
                let bytes = tokio::time::timeout(Duration::from_secs(2), from_source.recv()).await
                    .expect("Exact-forward Retry did not solicit terminal reconciliation after successful Abort and failed Settled")
                    .expect("source fixture route closed");
                let PeerFrame::ControlledStream { app_id: retried_app, session_id: retried_session, generation: retried_generation, event: WireEvent::Abort } = serde_json::from_slice(&bytes).unwrap() else {
                    panic!("Retry must not issue new admission, payload or another non-terminal frame");
                };
                assert_eq!((&retried_app, &retried_session, &retried_generation), (&app_id, &session_id, &generation));
                destination_case.handle_controlled_frame(destination_peer, &retried_app, &retried_session, &retried_generation, WireEvent::Abort).await;
                let bytes = tokio::time::timeout(Duration::from_secs(2), from_destination.recv()).await
                    .expect("Authenticated terminal retry did not replay stored destination cleanup").unwrap();
                let PeerFrame::ControlledStream { app_id: reply_app, session_id: reply_session, generation: reply_generation, event: WireEvent::Settled { cleanup: replayed } } = serde_json::from_slice(&bytes).unwrap() else {
                    panic!("Destination must reply with its cached terminal outcome only");
                };
                assert_eq!((&reply_app, &reply_session, &reply_generation), (&app_id, &session_id, &generation));
                assert_eq!(replayed.error.as_deref(), host_error);
                assert!(replayed.cancelled);
                assert_eq!(replayed.ownership, HostOwnership::MayHaveStarted);
                source_case.handle_controlled_frame(source_peer, &app_id, &session_id, "wrong-generation", WireEvent::Settled { cleanup: replayed.clone() }).await;
                assert!(source_owner.settlement.borrow().cleanup.is_none());
                source_case.handle_controlled_frame(source_peer, &app_id, &session_id, &generation, WireEvent::Settled { cleanup: replayed }).await;
                assert!(source_owner.settlement.borrow().cleanup.is_some());
                assert!(!source_owner.settlement.borrow().confirmed(), "Remote cleanup alone cannot confirm the local owner joined");
                assert!(scenario_waits.lock().await.try_join_next().is_none());
                source_owner.settlement.send_modify(|state| state.local_joined = true);
                if host_error.is_none() {
                    let response = tokio::time::timeout(Duration::from_secs(2), async { scenario_waits.lock().await.join_next().await }).await.unwrap().unwrap().unwrap();
                    assert_eq!(response, Response::Applied);
                    assert!(source_owner.settlement.borrow().confirmed());
                } else {
                    assert!(!source_owner.settlement.borrow().confirmed(), "Cached negative host cleanup must never become a success");
                    let response = tokio::time::timeout(Duration::from_secs(2), async {
                        scenario_waits.lock().await.join_next().await
                    }).await.expect("known negative cleanup waited for the Provider timeout").unwrap().unwrap();
                    assert!(matches!(response, Response::Error { code, message }
                        if code == "cleanup_pending" && message == CLOSE_REMOTE_FAILED));
                    let closer = source_case.clone();
                    let exact_forward = source_owner.forward_id.clone().unwrap();
                    scenario_waits.lock().await.spawn(async move {
                        closer.handle("owned.ssh", Request::CloseLocalForward { forward_id: exact_forward }).await
                    });
                    let response = tokio::time::timeout(Duration::from_secs(2), async {
                        scenario_waits.lock().await.join_next().await
                    }).await.expect("exact retry lost the known negative cleanup").unwrap().unwrap();
                    assert!(matches!(response, Response::Error { code, message }
                        if code == "cleanup_pending" && message == CLOSE_REMOTE_FAILED));
                    // Prompt failure keeps the same owner and still permits the
                    // explicit Retry to solicit its exact cached terminal outcome.
                    let bytes = tokio::time::timeout(Duration::from_secs(2), from_source.recv()).await.unwrap().unwrap();
                    let PeerFrame::ControlledStream { app_id: retry_app, session_id: retry_session, generation: retry_generation, event: WireEvent::Abort } = serde_json::from_slice(&bytes).unwrap() else {
                        panic!("negative cleanup Retry must only solicit terminal reconciliation");
                    };
                    assert_eq!((&retry_app, &retry_session, &retry_generation), (&app_id, &session_id, &generation));
                    destination_case.handle_controlled_frame(destination_peer, &retry_app, &retry_session, &retry_generation, WireEvent::Abort).await;
                    let bytes = tokio::time::timeout(Duration::from_secs(2), from_destination.recv()).await.unwrap().unwrap();
                    let PeerFrame::ControlledStream { app_id: ack_app, session_id: ack_session, generation: ack_generation, event: WireEvent::Settled { cleanup: repeated } } = serde_json::from_slice(&bytes).unwrap() else {
                        panic!("negative cleanup Retry must replay only cached Settled");
                    };
                    assert_eq!((&ack_app, &ack_session, &ack_generation), (&app_id, &session_id, &generation));
                    assert_eq!(repeated.error.as_deref(), host_error);
                    source_case.handle_controlled_frame(source_peer, &ack_app, &ack_session, &ack_generation, WireEvent::Settled { cleanup: repeated }).await;
                    assert!(!source_owner.settlement.borrow().confirmed());
                    wait_for_abort_delivery_tasks(&source_case).await;
                    wait_for_abort_delivery_tasks(&destination_case).await;
                }
                assert!(Arc::ptr_eq(&source_owner, &source_case.controlled.owner(&session_id).unwrap()));
                assert!(Arc::ptr_eq(&destination_owner, &destination_case.controlled.owner(&session_id).unwrap()));
                assert_eq!(source_case.controlled.tables().owners.len(), 1);
                assert_eq!(destination_case.controlled.tables().owners.len(), 1);
                assert!(from_source.try_recv().is_err() && from_destination.try_recv().is_err(), "No extra terminal/admission/data frames permitted");
            }).await;
            {
                let mut pending = waits.lock().await;
                pending.abort_all();
                while pending.join_next().await.is_some() {}
            }
            source.controlled.join().await;
            destination.controlled.join().await;
            source.backends.shutdown().await.unwrap();
            destination.backends.shutdown().await.unwrap();
            outcome.unwrap();
        }
    }

    #[tokio::test]
    async fn exact_close_waits_for_cleanup_and_accepts_authenticated_terminal_replay() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let (owner, _incoming, peer) = fixture_owner(&service).await;
            service.peer_event_generation = Some((peer, 7));
            let closer = service.clone();
            let mut tasks = tokio::task::JoinSet::new();
            let mut cancelled_watch = owner.abort.subscribe();
            tasks.spawn(async move {
                closer
                    .handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: "owned-forward".into(),
                        },
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(2), cancelled(&mut cancelled_watch))
                .await
                .unwrap();
            owner
                .settlement
                .send_modify(|state| state.local_joined = true);
            assert!(
                tasks.try_join_next().is_none(),
                "local join alone must not confirm host cleanup"
            );
            // The transport was replaced after cancellation. Only an authenticated
            // terminal outcome for this same stream generation may settle the watch.
            service.controlled.hello(peer, 8, true);
            service.peer_event_generation = Some((peer, 8));
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Settled {
                        cleanup: Cleanup {
                            cancelled: true,
                            ownership: HostOwnership::MayHaveStarted,
                            error: None,
                        },
                    },
                )
                .await;
            let response = tokio::time::timeout(Duration::from_secs(2), tasks.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(response, Response::Applied);
            assert!(owner.settlement.borrow().confirmed());
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn payload_credit_is_released_once_by_the_exact_peer_and_sequence() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let (owner, mut incoming, peer) = fixture_owner(&service).await;
            service.peer_event_generation = Some((peer, 7));
            let pool = service.controlled.credit_pool(peer);
            let slot = pool.slots.clone().acquire_owned().await.unwrap();
            let bytes = pool.bytes.clone().acquire_many_owned(4096).await.unwrap();
            *owner.pending_credit.lock().unwrap() = Some(Credit {
                sequence: 1,
                _pool: pool.clone(),
                _slot: slot,
                _bytes: bytes,
            });
            assert_eq!(pool.slots.available_permits(), MAX_CONTROLLED_SLOTS - 1);
            let sibling = peeroxide::KeyPair::from_seed([193; 32]).public_key;
            service
                .handle_controlled_frame(
                    sibling,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Data {
                        data: WireData::Consumed { sequence: 1 },
                    },
                )
                .await;
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "stale-generation",
                    WireEvent::Data {
                        data: WireData::Consumed { sequence: 1 },
                    },
                )
                .await;
            assert_eq!(pool.bytes.available_permits(), MAX_CONTROLLED_BYTES - 4096);
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Data {
                        data: WireData::Consumed { sequence: 1 },
                    },
                )
                .await;
            assert!(matches!(
                incoming.recv().await,
                Some(WireData::Consumed { sequence: 1 })
            ));
            assert_eq!(pool.slots.available_permits(), MAX_CONTROLLED_SLOTS);
            assert_eq!(pool.bytes.available_permits(), MAX_CONTROLLED_BYTES);
            service
                .handle_controlled_frame(
                    peer,
                    "owned.ssh",
                    "owned-session",
                    "owned-stream-generation",
                    WireEvent::Data {
                        data: WireData::Consumed { sequence: 1 },
                    },
                )
                .await;
            assert!(incoming.try_recv().is_err());
            assert_eq!(pool.bytes.available_permits(), MAX_CONTROLLED_BYTES);
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn disconnected_shutdown_joins_local_owners_without_inventing_remote_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let service = scenario;
            let (owner, _incoming, peer) = fixture_owner(&service).await;
            let task_owner = owner.clone();
            service.controlled.tasks.spawn(async move {
                let mut abort = task_owner.abort.subscribe();
                cancelled(&mut abort).await;
                task_owner
                    .settlement
                    .send_modify(|state| state.local_joined = true);
            });
            service.controlled_disconnect(peer).await;
            tokio::time::timeout(Duration::from_secs(2), service.controlled.join())
                .await
                .unwrap();
            assert!(owner.settlement.borrow().local_joined);
            assert!(owner.settlement.borrow().cleanup.is_none());
            assert!(!owner.settlement.borrow().confirmed());
            assert!(
                service.state.lock().await.session_routes["owned-session"][0]
                    .controlled
                    .as_ref()
                    .unwrap()
                    .abort
            );
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn conditional_retirement_preserves_replacement_and_reuses_owned_kv_authority() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let service = scenario;
            let resource_id = "hosts/owned-device/shell";
            assert!(matches!(
                service
                    .handle(
                        "owned.ssh",
                        Request::RegisterResource(ResourceRegistration {
                            id: resource_id.into(),
                            display_name: "Shell".into(),
                            kind: ResourceKind::KeyValue,
                            metadata: BTreeMap::new(),
                        })
                    )
                    .await,
                Response::Resource(_)
            ));
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::KvPut {
                            resource_id: resource_id.into(),
                            key: "service".into(),
                            value: b"new-active".to_vec()
                        }
                    )
                    .await,
                Response::Applied
            );
            let first = ControlCapability::generate().unwrap();
            let second = ControlCapability::generate().unwrap();
            for capability in [&first, &second] {
                assert!(matches!(
                    service
                        .handle(
                            "owned.ssh",
                            Request::RegisterTunnel(TunnelRegistration {
                                id: "shell".into(),
                                display_name: "Same name".into(),
                                transport: TunnelTransport::Tcp,
                                host: "127.0.0.1".into(),
                                port: 1,
                                control_capability: Some(capability.clone()),
                            })
                        )
                        .await,
                    Response::Tunnel(_)
                ));
            }
            let retirement = |resource: &str| {
                Some(TunnelRetirement {
                    resource_id: resource.into(),
                    key: "service".into(),
                    value: b"inactive".to_vec(),
                })
            };
            let stale = service
                .handle(
                    "owned.ssh",
                    Request::RemoveControlledTunnel {
                        tunnel_id: "shell".into(),
                        control_capability: first,
                        retirement: retirement(resource_id),
                    },
                )
                .await;
            assert!(
                matches!(stale, Response::Error { code, .. } if code == "publication_replaced")
            );
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::KvGet {
                            resource_id: resource_id.into(),
                            key: "service".into()
                        }
                    )
                    .await,
                Response::Value(Some(b"new-active".to_vec()))
            );
            let failed = service
                .handle(
                    "owned.ssh",
                    Request::RemoveControlledTunnel {
                        tunnel_id: "shell".into(),
                        control_capability: second.clone(),
                        retirement: retirement("not-owned"),
                    },
                )
                .await;
            assert!(matches!(failed, Response::Error { .. }));
            assert_eq!(
                service
                    .controlled
                    .publication("owned.ssh", "shell")
                    .unwrap()
                    .capability,
                second
            );
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::RemoveControlledTunnel {
                            tunnel_id: "shell".into(),
                            control_capability: second,
                            retirement: retirement(resource_id)
                        }
                    )
                    .await,
                Response::Applied
            );
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::KvGet {
                            resource_id: resource_id.into(),
                            key: "service".into()
                        }
                    )
                    .await,
                Response::Value(Some(b"inactive".to_vec()))
            );
            assert!(
                service
                    .controlled
                    .publication("owned.ssh", "shell")
                    .is_none()
            );
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn natural_host_cleanup_waits_for_output_eof_and_final_consumed() {
        for local_echo in [None, Some(false), Some(true)] {
            natural_host_cleanup_with_local_echo(local_echo, false, None).await;
        }
    }

    #[test]
    fn late_cancellation_preserves_an_observed_socket_failure() {
        let mut outcome = Some(Err(SocketError::Failed("owned IO failure".into())));
        record_socket_failure(&mut outcome, SocketError::Cancelled);
        record_socket_failure(&mut outcome, SocketError::Failed("later failure".into()));
        assert!(
            matches!(outcome, Some(Err(SocketError::Failed(ref error))) if error == "owned IO failure")
        );

        let mut outcome = Some(Err(SocketError::Cancelled));
        record_socket_failure(&mut outcome, SocketError::Failed("owned IO failure".into()));
        record_socket_failure(&mut outcome, SocketError::Cancelled);
        assert!(
            matches!(outcome, Some(Err(SocketError::Failed(ref error))) if error == "owned IO failure")
        );
    }

    #[tokio::test]
    async fn late_abort_after_host_cleanup_keeps_retirement_and_real_host_errors() {
        for host_error in [None, Some("owned host cleanup failed")] {
            natural_host_cleanup_with_local_echo(None, true, host_error).await;
        }
    }

    async fn destination_cancel_ordering_case(
        host_error: Option<&'static str>,
        pump_failure: bool,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let host_tasks = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
        let scenario_hosts = host_tasks.clone();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(8), async move {
                let mut service = scenario;
                let (original, _old_incoming, peer) = fixture_owner(&service).await;
                let (owner, incoming) =
                    Owner::new(original.session.clone(), original.generation.clone(), None);
                owner
                    .durable
                    .store(true, std::sync::atomic::Ordering::Release);
                *owner.peer.lock().unwrap() = original.binding();
                service
                    .controlled
                    .tables()
                    .owners
                    .insert(owner.session.id.clone(), owner.clone());
                service.peer_event_generation = Some((peer, 7));
                let control_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .unwrap();
                let data_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .unwrap();
                let capability = ControlCapability::generate().unwrap();
                let token = ControlCapability::generate().unwrap();
                let endpoint = HostEndpoint {
                    port: control_listener.local_addr().unwrap().port(),
                    capability: capability.clone(),
                };
                let data_port = data_listener.local_addr().unwrap().port();
                service.controlled.tables().publications.insert(
                    ("owned.ssh".into(), "owned-shell".into()),
                    Publication {
                        endpoint: endpoint.clone(),
                        owner: None,
                    },
                );
                let (observed, observation) = tokio::sync::oneshot::channel();
                scenario_hosts.lock().await.spawn(async move {
                    let (mut control, _) = control_listener.accept().await.unwrap();
                    let (session_id, attempt) =
                        match read_control_frame(&mut control).await.unwrap().unwrap() {
                            ControlFrame::Begin {
                                version,
                                session_id,
                                attempt,
                                capability: actual,
                                ..
                            } => {
                                assert_eq!(version, CONTROL_VERSION);
                                assert_eq!(actual, capability);
                                (session_id, attempt)
                            }
                            _ => panic!("expected owned Begin"),
                        };
                    write_control_frame(
                        &mut control,
                        &ControlFrame::ReadyData {
                            version: CONTROL_VERSION,
                            session_id: session_id.clone(),
                            attempt: attempt.clone(),
                            port: data_port,
                            token: token.clone(),
                        },
                    )
                    .await
                    .unwrap();
                    let (mut data, _) = data_listener.accept().await.unwrap();
                    let mut actual_token = [0u8; 32];
                    data.read_exact(&mut actual_token).await.unwrap();
                    assert_eq!(&actual_token, token.as_bytes());
                    assert!(matches!(read_control_frame(&mut control).await.unwrap(),
                        Some(ControlFrame::Start { session_id: id, attempt: generation })
                        if id == session_id && generation == attempt));
                    write_control_frame(
                        &mut control,
                        &ControlFrame::Started {
                            session_id: session_id.clone(),
                            attempt: attempt.clone(),
                        },
                    )
                    .await
                    .unwrap();
                    assert!(matches!(read_control_frame(&mut control).await.unwrap(),
                        Some(ControlFrame::Cancel { session_id: id, attempt: generation })
                        if id == session_id && generation == attempt));
                    // This fake host deliberately returns its cleanup ACK without
                    // requiring data EOF, as the built-in Cancel path does. Observe
                    // whether Provider already discarded data before that ACK.
                    let mut byte = [0u8; 1];
                    let before_ack =
                        tokio::time::timeout(Duration::from_millis(100), data.read(&mut byte))
                            .await;
                    let data_closed_before_ack = match before_ack {
                        Err(_) => false,
                        Ok(Ok(0)) => true,
                        other => panic!("unexpected fixture data before cleanup ACK: {other:?}"),
                    };
                    let _ = observed.send(data_closed_before_ack);
                    write_control_frame(
                        &mut control,
                        &ControlFrame::CleanupComplete {
                            session_id,
                            attempt,
                            reason: CleanupReason::Cancelled,
                            error: host_error.map(str::to_owned),
                        },
                    )
                    .await
                    .unwrap();
                    // After ACK (or a pre-existing pump failure), ordinary owned
                    // socket closure must complete without another host action.
                    assert_eq!(
                        tokio::time::timeout(Duration::from_secs(2), data.read(&mut byte))
                            .await
                            .unwrap()
                            .unwrap(),
                        0
                    );
                });
                let (frames, mut captured) = mpsc::channel(4);
                *service.controlled.outgoing_fixture.lock().unwrap() = Some(frames);
                let tunnel = TunnelRecord {
                    id: "owned-shell".into(),
                    owner_app: "owned.ssh".into(),
                    display_name: "Owned cleanup ordering".into(),
                    transport: TunnelTransport::Tcp,
                    host: "127.0.0.1".into(),
                    port: endpoint.port,
                    endpoint_protocol: TunnelEndpointProtocol::ControlledStreamV1,
                    allowed: Vec::new(),
                };
                let task_service = service.clone();
                let task_owner = owner.clone();
                assert!(service.controlled.tasks.spawn(async move {
                    task_service
                        .run_controlled_destination(task_owner.clone(), incoming, tunnel)
                        .await;
                    task_owner
                        .settlement
                        .send_modify(|state| state.local_joined = true);
                }));
                let ready = captured.recv().await.unwrap();
                assert!(matches!(
                    serde_json::from_slice::<PeerFrame>(&ready).unwrap(),
                    PeerFrame::ControlledStream {
                        event: WireEvent::Ready {
                            controlled_host: true
                        },
                        ..
                    }
                ));
                if pump_failure {
                    // A real coordinator failure must survive a clean host ACK.
                    // Invalid sequence is rejected before any byte reaches the host.
                    owner
                        .incoming
                        .send(WireData::Payload {
                            sequence: 2,
                            bytes: vec![1],
                        })
                        .await
                        .unwrap();
                } else {
                    service
                        .handle_controlled_frame(
                            peer,
                            "owned.ssh",
                            "owned-session",
                            "owned-stream-generation",
                            WireEvent::Abort,
                        )
                        .await;
                }
                let bytes = captured.recv().await.unwrap();
                let cleanup = match serde_json::from_slice::<PeerFrame>(&bytes).unwrap() {
                    PeerFrame::ControlledStream {
                        event: WireEvent::Settled { cleanup },
                        ..
                    } => cleanup,
                    _ => panic!("cancelled fixture emitted unexpected data or admission"),
                };
                assert!(cleanup.cancelled);
                assert!(matches!(cleanup.ownership, HostOwnership::MayHaveStarted));
                let data_closed_before_ack = observation.await.unwrap();
                if pump_failure {
                    assert!(
                        data_closed_before_ack,
                        "real failed pump should have retired its data owner"
                    );
                    assert_eq!(
                        cleanup.error.as_deref(),
                        Some("invalid controlled input payload or sequence")
                    );
                } else {
                    assert!(
                        !data_closed_before_ack,
                        "explicit Abort discarded host data before cleanup ACK"
                    );
                    assert_eq!(
                        cleanup.error.as_deref(),
                        host_error,
                        "host cleanup error must remain unchanged"
                    );
                }
                let mut settlement = owner.settlement.subscribe();
                while !settlement.borrow().local_joined {
                    settlement.changed().await.unwrap();
                }
                assert_eq!(
                    settlement.borrow().confirmed(),
                    !pump_failure && host_error.is_none()
                );
            })
            .await
            .expect("owned cancellation ordering scenario timed out");
        })
        .await;
        // Retain all fixture owners even when the intended regression asserts.
        service.controlled.tasks.shutdown().await;
        service.controlled.join().await;
        let mut hosts = host_tasks.lock().await;
        if outcome.is_err() {
            hosts.abort_all();
        }
        let host_outcome = tokio::time::timeout(Duration::from_secs(3), async {
            let mut errors = Vec::new();
            while let Some(result) = hosts.join_next().await {
                if let Err(error) = result {
                    errors.push(error.to_string());
                }
            }
            errors
        })
        .await;
        if host_outcome.is_err() {
            hosts.abort_all();
            while hosts.join_next().await.is_some() {}
        }
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
        assert!(host_outcome.unwrap().is_empty());
    }

    #[tokio::test]
    async fn explicit_abort_keeps_host_data_until_cleanup_ack_and_preserves_host_error() {
        destination_cancel_ordering_case(None, false).await;
        destination_cancel_ordering_case(Some("owned host cleanup failed"), false).await;
    }

    #[tokio::test]
    async fn clean_host_cancel_ack_does_not_erase_a_failed_data_pump() {
        destination_cancel_ordering_case(None, true).await;
    }

    async fn natural_host_cleanup_with_local_echo(
        requested_echo: Option<bool>,
        late_abort: bool,
        host_error: Option<&'static str>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let host_tasks = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
        let scenario_hosts = host_tasks.clone();
        let outcome = tokio::spawn(async move {
            let mut service = scenario;
            let peer = peeroxide::KeyPair::from_seed([194; 32]).public_key;
            let account = hex::encode(peeroxide::KeyPair::from_seed([195; 32]).public_key);
            let target = {
                let mut state = service.state.lock().await;
                upsert_person(&mut state.people, &account, ConnectionStatus::Connected);
                service.persist(&state).unwrap();
                Target::account_device(&state.local_public_key, &state.current_device_id)
            };
            service.peer_accounts.write().unwrap().insert(peer, account.clone());
            service.peer_event_generation = Some((peer, 7));
            service.controlled.hello(peer, 7, true);
            let (frames, mut captured) = mpsc::channel(8);
            *service.controlled.outgoing_fixture.lock().unwrap() = Some(frames);
            let control_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let data_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let capability = ControlCapability::generate().unwrap();
            let data_token = ControlCapability::generate().unwrap();
            let control_port = control_listener.local_addr().unwrap().port();
            let data_port = data_listener.local_addr().unwrap().port();
            let expected = (0..(2 * MAX_TUNNEL_STREAM_CHUNK + 17)).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            let payload = expected.clone();
            let host_capability = capability.clone();
            scenario_hosts.lock().await.spawn(async move {
                let (mut control, _) = control_listener.accept().await.unwrap();
                let (session_id, attempt) = match read_control_frame(&mut control).await.unwrap().unwrap() {
                    ControlFrame::Begin { version, session_id, attempt, capability, local_echo } => {
                        assert_eq!(version, CONTROL_VERSION);
                        assert_eq!(capability, host_capability);
                        assert_eq!(local_echo, requested_echo.unwrap_or(false));
                        (session_id, attempt)
                    }
                    _ => panic!("host did not receive Begin"),
                };
                write_control_frame(&mut control, &ControlFrame::ReadyData {
                    version: CONTROL_VERSION, session_id: session_id.clone(), attempt: attempt.clone(), port: data_port, token: data_token.clone(),
                }).await.unwrap();
                let (mut data, _) = data_listener.accept().await.unwrap();
                let mut received_token = [0u8; 32];
                data.read_exact(&mut received_token).await.unwrap();
                assert_eq!(&received_token, data_token.as_bytes());
                assert!(matches!(read_control_frame(&mut control).await.unwrap(), Some(ControlFrame::Start { session_id: id, attempt: generation }) if id == session_id && generation == attempt));
                write_control_frame(&mut control, &ControlFrame::Started { session_id: session_id.clone(), attempt: attempt.clone() }).await.unwrap();
                // Deliberately complete the independent host authority before its
                // accepted output is delivered. The Provider must keep draining.
                write_control_frame(&mut control, &ControlFrame::CleanupComplete {
                    session_id, attempt, reason: CleanupReason::Completed, error: host_error.map(str::to_owned),
                }).await.unwrap();
                // No remote stdin EOF was injected: this directional EOF proves
                // the Provider processed CleanupComplete before output begins.
                let mut no_stdin = [0u8; 1];
                assert_eq!(data.read(&mut no_stdin).await.unwrap(), 0);
                data.write_all(&payload).await.unwrap();
                data.shutdown().await.unwrap();
                assert!(read_control_frame(&mut control).await.unwrap().is_none());
            });
            assert!(matches!(service.handle("owned.ssh", Request::RegisterTunnel(TunnelRegistration {
                id: "owned-shell".into(), display_name: "Same name".into(), transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(), port: control_port, control_capability: Some(capability),
            })).await, Response::Tunnel(_)));
            assert_eq!(service.handle("owned.ssh", Request::SetTunnelAccess {
                tunnel_id: "owned-shell".into(), target: Target::account_device(&account, hex::encode(peer)), allowed: true,
            }).await, Response::Applied);
            let mut session = SessionRecord {
                id: "owned-drain-session".into(), owner_app: "owned.ssh".into(), target,
                protocol: "centeral.tunnel.tcp".into(), transport: SessionTransport::ReliableStream, status: SessionStatus::Requested,
                metadata: BTreeMap::from([("tunnel_id".into(), "owned-shell".into()), (GENERATION_KEY.into(), "owned-drain-generation".into())]), created_at: unix_millis(),
            };
            if let Some(local_echo) = requested_echo {
                session.metadata.insert(LOCAL_ECHO_KEY.into(), local_echo.to_string());
            }
            service.handle_tunnel_request(peer, "owned.ssh", session).await;
            let mut received = Vec::new();
            let mut last_sequence = 0;
            let mut ready = false;
            let mut eof = false;
            loop {
                let bytes = tokio::time::timeout(Duration::from_secs(5), captured.recv()).await.unwrap().expect("frame channel closed");
                let frame: PeerFrame = serde_json::from_slice(&bytes).unwrap();
                let PeerFrame::ControlledStream { app_id, session_id, generation, event } = frame else { panic!("unexpected frame kind"); };
                assert_eq!(app_id, "owned.ssh"); assert_eq!(session_id, "owned-drain-session"); assert_eq!(generation, "owned-drain-generation");
                match event {
                    WireEvent::Ready { controlled_host } => { assert!(controlled_host); assert!(!ready); ready = true; }
                    WireEvent::Data { data: WireData::Payload { sequence, bytes } } => {
                        assert!(ready); assert!(!eof); assert_eq!(sequence, last_sequence + 1);
                        last_sequence = sequence; received.extend_from_slice(&bytes);
                        if received.len() == expected.len() {
                            let owner = service.controlled.owner(&session_id).unwrap();
                            assert!(owner.settlement.borrow().cleanup.is_none(), "host ACK alone cannot settle the remote stream");
                            assert!(!owner.settlement.borrow().local_joined);
                            assert!(owner.pending_credit.lock().unwrap().is_some());
                            assert!(captured.try_recv().is_err(), "output EOF/settlement cannot pass an unconsumed tail");
                            if late_abort {
                                // The host ACK was processed before it wrote this payload.
                                // Abort while the final exact consumption ACK is withheld.
                                service.handle_controlled_frame(peer, &app_id, &session_id, &generation, WireEvent::Abort).await;
                                continue;
                            }
                        }
                        service.handle_controlled_frame(peer, &app_id, &session_id, &generation, WireEvent::Data { data: WireData::Consumed { sequence } }).await;
                    }
                    WireEvent::Data { data: WireData::Eof { last_sequence: end } } => {
                        assert!(!late_abort, "cancelled output must not gain an EOF success claim");
                        assert_eq!(end, last_sequence); assert_eq!(received, expected); eof = true;
                    }
                    WireEvent::Settled { cleanup } => {
                        assert!(ready); assert_eq!(received, expected);
                        assert_eq!(eof, !late_abort);
                        assert_eq!(cleanup.cancelled, late_abort);
                        assert_eq!(cleanup.error.as_deref(), host_error);
                        break;
                    }
                    _ => panic!("unexpected stream event"),
                }
            }
            let owner = service.controlled.owner("owned-drain-session").unwrap();
            let mut settled = owner.settlement.subscribe();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !settled.borrow().local_joined { settled.changed().await.unwrap(); }
            }).await.unwrap();
            assert_eq!(settled.borrow().confirmed(), host_error.is_none());
            assert_eq!(settled.borrow().cleanup.as_ref().unwrap().error.as_deref(), host_error);
            assert!(owner.pending_credit.lock().unwrap().is_none());
        }).await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        let mut hosts = host_tasks.lock().await;
        if outcome.is_err() {
            hosts.abort_all();
        }
        let host_outcome = tokio::time::timeout(Duration::from_secs(5), async {
            let mut errors = Vec::new();
            while let Some(result) = hosts.join_next().await {
                if let Err(error) = result {
                    errors.push(error.to_string());
                }
            }
            errors
        })
        .await;
        if host_outcome.is_err() {
            hosts.abort_all();
            while hosts.join_next().await.is_some() {}
        }
        outcome.unwrap();
        assert!(host_outcome.unwrap().is_empty());
    }

    #[tokio::test]
    async fn unregister_retires_prepared_lease_and_publication_before_remote_admission() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let service = scenario;
            assert!(matches!(
                service
                    .handle(
                        "owned.ssh",
                        Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                            display_name: "Owned shell".into(),
                            protocols: vec!["centeral.tunnel.tcp".into()],
                        })
                    )
                    .await,
                Response::App(_)
            ));
            let capability = ControlCapability::generate().unwrap();
            assert!(matches!(
                service
                    .handle(
                        "owned.ssh",
                        Request::RegisterTunnel(TunnelRegistration {
                            id: "owned-shell".into(),
                            display_name: "Shell".into(),
                            transport: TunnelTransport::Tcp,
                            host: "127.0.0.1".into(),
                            port: 1,
                            control_capability: Some(capability),
                        })
                    )
                    .await,
                Response::Tunnel(_)
            ));
            let prepared = pending(&service, "owned-shell").await;
            let owner = service.controlled.owner(&prepared.session_id).unwrap();
            let mut settled = owner.settlement.subscribe();
            assert!(service.state.lock().await.sessions.is_empty());
            assert_eq!(
                service.handle("owned.ssh", Request::UnregisterApp).await,
                Response::Applied
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while !settled.borrow().local_joined {
                    settled.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            assert!(settled.borrow().confirmed());
            assert!(
                service
                    .controlled
                    .publication("owned.ssh", "owned-shell")
                    .is_none()
            );
            assert!(
                TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, prepared.lease.port))
                    .await
                    .is_err()
            );
            assert!(service.state.lock().await.sessions.is_empty());
            assert_eq!(
                service.active_tunnel_relays.available_permits(),
                MAX_ACTIVE_TUNNEL_RELAYS
            );
            assert_eq!(
                service
                    .handle(
                        "owned.ssh",
                        Request::CloseLocalForward {
                            forward_id: prepared.forward_id
                        }
                    )
                    .await,
                Response::Applied
            );
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }

    #[tokio::test]
    async fn settled_history_reopen_preserves_encrypted_registry_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let key = derive_state_key(&[196; 32]);
        let service =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let (owner, _incoming, _) = fixture_owner(&scenario).await;
            let mut state = scenario.state.lock().await;
            state
                .sessions
                .iter_mut()
                .find(|session| session.id == owner.session.id)
                .unwrap()
                .status = SessionStatus::Closed;
            let route = &mut state.session_routes.get_mut(&owner.session.id).unwrap()[0];
            route.status = SessionStatus::Closed;
            route.controlled.as_mut().unwrap().cleanup = Some(Cleanup {
                cancelled: false,
                ownership: HostOwnership::MayHaveStarted,
                error: None,
            });
            prepare_account_state_revision_in_place(&mut state).unwrap();
            scenario.persist(&state).unwrap();
        })
        .await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
        drop(service);
        let before = std::fs::read(state_path(temp.path())).unwrap();
        assert!(before.starts_with(ENCRYPTED_REGISTRY_V2_MAGIC));
        let reopened =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        let after = std::fs::read(state_path(temp.path())).unwrap();
        reopened.controlled.join().await;
        reopened.backends.shutdown().await.unwrap();
        // Encrypted registry persistence generates a fresh nonce, so byte equality
        // proves this clean reopen did not perform a redundant whole-file rewrite.
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn source_request_and_abort_share_one_admission_order() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let scenario = service.clone();
        let outcome = tokio::spawn(async move {
            let (basis, _incoming, peer) = fixture_owner(&scenario).await;
            let binding = PeerBinding { peer, generation: 7 };
            let (frames, mut captured) = mpsc::channel(8);
            *scenario.controlled.outgoing_fixture.lock().unwrap() = Some(frames);
            let make_owner = |id: &str| {
                let mut session = basis.session.clone();
                session.id = id.into(); session.status = SessionStatus::Requested;
                let generation = format!("{id}-generation");
                session.metadata.insert(GENERATION_KEY.into(), generation.clone());
                Owner::new(session, generation, Some(format!("{id}-forward"))).0
            };
            let cancelled_owner = make_owner("cancel-before-admission");
            scenario.controlled.insert(cancelled_owner.clone()).unwrap();
            let state = scenario.state.lock().await;
            let request = scenario.send_controlled_request(&cancelled_owner, binding);
            tokio::pin!(request);
            // Poll the real admission helper through binding/order acquisition to
            // its owned state-lock wait, without sleeping or adding a test hook.
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(request.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            }).await;
            assert_eq!(cancelled_owner.binding(), Some(binding));
            cancelled_owner.cancel();
            let abort_send = scenario.send_controlled_abort(&cancelled_owner);
            tokio::pin!(abort_send);
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(abort_send.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            }).await;
            assert!(captured.try_recv().is_err());
            drop(state);
            assert!(request.await.is_err());
            abort_send.await.unwrap();
            let bytes = tokio::time::timeout(Duration::from_secs(2), captured.recv()).await.unwrap().unwrap();
            assert!(matches!(serde_json::from_slice::<PeerFrame>(&bytes).unwrap(), PeerFrame::ControlledStream { session_id, event: WireEvent::Abort, .. } if session_id == "cancel-before-admission"));
            assert!(!scenario.state.lock().await.sessions.iter().any(|session| session.id == "cancel-before-admission"));
            assert!(captured.try_recv().is_err());

            let admitted = make_owner("request-before-cancel");
            scenario.controlled.insert(admitted.clone()).unwrap();
            scenario.send_controlled_request(&admitted, binding).await.unwrap();
            scenario.controlled_abort(&admitted).await;
            let first = tokio::time::timeout(Duration::from_secs(2), captured.recv()).await.unwrap().unwrap();
            assert!(matches!(serde_json::from_slice::<PeerFrame>(&first).unwrap(), PeerFrame::SessionRequest { session, .. } if session.id == "request-before-cancel"));
            let second = tokio::time::timeout(Duration::from_secs(2), captured.recv()).await.unwrap().unwrap();
            assert!(matches!(serde_json::from_slice::<PeerFrame>(&second).unwrap(), PeerFrame::ControlledStream { session_id, event: WireEvent::Abort, .. } if session_id == "request-before-cancel"));
            assert!(scenario.state.lock().await.session_routes["request-before-cancel"][0].controlled.as_ref().unwrap().abort);
        }).await;
        service.controlled.join().await;
        service.backends.shutdown().await.unwrap();
        outcome.unwrap();
    }
}
