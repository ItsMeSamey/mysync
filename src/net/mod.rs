//! Account rendezvous and encrypted peeroxide transport.

pub(crate) mod late_lan;
#[cfg(test)]
#[path = "native_route_tests.rs"]
mod native_route_tests;
mod observations;
#[cfg(all(windows, feature = "linux-vpn"))]
pub(crate) mod original_route;
pub(crate) mod retained_frame;
#[cfg(test)]
pub(crate) use observations::TransportSocketObservation as TestTransportSocketObservation;
pub(crate) use observations::{ConnectionObservation, NetworkRoute};
use observations::{
    ConnectionObserver, FrameCounters, LocalCandidateObservation, TransportSocketObservation,
    project_route_observation,
};

use blake2::{Blake2b512, Digest};
use peeroxide::{JoinOpts, SwarmConfig, SwarmConnection, SwarmHandle, discovery_key};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

const CONNECTION_QUEUE: usize = 256;
const INCOMING_QUEUE: usize = 1_024;
const NETWORK_OUTGOING_QUEUE_BYTES: usize = 64 * 1024 * 1024;
const NETWORK_INCOMING_QUEUE_BYTES: usize = 64 * 1024 * 1024;
// A physical peer cannot occupy all shared admission while its service handler
// waits. These quotas cover every still-admitted generation of that peer.
const PEER_INCOMING_SLOTS: usize = INCOMING_QUEUE / 4;
const PEER_INCOMING_BYTES: usize = NETWORK_INCOMING_QUEUE_BYTES / 4;
const MAX_TRANSPORT_CONNECTIONS: usize = 32_768;
const MAX_DIRECT_ENDPOINTS: usize = 32;
// SecretStream's uint24 body includes a 17-byte authentication overhead.
pub(crate) const MAX_PEER_FRAME_SIZE: usize = 0xFF_FF_FF - 17;
pub(crate) const PEER_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
struct ConnectionEntry {
    generation: u64,
    liveness: Arc<GenerationClosure>,
    sender: mpsc::Sender<OutgoingFrame>,
    // Retain the generation until Disconnected is queued; None stops admission.
    stop: Option<oneshot::Sender<()>>,
    // Replacement/removal ends this generation, independently of stream stop.
    _generation_lifetime: oneshot::Sender<()>,
    // The last Connected queued for this peer, carried through unannounced replacements.
    last_connected_generation: Option<u64>,
    observation: Option<ConnectionObserver>,
}

// Generation values are local lifecycle identifiers, never peer keys, Noise
// challenges or authorization secrets. Do not reuse one within this process;
// the Provider identity separately binds a later process/runtime instance.
static NEXT_CONNECTION_GENERATION: AtomicU64 = AtomicU64::new(1);
const MAX_GENERATION_WATCHERS: usize = 256;

fn allocate_connection_generation(counter: &AtomicU64) -> Option<u64> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(1)?;
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(current),
            Err(observed) => current = observed,
        }
    }
}

struct GenerationRevoker {
    fired: Mutex<bool>,
    callback: Box<dyn Fn() + Send + Sync>,
}
impl GenerationRevoker {
    fn fire(&self) {
        // Serialize completion as well as once-only invocation: closing the
        // connection must not return while a concurrent guard drop is revoking.
        let mut fired = self.fired.lock().unwrap_or_else(|error| error.into_inner());
        if !*fired {
            *fired = true;
            (self.callback)();
        }
    }
}

/// Internal lifetime guard for one exact physical connection generation.
/// Dropping the subscriber revokes its own fixed session once. Callback must
/// be synchronous, non-panicking and must not reenter Swarm/service state or
/// the authority's negotiation map. Capture only the exact session owner.
pub(crate) struct ConnectionGenerationGuard {
    revoker: Arc<GenerationRevoker>,
}
impl Drop for ConnectionGenerationGuard {
    fn drop(&mut self) {
        self.revoker.fire();
    }
}

#[derive(Default)]
struct GenerationClosure {
    // Monotonic flag: packet admission must see retirement even while an earlier
    // generation callback is still waiting to acquire its subsystem lock.
    #[cfg(any(test, all(windows, feature = "linux-vpn")))]
    udp_retired: Arc<AtomicBool>,
    closed: AtomicBool,
    closing: Mutex<()>,
    subscribers: Mutex<Vec<Weak<GenerationRevoker>>>,
}
impl GenerationClosure {
    fn retire_udp(&self) {
        #[cfg(any(test, all(windows, feature = "linux-vpn")))]
        self.udp_retired.store(true, Ordering::Release);
    }
    fn watch(
        &self,
        callback: impl Fn() + Send + Sync + 'static,
    ) -> Result<ConnectionGenerationGuard, String> {
        let mut subscribers = self
            .subscribers
            .lock()
            .map_err(|_| "peer generation watcher unavailable".to_string())?;
        if self.closed.load(Ordering::Acquire) {
            return Err("peer generation admission is closed".into());
        }
        subscribers.retain(|subscriber| subscriber.strong_count() > 0);
        if subscribers.len() >= MAX_GENERATION_WATCHERS {
            return Err("peer generation watcher limit reached".into());
        }
        let revoker = Arc::new(GenerationRevoker {
            fired: Mutex::new(false),
            callback: Box::new(callback),
        });
        subscribers.push(Arc::downgrade(&revoker));
        Ok(ConnectionGenerationGuard { revoker })
    }
    // Never call while holding the connection registry lock. The atomic close
    // closes admission before callbacks run, independent of event queue space.
    fn close(&self) {
        self.retire_udp();
        let _closing = self
            .closing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let callbacks = {
            let mut subscribers = self
                .subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *subscribers)
                .into_iter()
                .filter_map(|subscriber| subscriber.upgrade())
                .collect::<Vec<_>>()
        };
        for callback in callbacks {
            callback.fire();
        }
    }
}
impl ConnectionEntry {
    fn is_open(&self) -> bool {
        self.stop.is_some() && !self.liveness.closed.load(Ordering::Acquire)
    }
}

// Constructed BEFORE spawn; even abort before the child's first poll closes
// this exact entry's admission. Never looks up a replacement by peer/generation.
struct ConnectionTaskClose(Arc<GenerationClosure>);
impl Drop for ConnectionTaskClose {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn watch_connection_generation(
    connections: &ConnectionRegistry,
    peer: [u8; 32],
    generation: u64,
    callback: impl Fn() + Send + Sync + 'static,
) -> Result<ConnectionGenerationGuard, String> {
    let registry = connections
        .lock()
        .map_err(|_| "peer connection registry is unavailable".to_string())?;
    let entry = registry
        .get(&peer)
        .filter(|entry| entry.generation == generation && entry.is_open())
        .ok_or_else(|| "peer connection was closed or replaced".to_string())?;
    // Holding registry makes current-generation validation + registration
    // atomic against stop/replacement. The closure's own closed flag also
    // serializes direct task completion, which does not need the registry.
    entry.liveness.watch(callback)
}

fn close_all_connection_admission(connections: &ConnectionRegistry) {
    let owners = {
        let mut registry = connections
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        #[cfg(any(test, all(windows, feature = "linux-vpn")))]
        for row in registry.values() {
            row.liveness.retire_udp();
        }
        registry.admission_closed = true;
        registry
            .values_mut()
            .map(|entry| (entry.liveness.clone(), entry.stop.take()))
            .collect::<Vec<_>>()
    };
    for (liveness, stop) in owners {
        liveness.close();
        if let Some(stop) = stop {
            let _ = stop.send(());
        }
    }
}

type PeerCloseFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;

pub(crate) struct PeerConnectionClose {
    pub(crate) generation: u64,
    closed: PeerCloseFuture,
}

impl PeerConnectionClose {
    pub(crate) async fn wait(self) {
        self.closed.await;
    }
}

struct OutgoingFrame {
    bytes: Arc<[u8]>,
    _byte_permit: OwnedSemaphorePermit,
    observe_close: bool,
    ack: oneshot::Sender<Result<Option<PeerCloseFuture>, String>>,
}

pub(crate) struct ReservedPeerFrame {
    connections: ConnectionRegistry,
    peer: [u8; 32],
    generation: u64,
    bytes: Arc<[u8]>,
    byte_permit: OwnedSemaphorePermit,
    queue_permit: mpsc::OwnedPermit<OutgoingFrame>,
}

impl ReservedPeerFrame {
    pub(crate) fn commit(self) -> Result<PendingPeerFrame, String> {
        self.commit_inner(false, None)
    }

    pub(crate) fn commit_lan_refresh(
        self,
        snapshot: &peeroxide::LateLanRefreshSnapshot,
    ) -> Result<PendingPeerFrame, String> {
        self.commit_inner(false, Some(snapshot))
    }

    fn commit_inner(
        self,
        observe_close: bool,
        snapshot: Option<&peeroxide::LateLanRefreshSnapshot>,
    ) -> Result<PendingPeerFrame, String> {
        let Self {
            connections,
            peer,
            generation,
            bytes,
            byte_permit,
            queue_permit,
        } = self;
        let (ack_tx, ack_rx) = oneshot::channel();
        {
            let registry = connections
                .lock()
                .map_err(|_| "peer connection registry is unavailable".to_string())?;
            if !registry
                .get(&peer)
                .is_some_and(|entry| entry.generation == generation && entry.is_open())
            {
                return Err("peer connection was closed or replaced".into());
            }
            // Capacity is already reserved: validation and enqueue share this lock.
            let enqueue = || {
                queue_permit.send(OutgoingFrame {
                    bytes,
                    _byte_permit: byte_permit,
                    observe_close,
                    ack: ack_tx,
                });
            };
            if let Some(snapshot) = snapshot {
                // Match final route publication: registry first, listener lease second.
                snapshot
                    .while_current(enqueue)
                    .ok_or("local LAN listener changed")?;
            } else {
                enqueue();
            }
        }
        Ok(PendingPeerFrame {
            connections,
            peer,
            generation,
            ack: ack_rx,
        })
    }
}

pub(crate) struct PendingPeerFrame {
    connections: ConnectionRegistry,
    peer: [u8; 32],
    generation: u64,
    ack: oneshot::Receiver<Result<Option<PeerCloseFuture>, String>>,
}

impl PendingPeerFrame {
    pub(crate) async fn wait(self) -> Result<(), String> {
        self.wait_inner().await.map(|_| ())
    }

    async fn wait_inner(self) -> Result<Option<PeerCloseFuture>, String> {
        match tokio::time::timeout(PEER_SEND_TIMEOUT, self.ack).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("peer connection closed before write completed".into()),
            Err(_) => {
                request_connection_stop(&self.connections, self.peer, Some(self.generation));
                Err("peer stream write timed out".into())
            }
        }
    }
}

#[derive(Default)]
struct ConnectionTable {
    entries: HashMap<[u8; 32], ConnectionEntry>,
    admission_closed: bool,
}

impl From<HashMap<[u8; 32], ConnectionEntry>> for ConnectionTable {
    fn from(entries: HashMap<[u8; 32], ConnectionEntry>) -> Self {
        Self {
            entries,
            admission_closed: false,
        }
    }
}

impl std::ops::Deref for ConnectionTable {
    type Target = HashMap<[u8; 32], ConnectionEntry>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for ConnectionTable {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

type ConnectionRegistry = Arc<Mutex<ConnectionTable>>;

/// Exact sampled endpoint/revision for one live encrypted generation. It does not prevent
/// migration or kernel route changes; the native owner polls it and retires on invalidation.
#[cfg(any(
    test,
    all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))
))]
pub(crate) struct NativeRouteGuard {
    registry: ConnectionRegistry,
    peer: [u8; 32],
    generation: u64,
    route: (NetworkRoute, std::net::SocketAddr, u64),
    invalid: AtomicBool,
    close: Box<dyn Fn() + Send + Sync>,
}
#[cfg(any(
    test,
    all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))
))]
impl NativeRouteGuard {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let current = self.registry.lock().ok().and_then(|rows| {
            let row = rows.get(&self.peer)?;
            if !row.is_open()
                || row.generation != self.generation
                || row.last_connected_generation != Some(self.generation)
            {
                return None;
            }
            row.observation.as_ref()?.stable_route()
        });
        if self.invalid.load(Ordering::Acquire) || current != Some(self.route) {
            self.invalid.store(true, Ordering::Release);
            (self.close)();
            return Err("original native mesh transport route changed or is unknown".into());
        }
        Ok(())
    }
}
#[cfg(any(
    test,
    all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))
))]
fn known_underlays(registry: &ConnectionTable) -> Result<Vec<std::net::IpAddr>, String> {
    let mut destinations = std::collections::BTreeSet::new();
    for row in registry.values().filter(|row| row.is_open()) {
        if row.last_connected_generation != Some(row.generation) {
            return Err("transport announcement is pending".into());
        }
        let (_, endpoint, _) = row
            .observation
            .as_ref()
            .and_then(ConnectionObserver::stable_route)
            .ok_or("a current transport route is unknown")?;
        destinations.insert(endpoint.ip());
        if destinations.len() > 128 {
            return Err("native mesh underlay observation bound exceeded".into());
        }
    }
    if destinations.is_empty() {
        return Err("native mesh has no current underlay".into());
    }
    Ok(destinations.into_iter().collect())
}

fn connection_observations(connections: &ConnectionRegistry) -> Vec<ConnectionObservation> {
    connections.lock().map_or_else(
        |_| Vec::new(),
        |registry| {
            registry
                .iter()
                .filter(|(_, entry)| {
                    entry.is_open() && entry.last_connected_generation == Some(entry.generation)
                })
                .filter_map(|(peer, entry)| {
                    entry
                        .observation
                        .as_ref()?
                        .snapshot(*peer, entry.generation)
                })
                .collect()
        },
    )
}

fn connection_generation_is_current(
    connections: &ConnectionRegistry,
    peer: &[u8; 32],
    generation: u64,
) -> bool {
    connections.lock().is_ok_and(|registry| {
        registry
            .get(peer)
            .is_some_and(|entry| entry.generation == generation && entry.is_open())
    })
}

#[derive(Debug)]
pub enum NetworkEvent {
    Connected {
        peer: [u8; 32],
        generation: u64,
    },
    Disconnected {
        peer: [u8; 32],
        generation: u64,
    },
    Frame {
        peer: [u8; 32],
        generation: u64,
        bytes: Vec<u8>,
        _byte_permit: OwnedSemaphorePermit,
    },
}

impl NetworkEvent {
    pub(crate) fn peer(&self) -> [u8; 32] {
        match self {
            Self::Connected { peer, .. }
            | Self::Disconnected { peer, .. }
            | Self::Frame { peer, .. } => *peer,
        }
    }
}

pub(crate) struct PeerIncomingBudget {
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

pub(crate) struct IncomingBudget {
    slots: Arc<Semaphore>,
    peers: Mutex<HashMap<[u8; 32], std::sync::Weak<PeerIncomingBudget>>>,
}

impl IncomingBudget {
    pub(crate) fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(INCOMING_QUEUE)),
            peers: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn available_slots(&self) -> usize {
        self.slots.available_permits()
    }

    pub(crate) fn peer(&self, peer: [u8; 32]) -> Option<Arc<PeerIncomingBudget>> {
        let mut peers = self.peers.lock().ok()?;
        if let Some(budget) = peers.get(&peer).and_then(std::sync::Weak::upgrade) {
            return Some(budget);
        }
        if peers.len() >= MAX_TRANSPORT_CONNECTIONS {
            peers.retain(|_, budget| budget.strong_count() != 0);
            if peers.len() >= MAX_TRANSPORT_CONNECTIONS {
                return None;
            }
        }
        let budget = Arc::new(PeerIncomingBudget {
            slots: Arc::new(Semaphore::new(PEER_INCOMING_SLOTS)),
            bytes: Arc::new(Semaphore::new(PEER_INCOMING_BYTES)),
        });
        peers.insert(peer, Arc::downgrade(&budget));
        Some(budget)
    }

    pub(crate) async fn reserve(
        &self,
        peer: Arc<PeerIncomingBudget>,
        bytes: usize,
    ) -> Result<IncomingPermit, tokio::sync::AcquireError> {
        // Peer quotas precede shared capacity. A waiter for a stalled peer
        // must not hold any shared slot or wire-byte permit.
        let peer_slot = peer.slots.clone().acquire_owned().await?;
        let peer_bytes = peer.bytes.clone().acquire_many_owned(bytes as u32).await?;
        let slot = self.slots.clone().acquire_owned().await?;
        Ok(IncomingPermit {
            _slot: slot,
            _peer_slot: peer_slot,
            _peer_bytes: peer_bytes,
            _peer: peer,
        })
    }
}

pub(crate) struct IncomingPermit {
    _slot: OwnedSemaphorePermit,
    _peer_slot: OwnedSemaphorePermit,
    _peer_bytes: OwnedSemaphorePermit,
    // Keep the weak registry entry alive through service completion, not only
    // native socket lifetime: reconnects cannot obtain a fresh allowance.
    _peer: Arc<PeerIncomingBudget>,
}

pub(crate) struct AdmittedNetworkEvent {
    pub(crate) event: NetworkEvent,
    pub(crate) admission: IncomingPermit,
}

#[derive(Clone)]
struct IncomingEvents {
    sender: mpsc::Sender<AdmittedNetworkEvent>,
    budget: Arc<IncomingBudget>,
    bytes: Arc<Semaphore>,
}

struct IncomingPeer {
    events: IncomingEvents,
    budget: Arc<PeerIncomingBudget>,
}

impl IncomingPeer {
    async fn reserve(
        &self,
        bytes: usize,
    ) -> Option<(mpsc::Permit<'_, AdmittedNetworkEvent>, IncomingPermit)> {
        let admission = self
            .events
            .budget
            .reserve(self.budget.clone(), bytes)
            .await
            .ok()?;
        let slot = self.events.sender.reserve().await.ok()?;
        Some((slot, admission))
    }
}

#[cfg(test)]
#[derive(Default)]
struct OrderlyTestShutdown {
    destroy_started: bool,
    destroy_result: Option<Result<(), String>>,
    connection_join: Option<Result<(), String>>,
    swarm_join: Option<Result<(), String>>,
}

#[cfg(test)]
async fn cache_owned_test_join(
    task: &mut tokio::task::JoinHandle<()>,
    result: &mut Option<Result<(), String>>,
) {
    if result.is_none() {
        // No await separates observing the original JoinHandle and caching it.
        // Pending handles remain owned; cancellation is an error, never a pass.
        *result = Some(task.await.map_err(|error| error.to_string()));
    }
}

/// Running account-scoped Hyperswarm and its retained encrypted streams.
pub struct Swarm {
    #[cfg(all(windows, feature = "linux-vpn"))]
    windows_bootstrap: Vec<String>,
    local_public_key: [u8; 32],
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    underlay_runtime: Arc<libudx::UdxRuntime>,
    handle: SwarmHandle,
    connections: ConnectionRegistry,
    incoming: AsyncMutex<mpsc::Receiver<AdmittedNetworkEvent>>,
    swarm_task: tokio::task::JoinHandle<()>,
    connection_task: tokio::task::JoinHandle<()>,
    outgoing_bytes: Arc<Semaphore>,
    #[cfg(test)]
    orderly_test_shutdown: AsyncMutex<OrderlyTestShutdown>,
    #[cfg(test)]
    connection_child_join_errors: Arc<Mutex<Vec<String>>>,
}

impl fmt::Debug for Swarm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Swarm")
            .field("connections", &self.connection_count())
            .finish()
    }
}

impl Swarm {
    #[cfg(all(windows, feature = "linux-vpn"))]
    pub(crate) fn windows_bootstrap_nodes(&self) -> &[String] {
        &self.windows_bootstrap
    }

    /// The same runtime passed to the actual peeroxide swarm, never a GUI surrogate.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub(crate) fn underlay_runtime(&self) -> Arc<libudx::UdxRuntime> {
        self.underlay_runtime.clone()
    }

    #[cfg(test)]
    pub(crate) fn owned_fixture_handle(&self) -> &SwarmHandle {
        &self.handle
    }

    #[cfg(test)]
    pub(crate) async fn change_network_for_test(&self) -> Result<(), String> {
        self.handle
            .network_changed()
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) fn network_changes(&self) -> tokio::sync::broadcast::Receiver<u64> {
        self.handle.dht().subscribe_network_changes()
    }

    pub(crate) fn late_lan_session(
        &self,
        peer: &[u8; 32],
        generation: u64,
    ) -> Option<Arc<late_lan::Session>> {
        let rows = self.connections.lock().ok()?;
        let row = rows.get(peer)?;
        if !row.is_open()
            || row.generation != generation
            || row.last_connected_generation != Some(generation)
        {
            return None;
        }
        row.observation.as_ref()?.late_lan.clone()
    }

    // The caller owns the lane lock, matching publication's lane → registry order.
    pub(crate) fn commit_lan_route(
        &self,
        peer: [u8; 32],
        generation: u64,
        proof: peeroxide::LateLanAuthorized,
    ) -> bool {
        let Ok(rows) = self.connections.lock() else {
            return false;
        };
        rows.get(&peer).is_some_and(|row| {
            row.is_open()
                && row.generation == generation
                && row.last_connected_generation == Some(generation)
        }) && proof.commit().is_some()
    }

    pub fn connected_keys(&self) -> Vec<[u8; 32]> {
        self.connections
            .lock()
            .map(|connections| {
                connections
                    .iter()
                    .filter_map(|(peer, entry)| entry.is_open().then_some(*peer))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn is_connected(&self, peer: &[u8; 32]) -> bool {
        self.connections
            .lock()
            .is_ok_and(|connections| connections.get(peer).is_some_and(|entry| entry.is_open()))
    }

    pub(crate) fn connection_generation(&self, peer: &[u8; 32]) -> Option<u64> {
        self.connections
            .lock()
            .ok()?
            .get(peer)
            .filter(|entry| entry.is_open())
            .map(|entry| entry.generation)
    }

    /// Bind an internal session revoker to this exact still-admitting generation.
    /// The callback contract is documented on ConnectionGenerationGuard.
    pub(crate) fn watch_connection_generation(
        &self,
        peer: [u8; 32],
        generation: u64,
        callback: impl Fn() + Send + Sync + 'static,
    ) -> Result<ConnectionGenerationGuard, String> {
        watch_connection_generation(&self.connections, peer, generation, callback)
    }

    pub(crate) fn is_current_generation(&self, peer: &[u8; 32], generation: u64) -> bool {
        connection_generation_is_current(&self.connections, peer, generation)
    }

    /// Samples only the current, announced, live connection generations.
    /// Each counter is monotonic within its generation; fields are sampled
    /// independently while I/O continues. A new generation starts at zero.
    pub(crate) fn connection_observations(&self) -> Vec<ConnectionObservation> {
        connection_observations(&self.connections)
    }

    #[cfg(any(
        test,
        all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))
    ))]
    pub(crate) fn native_underlay_destinations(&self) -> Result<Vec<std::net::IpAddr>, String> {
        let rows = self
            .connections
            .lock()
            .map_err(|_| "connection registry poisoned")?;
        known_underlays(&rows)
    }
    #[cfg(any(
        test,
        all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))
    ))]
    pub(crate) fn bind_native_route(
        &self,
        peer: [u8; 32],
        generation: u64,
        close: impl Fn() + Send + Sync + 'static,
    ) -> Result<NativeRouteGuard, String> {
        let rows = self
            .connections
            .lock()
            .map_err(|_| "connection registry poisoned")?;
        let row = rows
            .get(&peer)
            .ok_or("native mesh peer transport missing")?;
        if !row.is_open()
            || row.generation != generation
            || row.last_connected_generation != Some(generation)
        {
            return Err("native mesh peer transport generation changed".into());
        }
        let route = row
            .observation
            .as_ref()
            .and_then(ConnectionObserver::stable_route)
            .ok_or("native mesh peer route unknown")?;
        Ok(NativeRouteGuard {
            registry: self.connections.clone(),
            peer,
            generation,
            route,
            invalid: AtomicBool::new(false),
            close: Box::new(close),
        })
    }

    #[cfg(all(windows, feature = "linux-vpn"))]
    pub(crate) fn observe_original_route(
        &self,
        peer: [u8; 32],
        generation: u64,
    ) -> Option<original_route::OriginalRoute> {
        let mut route = original_route::bind(&self.connections, peer, generation)?;
        route.dht = self.handle.owned_dht_originals();
        Some(route)
    }

    pub fn connection_count(&self) -> usize {
        self.connections.lock().map_or(0, |connections| {
            connections.values().filter(|entry| entry.is_open()).count()
        })
    }

    /// Begin ordinary destruction while the Provider still consumes network
    /// events. An interrupted destroy receipt is retained as unknown, not retried
    /// into an inferred success from the actor later disappearing.
    #[cfg(test)]
    pub(crate) async fn request_orderly_shutdown_for_test(&self) -> Result<(), String> {
        close_all_connection_admission(&self.connections);
        let mut progress = self.orderly_test_shutdown.lock().await;
        if let Some(result) = &progress.destroy_result {
            return result.clone();
        }
        if progress.destroy_started {
            return Err("original ordinary destroy outcome is unresolved".into());
        }
        progress.destroy_started = true;
        let result = self
            .handle
            .destroy()
            .await
            .map_err(|error| error.to_string());
        progress.destroy_result = Some(result.clone());
        result
    }

    /// Join the original tasks after event consumers ended naturally and their
    /// Swarm references were released. No forced abort or replacement task.
    #[cfg(test)]
    pub(crate) async fn shutdown_owned_orderly_for_test(&mut self) -> Result<(), String> {
        let mut progress = self.orderly_test_shutdown.lock().await;
        match &progress.destroy_result {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(error.clone()),
            None => return Err("ordinary destroy has no confirmed receipt".into()),
        }
        cache_owned_test_join(&mut self.connection_task, &mut progress.connection_join).await;
        cache_owned_test_join(&mut self.swarm_task, &mut progress.swarm_join).await;
        let mut errors = self
            .connection_child_join_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for result in [&progress.connection_join, &progress.swarm_join] {
            if let Some(Err(error)) = result {
                errors.push(error.clone());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Prepare explicit owned qualification shutdown while the Provider still
    /// drains network events. Finished handles are only an ordering barrier:
    /// join_qualification_shutdown must still verify their original results.
    #[cfg(test)]
    pub(crate) async fn prepare_qualification_shutdown(&self) -> Result<(), String> {
        self.request_orderly_shutdown_for_test().await?;
        // A connection child can be waiting to publish Disconnected behind
        // accepted frames. Retiring its consumer first could strand that child.
        // Cancellation retains the destroy receipt and both original handles.
        while !self.connection_task.is_finished() || !self.swarm_task.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Join the exact network tasks after Provider retirement and exclusive
    /// ownership. Errors (including child panic/cancellation) remain failures;
    /// an interrupted join retains its handle and any earlier cached result.
    #[cfg(test)]
    pub(crate) async fn join_qualification_shutdown(&mut self) -> Result<(), String> {
        self.shutdown_owned_orderly_for_test().await
    }

    #[cfg(test)]
    pub(crate) async fn shutdown_owned_for_test(&mut self) -> Result<(), String> {
        close_all_connection_admission(&self.connections);
        self.connection_task.abort();
        self.swarm_task.abort();
        let connection = (&mut self.connection_task).await;
        let swarm = (&mut self.swarm_task).await;
        for result in [connection, swarm] {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                return Err(error.to_string());
            }
        }
        Ok(())
    }

    pub fn local_public_key(&self) -> [u8; 32] {
        self.local_public_key
    }

    /// Looks up an account through its private internal rendezvous key.
    pub async fn connect_account(&self, public_key: [u8; 32]) -> Result<(), String> {
        let mut options = JoinOpts::default();
        options.server = false;
        options.client = true;
        self.handle
            .join(account_discovery_key(&public_key), options)
            .await
            .map_err(|error| format!("connect account: {error}"))
    }

    #[cfg(test)]
    pub(crate) async fn flush_discovery_for_test(&self) -> Result<(), String> {
        self.handle
            .flush()
            .await
            .map_err(|error| format!("initial discovery flush failed: {error}"))
    }

    #[cfg(test)]
    pub(crate) async fn require_account_advertisement_for_test(
        &self,
        account: [u8; 32],
        expected_transport: [u8; 32],
    ) -> Result<(usize, usize), String> {
        // This query observes existing advertisements; it does not join a topic
        // or feed peers into the Swarm's discovery/dial queue.
        let results = self
            .handle
            .dht()
            .lookup(account_discovery_key(&account))
            .await
            .map_err(|error| format!("initial account-topic lookup failed: {error}"))?;
        // HyperDHT filters empty/malformed pages. These are usable result pages,
        // not a count of network replies.
        let pages = results.len();
        let peers = results.iter().map(|result| result.peers.len()).sum();
        if !results.iter().any(|result| {
            result
                .peers
                .iter()
                .any(|peer| peer.public_key == expected_transport)
        }) {
            return Err(format!(
                "initial account-topic lookup completed without the expected owned transport: usable_pages={pages}, advertised_peers={peers}"
            ));
        }
        Ok((pages, peers))
    }

    #[cfg(test)]
    pub(crate) async fn dht_state_for_test(&self) -> String {
        let dht = self.handle.dht();
        let local_prefix = &dht.default_key_pair().public_key[..4];
        let table_size = dht.dht().table_size().await.map_err(|_| "unavailable");
        let stats = dht.dht().stats().await.map_err(|_| "unavailable");
        let table_id_prefix = dht
            .dht()
            .table_id()
            .await
            .map(|id| id.map(|id| [id[0], id[1], id[2], id[3]]))
            .map_err(|_| "unavailable");
        // These commands read actor state; bootstrapped() would add a readiness waiter.
        // Actual initial bootstrap outcome comes from the existing discovery await's trace.
        format!(
            "local_prefix={local_prefix:?}, table_size={table_size:?}, rpc_stats={stats:?}, \
             table_id_prefix={table_id_prefix:?}, bootstrap_state=not_exposed_by_passive_api"
        )
    }

    #[cfg(test)]
    pub(crate) async fn discovery_state_for_test(&self, account: [u8; 32]) -> String {
        // Passive actor snapshots only; do not refresh discovery or feed peers
        // into the dial queue while diagnosing the original startup result.
        let target = self
            .handle
            .status(account_discovery_key(&account))
            .await
            .map(|status| status.map(|status| (status.server, status.client, status.refreshed)));
        let own = self
            .handle
            .status(account_discovery_key(&self.local_public_key))
            .await
            .map(|status| status.map(|status| (status.server, status.client, status.refreshed)));
        let peer = self.handle.peers().get(&account).await.map(|peer| {
            peer.map(|peer| {
                (
                    peer.client,
                    peer.queued,
                    peer.connecting,
                    peer.tried,
                    peer.proven,
                    peer.banned,
                    peer.attempts,
                    peer.relay_addresses.len(),
                )
            })
        });
        let stats = self.handle.stats().await;
        format!(
            "target_roles_refreshed={target:?}, own_roles_refreshed={own:?}, \
             peer_client_queued_connecting_tried_proven_banned_attempts_relays={peer:?}, \
             stats={stats:?}, retained_connections={}",
            self.connection_count(),
        )
    }

    #[cfg(test)]
    pub(crate) async fn account_discovery_requested_for_test(
        &self,
        public_key: [u8; 32],
    ) -> Result<bool, String> {
        self.handle
            .status(account_discovery_key(&public_key))
            .await
            .map(|status| status.is_some_and(|status| status.client))
            .map_err(|error| format!("read account discovery status: {error}"))
    }

    /// Stops discovery for an account after an explicit trust disconnect.
    pub async fn disconnect_account(&self, public_key: [u8; 32]) -> Result<(), String> {
        self.handle
            .leave(account_discovery_key(&public_key))
            .await
            .map_err(|error| format!("disconnect account discovery: {error}"))
    }

    /// Announces a short-lived device-pairing rendezvous. The code itself is
    /// the capability; the account seed is still transferred only through the
    /// retained encrypted peer stream after the provider validates it.
    pub async fn announce_pairing_code(&self, code: &str) -> Result<(), String> {
        let mut options = JoinOpts::default();
        options.server = true;
        options.client = false;
        self.handle
            .join(pairing_discovery_key(code), options)
            .await
            .map_err(|error| format!("announce pairing code: {error}"))
    }

    /// Stops advertising a device-pairing rendezvous once its capability is
    /// consumed or expired.
    pub async fn unannounce_pairing_code(&self, code: &str) -> Result<(), String> {
        self.handle
            .leave(pairing_discovery_key(code))
            .await
            .map_err(|error| format!("stop pairing-code announcement: {error}"))
    }

    /// Connects with only the human-readable pairing code. This avoids
    /// requiring users to paste the QR payload's account metadata.
    pub async fn connect_pairing_code(&self, code: &str) -> Result<(), String> {
        let mut options = JoinOpts::default();
        options.server = false;
        options.client = true;
        self.handle
            .join(pairing_discovery_key(code), options)
            .await
            .map_err(|error| format!("connect pairing code: {error}"))
    }

    /// Also try the peer's explicit transport identity. Device-invite QR codes
    /// currently carry the account key, which is the transport key for the
    /// account's first device; code rendezvous remains active as the fallback
    /// for linked devices with independent transport keys.
    pub async fn connect_peer(&self, public_key: [u8; 32]) -> Result<(), String> {
        self.handle
            .join_peer(public_key)
            .await
            .map_err(|error| format!("connect peer: {error}"))
    }

    pub async fn connect_peer_at(
        &self,
        public_key: [u8; 32],
        endpoints: &[String],
    ) -> Result<(), String> {
        if endpoints.is_empty() {
            return Err("no invite endpoints were provided".into());
        }
        if endpoints.len() > MAX_DIRECT_ENDPOINTS {
            return Err("too many invite endpoints were provided".into());
        }
        let mut addresses = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let address = endpoint
                .parse::<std::net::SocketAddr>()
                .map_err(|error| format!("invalid invite endpoint {endpoint:?}: {error}"))?;
            addresses.push(peeroxide::Ipv4Peer {
                host: address.ip().to_string(),
                port: address.port(),
            });
        }
        self.handle
            .join_peer_at(public_key, addresses)
            .await
            .map_err(|error| format!("connect peer at invite endpoint: {error}"))
    }

    #[cfg(all(feature = "lan-discovery", any(target_os = "linux", target_os = "android")))]
    pub(crate) async fn lan_listener(&self) -> Result<std::net::SocketAddrV4, String> {
        let socket = self.handle.dht().listen_socket().await.map_err(|_| "LAN listener unavailable")?
            .ok_or("LAN listener unavailable")?;
        match socket.local_addr().await.map_err(|_| "LAN listener address unavailable")? {
            std::net::SocketAddr::V4(address) if address.port() != 0 => Ok(address),
            _ => Err("LAN listener is not bound to an IPv4 port".into()),
        }
    }

    #[cfg(any(feature = "gallery-owner-review", all(feature = "lan-discovery", any(target_os = "linux", target_os = "android"))))]
    pub(crate) fn sign_device_message(&self, message: &[u8]) -> [u8; 64] {
        use ed25519_dalek::{Signer, SigningKey};
        let owned = self.handle.key_pair();
        let seed: [u8; 32] = owned.secret_key[..32].try_into().expect("fixed owned transport seed");
        SigningKey::from_bytes(&seed).sign(message).to_bytes()
    }

    #[cfg(all(feature = "lan-discovery", any(target_os = "linux", target_os = "android")))]
    pub(crate) async fn update_lan_hint(&self, peer: [u8; 32], revision: [u8;24],
        expires: std::time::Instant, endpoints: Vec<std::net::SocketAddrV4>, notice: u64) -> Result<(), peeroxide::SwarmError> {
        self.handle.update_local_peer_hint_at(peer, revision, expires, endpoints, notice).await
    }

    #[cfg(all(feature = "lan-discovery", any(target_os = "linux", target_os = "android")))]
    pub(crate) fn lan_network_notice(&self) -> u64 {
        self.handle.dht().current_network_notification()
    }

    #[cfg(all(feature = "lan-discovery", any(target_os = "linux", target_os = "android")))]
    pub(crate) async fn remove_lan_hint(&self, peer: [u8;32], revision: [u8;24]) -> Result<(), peeroxide::SwarmError> {
        self.handle.remove_local_peer_hint(peer, revision).await
    }

    pub async fn local_endpoints(&self) -> Vec<String> {
        let Ok(port) = self.handle.dht().local_port().await else {
            return Vec::new();
        };
        self.handle
            .dht()
            .noise_addresses4(port)
            .await
            .into_iter()
            .filter_map(|address| {
                address
                    .host
                    .parse::<std::net::IpAddr>()
                    .ok()
                    .map(|host| std::net::SocketAddr::new(host, address.port).to_string())
            })
            .take(MAX_DIRECT_ENDPOINTS)
            .collect()
    }

    pub async fn send(&self, peer: [u8; 32], bytes: Vec<u8>) -> Result<(), String> {
        self.send_shared(peer, Arc::from(bytes)).await
    }

    pub(crate) async fn send_shared(&self, peer: [u8; 32], bytes: Arc<[u8]>) -> Result<(), String> {
        self.send_shared_inner(peer, None, bytes).await
    }

    pub(crate) async fn send_shared_on_generation(
        &self,
        peer: [u8; 32],
        generation: u64,
        bytes: Arc<[u8]>,
    ) -> Result<(), String> {
        self.send_shared_inner(peer, Some(generation), bytes).await
    }

    pub(crate) async fn send_shared_observing_close(
        &self,
        peer: [u8; 32],
        expected_generation: Option<u64>,
        bytes: Arc<[u8]>,
    ) -> Result<PeerConnectionClose, String> {
        let pending = self
            .reserve_shared(peer, expected_generation, bytes)
            .await?
            .commit_inner(true, None)?;
        let generation = pending.generation;
        let closed = pending
            .wait_inner()
            .await?
            .ok_or_else(|| "peer close observation was unavailable".to_string())?;
        Ok(PeerConnectionClose { generation, closed })
    }

    pub(crate) fn generation_is_current_or_absent(&self, peer: &[u8; 32], generation: u64) -> bool {
        self.connections.lock().is_ok_and(|connections| {
            connections
                .get(peer)
                .is_none_or(|entry| entry.generation == generation)
        })
    }

    async fn send_shared_inner(
        &self,
        peer: [u8; 32],
        expected_generation: Option<u64>,
        bytes: Arc<[u8]>,
    ) -> Result<(), String> {
        self.reserve_shared(peer, expected_generation, bytes)
            .await?
            .commit()?
            .wait()
            .await
    }

    pub(crate) async fn reserve_shared(
        &self,
        peer: [u8; 32],
        expected_generation: Option<u64>,
        bytes: Arc<[u8]>,
    ) -> Result<ReservedPeerFrame, String> {
        validate_frame_size(bytes.len())?;
        // Capture the sender before waiting for the shared byte budget. A send
        // admitted for one connection must never migrate to its replacement.
        let (generation, sender) = self
            .connections
            .lock()
            .map_err(|_| "peer connection registry is unavailable".to_string())?
            .get(&peer)
            .filter(|entry| {
                entry.is_open()
                    && expected_generation.is_none_or(|expected| entry.generation == expected)
            })
            .map(|entry| (entry.generation, entry.sender.clone()))
            .ok_or_else(|| "peer connection was closed or replaced".to_string())?;
        let byte_permits = u32::try_from(bytes.len().max(1))
            .map_err(|_| "peer frame exceeds queue byte budget".to_string())?;
        // The byte budget is shared across peers. Retirement of this writer
        // must wake its blocked sends even when other peers hold all capacity.
        let byte_permit = tokio::select! {
            biased;
            _ = sender.closed() => return Err("peer connection closed".into()),
            result = tokio::time::timeout(
                PEER_SEND_TIMEOUT,
                self.outgoing_bytes.clone().acquire_many_owned(byte_permits),
            ) => result
                .map_err(|_| "peer send byte budget timed out".to_string())?
                .map_err(|_| "peer send byte budget is unavailable".to_string())?,
        };
        if !self.is_current_generation(&peer, generation) {
            return Err("peer connection was closed or replaced".into());
        }
        let queue_permit =
            match tokio::time::timeout(PEER_SEND_TIMEOUT, sender.reserve_owned()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err("peer connection closed".into()),
                Err(_) => {
                    self.disconnect_generation(peer, generation);
                    return Err("peer send queue timed out".into());
                }
            };
        Ok(ReservedPeerFrame {
            connections: self.connections.clone(),
            peer,
            generation,
            bytes,
            byte_permit,
            queue_permit,
        })
    }

    pub(crate) fn disconnect_generation(&self, peer: [u8; 32], generation: u64) -> bool {
        request_connection_stop(&self.connections, peer, Some(generation))
    }

    /// Stops admitting traffic and closes the encrypted stream. The consumer
    /// receives Disconnected unless a newer connection has already replaced it.
    pub fn disconnect(&self, peer: [u8; 32]) -> bool {
        request_connection_stop(&self.connections, peer, None)
    }

    pub async fn receive(&self) -> Option<NetworkEvent> {
        self.receive_admitted().await.map(|incoming| incoming.event)
    }

    pub(crate) async fn receive_admitted(&self) -> Option<AdmittedNetworkEvent> {
        self.incoming.lock().await.recv().await
    }
}

impl Drop for Swarm {
    fn drop(&mut self) {
        close_all_connection_admission(&self.connections);
        self.connection_task.abort();
        self.swarm_task.abort();
    }
}

/// Starts one device on the account rendezvous key.
pub async fn start(keypair: peeroxide::KeyPair) -> Result<Arc<Swarm>, String> {
    let account_public_key = keypair.public_key;
    start_for_account(keypair, account_public_key).await
}

/// Starts a device-specific transport identity on an account's rendezvous key.
pub async fn start_for_account(
    keypair: peeroxide::KeyPair,
    account_public_key: [u8; 32],
) -> Result<Arc<Swarm>, String> {
    let mut config = SwarmConfig::with_public_bootstrap();
    config.key_pair = Some(keypair);
    start_with_config(config, account_public_key).await
}

// Own the spawned actor before the first fallible/cancellable startup await.
// A raw JoinHandle would detach on cancellation before Swarm exists.
struct SwarmStartupTask(Option<tokio::task::JoinHandle<()>>);

impl SwarmStartupTask {
    fn into_inner(mut self) -> tokio::task::JoinHandle<()> {
        self.0.take().expect("startup task is present")
    }
}

impl Drop for SwarmStartupTask {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
pub(crate) async fn start_owned_loopback_for_test(
    config: SwarmConfig,
    account_public_key: [u8; 32],
) -> Result<(Arc<Swarm>, u16), String> {
    let swarm = start_with_config(config, account_public_key).await?;
    let port = swarm
        .handle
        .dht()
        .local_port()
        .await
        .map_err(|error| error.to_string())?;
    Ok((swarm, port))
}

async fn start_with_config(
    config: SwarmConfig,
    account_public_key: [u8; 32],
) -> Result<Arc<Swarm>, String> {
    #[cfg(all(windows, feature = "linux-vpn"))]
    let windows_bootstrap = if config.dht_instance.is_none() {
        config.dht.dht.bootstrap.clone()
    } else {
        Vec::new()
    };
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    let underlay_runtime = Arc::new(match config.dht_instance.as_ref() {
        Some(dht) => dht.shared_runtime(),
        None => libudx::UdxRuntime::new().map_err(|error| format!("transport runtime: {error}"))?,
    });
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    let runtime = libudx::UdxRuntime::shared(underlay_runtime.handle());
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    let (swarm_task, handle, mut connection_rx) = peeroxide::spawn_with_runtime(config, runtime)
        .await
        .map_err(|error| format!("swarm spawn: {error}"))?;
    #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
    let (swarm_task, handle, mut connection_rx) = peeroxide::spawn(config)
        .await
        .map_err(|error| format!("swarm spawn: {error}"))?;
    let swarm_task = SwarmStartupTask(Some(swarm_task));

    let local_public_key = handle.key_pair().public_key;

    // Device invites carry direct endpoint hints for same-LAN pairing. Make
    // this transport identity resolvable through HyperDHT's explicit-peer
    // path as well as through account and pairing-code rendezvous topics.
    if let Err(error) = handle.listen().await {
        return Err(format!("listen for explicit peers: {error}"));
    }

    let mut options = JoinOpts::default();
    options.server = true;
    // Discover devices that are already online when this device starts. A
    // retained device may have exhausted its retries while we were offline;
    // announcing alone would leave reconnection waiting for its next lookup.
    options.client = true;
    if let Err(error) = handle
        .join(account_discovery_key(&account_public_key), options)
        .await
    {
        return Err(format!("join account discovery: {error}"));
    }

    let connections = Arc::new(Mutex::new(ConnectionTable::default()));
    let connection_registry = connections.clone();
    let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_QUEUE);
    let incoming = IncomingEvents {
        sender: incoming_tx,
        budget: Arc::new(IncomingBudget::new()),
        bytes: Arc::new(Semaphore::new(NETWORK_INCOMING_QUEUE_BYTES)),
    };
    let outgoing_bytes = Arc::new(Semaphore::new(NETWORK_OUTGOING_QUEUE_BYTES));
    #[cfg(test)]
    let connection_child_join_errors = Arc::new(Mutex::new(Vec::new()));
    #[cfg(test)]
    let child_join_errors = connection_child_join_errors.clone();
    let connection_task = tokio::spawn(async move {
        // Dropping the accept task also aborts its connection tasks. Never
        // detach streams that can outlive the owning account's Swarm.
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                connection = connection_rx.recv() => {
                    let Some(connection) = connection else { break };
                    spawn_connection(
                        connection, connection_registry.clone(),
                        incoming.clone(), &mut tasks,
                    );
                }
                result = tasks.join_next(), if !tasks.is_empty() => {
                    #[cfg(test)]
                    if let Some(Err(error)) = result {
                        child_join_errors.lock().unwrap_or_else(|error| error.into_inner()).push(error.to_string());
                    }
                    #[cfg(not(test))]
                    let _ = result;
                }
            }
        }
        #[cfg(test)]
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                child_join_errors
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(error.to_string());
            }
        }
    });

    Ok(Arc::new(Swarm {
        #[cfg(all(windows, feature = "linux-vpn"))]
        windows_bootstrap,
        local_public_key,
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        underlay_runtime,
        handle,
        connections,
        incoming: AsyncMutex::new(incoming_rx),
        swarm_task: swarm_task.into_inner(),
        connection_task,
        outgoing_bytes,
        #[cfg(test)]
        orderly_test_shutdown: AsyncMutex::new(OrderlyTestShutdown::default()),
        #[cfg(test)]
        connection_child_join_errors,
    }))
}

fn request_connection_stop(
    connections: &ConnectionRegistry,
    peer: [u8; 32],
    generation: Option<u64>,
) -> bool {
    let Ok(mut registry) = connections.lock() else {
        return false;
    };
    let Some(entry) = registry
        .get_mut(&peer)
        .filter(|entry| generation.is_none_or(|generation| entry.generation == generation))
    else {
        return false;
    };
    #[cfg(any(test, all(windows, feature = "linux-vpn")))]
    entry.liveness.retire_udp();
    let Some(stop) = entry.stop.take() else {
        return false;
    };
    let liveness = entry.liveness.clone();
    drop(registry);
    liveness.close();
    let _ = stop.send(());
    true
}

fn register_connection(
    connections: &ConnectionRegistry,
    peer: [u8; 32],
    mut entry: ConnectionEntry,
) -> bool {
    let Ok(mut registry) = connections.lock() else {
        return false;
    };
    if registry.admission_closed
        || (!registry.contains_key(&peer) && registry.len() >= MAX_TRANSPORT_CONNECTIONS)
    {
        return false;
    }
    // A replacement is not consumer-visible until Connected is actually queued.
    entry.last_connected_generation = registry
        .get(&peer)
        .and_then(|previous| previous.last_connected_generation);
    #[cfg(any(test, all(windows, feature = "linux-vpn")))]
    if let Some(previous) = registry.get(&peer) {
        previous.liveness.retire_udp();
    }
    let replaced = registry.insert(peer, entry);
    drop(registry);
    if let Some(previous) = replaced {
        previous.liveness.close();
    }
    true
}

fn publish_connected(
    connections: &ConnectionRegistry,
    peer: [u8; 32],
    generation: u64,
    (connected_permit, admission): (mpsc::Permit<'_, AdmittedNetworkEvent>, IncomingPermit),
) -> bool {
    connections.lock().is_ok_and(|mut registry| {
        if let Some(entry) = registry
            .get_mut(&peer)
            .filter(|entry| entry.generation == generation && entry.is_open())
        {
            entry.last_connected_generation = Some(generation);
            connected_permit.send(AdmittedNetworkEvent {
                event: NetworkEvent::Connected { peer, generation },
                admission,
            });
            true
        } else {
            false
        }
    })
}

fn spawn_connection(
    connection: SwarmConnection,
    connections: ConnectionRegistry,
    incoming: IncomingEvents,
    tasks: &mut tokio::task::JoinSet<()>,
) {
    let peer = *connection.remote_public_key();
    let Some(budget) = incoming.budget.peer(peer) else {
        return;
    };
    let incoming = IncomingPeer {
        events: incoming,
        budget,
    };
    let (outgoing_tx, outgoing_rx) = mpsc::channel(CONNECTION_QUEUE);
    let (stop_tx, stop_rx) = oneshot::channel();
    let (generation_lifetime, superseded) = oneshot::channel();
    let Some(generation) = allocate_connection_generation(&NEXT_CONNECTION_GENERATION) else {
        return;
    };
    let liveness = Arc::new(GenerationClosure::default());
    let control = connection.peer.transport_control();
    let relay = connection.peer.relay_handle();
    let candidate_observation = connection.peer.route_observation_handle();
    let lan_path = connection.peer.negotiable_lan_rearm();
    let socket_lan_path = lan_path.clone();
    let socket_control = control.clone();
    let socket_relay = relay.clone();
    let mut observation = ConnectionObserver::new_with_provenance(move || {
        if control.is_closed() {
            return None;
        }
        // A retained relay task may be standby. During the native install/publication
        // interval neither path has current evidence; leave its classification unknown.
        let sample = || {
            let route = control.route_snapshot();
            let relay_live = relay.as_ref().is_some_and(|r| r.is_active());
            let relayed = match (&lan_path, &route) {
                (Some(lan), Some(active)) if relay_live => {
                    if lan.current_relay_path(active) {
                        Some(true)
                    } else if lan.is_on_promoted_route() {
                        Some(false)
                    } else {
                        None
                    }
                }
                _ => Some(relay_live),
            };
            (relayed, route)
        };
        let (relayed_before, route_before) = sample();
        let candidate =
            candidate_observation
                .snapshot()
                .map(|selected| LocalCandidateObservation {
                    endpoint: selected.endpoint(),
                    local_address: selected.local_address(),
                    netmask: selected.netmask(),
                    prefix_len: selected.prefix_len(),
                    interface_index: selected.interface_index(),
                    revision: selected.revision(),
                });
        let (relayed_after, route_after) = sample();
        let same_stream_route = route_before
            .as_ref()
            .zip(route_after.as_ref())
            .is_some_and(|(before, after)| before.same_route(after));
        let projected = project_route_observation(
            relayed_before.unwrap_or(false),
            relayed_after.unwrap_or(false),
            same_stream_route && relayed_before.is_some() && relayed_after.is_some(),
            route_after.map(|after| (after.remote_addr(), after.revision())),
            candidate,
        );
        (!control.is_closed()).then_some(projected)
    });
    let sample_socket = move || {
        if socket_relay.as_ref().is_some_and(|relay| relay.is_active())
            && !socket_lan_path
                .as_ref()
                .is_some_and(|lan| lan.is_on_promoted_route())
        {
            return None;
        }
        let before = socket_control.route_snapshot()?;
        let socket = socket_control.socket_for_route(&before)?;
        let local = socket.address().ok()??;
        let after = socket_control.route_snapshot()?;
        let current_socket = socket_control.socket_for_route(&after)?;
        (before.same_route(&after)
            && socket.is_same_socket(&current_socket)
            && current_socket.address().ok().flatten() == Some(local)
            && (!socket_relay.as_ref().is_some_and(|relay| relay.is_active())
                || socket_lan_path
                    .as_ref()
                    .is_some_and(|lan| lan.is_on_promoted_route()))
            && !socket_control.is_closed())
        .then(|| {
            let observed = TransportSocketObservation {
                local_addr: local,
                remote_addr: after.remote_addr(),
                revision: after.revision(),
            };
            (current_socket, after, observed)
        })
    };
    #[cfg(all(windows, feature = "linux-vpn"))]
    let sample_socket = {
        let sample = Arc::new(sample_socket);
        observation.original_control = Some(connection.peer.transport_control());
        observation.original_socket = Some(sample.clone());
        move || sample()
    };
    observation =
        observation.with_transport_socket(move || sample_socket().map(|(_, _, fact)| fact));
    let lane = connection
        .peer
        .negotiable_lan_rearm()
        .map(late_lan::Session::new);
    let lane_guard = lane.as_ref().and_then(|session| {
        let session = session.clone();
        liveness.watch(move || session.close()).ok()
    });
    observation.late_lan = lane.clone().filter(|_| lane_guard.is_some());
    let counters = observation.counters.clone();
    if !register_connection(
        &connections,
        peer,
        ConnectionEntry {
            generation,
            liveness: liveness.clone(),
            sender: outgoing_tx,
            stop: Some(stop_tx),
            _generation_lifetime: generation_lifetime,
            last_connected_generation: None,
            observation: Some(observation),
        },
    ) {
        return;
    }
    let task_lifetime = ConnectionTaskClose(liveness);
    tasks.spawn(async move {
        let task_lifetime = task_lifetime;
        // Pass the whole connection, not just its stream, so the socket,
        // relay lease and private runtime owner live until both halves stop.
        let _lane_guard = lane_guard;
        let expire = async {
            if let Some(lane) = &lane {
                lane.expire().await;
            }
            std::future::pending::<()>().await;
        };
        let transport = drive_connection(
            connection,
            &connections,
            &incoming,
            outgoing_rx,
            stop_rx,
            generation,
            counters,
        );
        tokio::select! { _ = transport => {}, _ = expire => {} }
        // Close before finish_connection can wait for event capacity.
        task_lifetime.0.close();
        finish_connection(&connections, &incoming, peer, generation, superseded).await;
    });
}

async fn drive_connection(
    connection: SwarmConnection,
    connections: &ConnectionRegistry,
    incoming: &IncomingPeer,
    mut outgoing: mpsc::Receiver<OutgoingFrame>,
    mut stop: oneshot::Receiver<()>,
    generation: u64,
    counters: Arc<FrameCounters>,
) {
    let peer = *connection.remote_public_key();
    let control = connection.peer.transport_control();
    let (connected_permit, admission) = tokio::select! {
        result = incoming.reserve(0) => match result {
            Some(permit) => permit,
            None => return,
        },
        _ = &mut stop => return,
        _ = control.closed() => return,
    };
    let connected = publish_connected(connections, peer, generation, (connected_permit, admission));
    if !connected {
        return;
    }

    let (mut reader, mut writer) = connection.peer.stream.into_split();
    let read = async {
        while let Ok(Some(bytes)) = reader.read().await {
            if validate_frame_size(bytes.len()).is_err() {
                break;
            }
            counters.received(bytes.len());
            let Ok(byte_permits) = u32::try_from(bytes.len().max(1)) else {
                break;
            };
            let Ok(admission) = incoming
                .events
                .budget
                .reserve(incoming.budget.clone(), bytes.len())
                .await
            else {
                break;
            };
            let Ok(byte_permit) = incoming
                .events
                .bytes
                .clone()
                .acquire_many_owned(byte_permits)
                .await
            else {
                break;
            };
            let Ok(permit) = incoming.events.sender.reserve().await else {
                break;
            };
            let current = connections.lock().is_ok_and(|registry| {
                if registry
                    .get(&peer)
                    .is_some_and(|entry| entry.generation == generation && entry.is_open())
                {
                    permit.send(AdmittedNetworkEvent {
                        event: NetworkEvent::Frame {
                            peer,
                            generation,
                            bytes,
                            _byte_permit: byte_permit,
                        },
                        admission,
                    });
                    true
                } else {
                    false
                }
            });
            if !current {
                break;
            }
        }
    };
    let write = async {
        while let Some(OutgoingFrame {
            bytes,
            _byte_permit,
            observe_close,
            ack,
        }) = outgoing.recv().await
        {
            if !connection_generation_is_current(connections, &peer, generation) {
                let _ = ack.send(Err("peer connection was closed or replaced".into()));
                break;
            }
            let result = match tokio::time::timeout(PEER_SEND_TIMEOUT, writer.write(&bytes)).await {
                Ok(Ok(())) => {
                    counters.sent(bytes.len());
                    Ok(())
                }
                Ok(Err(error)) => Err(format!("peer stream write failed: {error}")),
                Err(_) => Err("peer stream write timed out".into()),
            };
            let failed = result.is_err();
            let result = result.map(|()| {
                observe_close.then(|| {
                    let control = control.clone();
                    Box::pin(async move { control.closed().await }) as PeerCloseFuture
                })
            });
            let _ = ack.send(result);
            if failed {
                break;
            }
        }
    };
    // Race whole I/O loops, not individual framed reads against each write.
    // Partial reads survive outbound traffic; backpressured writes do not
    // prevent reads. Cancellation is terminal: neither half is reused.
    tokio::select! {
        _ = read => {},
        _ = write => {},
        _ = &mut stop => {},
        _ = incoming.events.sender.closed() => {},
        // Suspension/outage can close UDX while a completed frame waits for
        // application queue capacity. That wait must not keep admission open.
        _ = control.closed() => {},
    }
    control.destroy();
}

async fn finish_connection(
    connections: &ConnectionRegistry,
    incoming: &IncomingPeer,
    peer: [u8; 32],
    generation: u64,
    mut superseded: oneshot::Receiver<()>,
) {
    // Only the current owner can retire the last consumer-visible generation.
    let disconnected_generation = {
        let Ok(mut registry) = connections.lock() else {
            return;
        };
        let Some(entry) = registry
            .get(&peer)
            .filter(|entry| entry.generation == generation)
        else {
            return;
        };
        match entry.last_connected_generation {
            Some(announced) => announced,
            None => {
                // No Connected was ever queued, so no event capacity is needed.
                entry.liveness.retire_udp();
                let retired = registry.remove(&peer);
                drop(registry);
                if let Some(retired) = retired {
                    retired.liveness.close();
                }
                return;
            }
        }
    };
    // EOF/errors close admission before waiting for a slow event consumer.
    request_connection_stop(connections, peer, Some(generation));
    let permit = tokio::select! {
        biased;
        _ = &mut superseded => return,
        permit = incoming.reserve(0) => permit,
    };
    if let Ok(mut registry) = connections.lock()
        && registry
            .get(&peer)
            .is_some_and(|entry| entry.generation == generation)
    {
        registry.remove(&peer);
        // Removal and publication share the registry lock, so a new
        // Connected event can never precede the last announced Disconnected.
        if let Some((permit, admission)) = permit {
            permit.send(AdmittedNetworkEvent {
                event: NetworkEvent::Disconnected {
                    peer,
                    generation: disconnected_generation,
                },
                admission,
            });
        }
    }
}

fn validate_frame_size(len: usize) -> Result<(), String> {
    if len > MAX_PEER_FRAME_SIZE {
        Err("peer frame exceeds maximum size".into())
    } else {
        Ok(())
    }
}

fn account_discovery_key(public_key: &[u8; 32]) -> [u8; 32] {
    discovery_key(public_key)
}

fn pairing_discovery_key(code: &str) -> [u8; 32] {
    let mut hash = Blake2b512::new();
    hash.update(b"centeral device pairing rendezvous");
    hash.update(code.trim().to_ascii_uppercase().as_bytes());
    let mut key = [0_u8; 32];
    key.copy_from_slice(&hash.finalize()[..32]);
    discovery_key(&key)
}

#[cfg(test)]
#[path = "centeral_generation_tests.rs"]
mod owned_recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incoming_peer_quotas_preserve_headroom_across_generations_and_cancellation() {
        async fn reserve(
            budget: &IncomingBudget,
            peer: Arc<PeerIncomingBudget>,
            bytes: usize,
        ) -> IncomingPermit {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                budget.reserve(peer, bytes),
            )
            .await
            .expect("incoming admission did not complete")
            .unwrap()
        }
        let budget = IncomingBudget::new();
        let peer = [91; 32];
        let quota = budget.peer(peer).unwrap();
        // Maximum legal wire bytes fit without borrowing another peer's share.
        // Slot accounting is separate; there is no extra byte-charge overhead.
        let first = reserve(&budget, quota.clone(), MAX_PEER_FRAME_SIZE).await;
        assert_eq!(
            quota.bytes.available_permits(),
            PEER_INCOMING_BYTES - MAX_PEER_FRAME_SIZE
        );
        let old = Arc::downgrade(&quota);
        drop(quota);
        let replacement = budget.peer(peer).unwrap();
        assert!(Arc::ptr_eq(&old.upgrade().unwrap(), &replacement));
        let before = budget.available_slots();
        let mut blocked = Box::pin(budget.reserve(replacement.clone(), PEER_INCOMING_BYTES));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(blocked.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(
            budget.available_slots(),
            before,
            "peer waiter hoarded a shared slot"
        );
        let other = budget.peer([92; 32]).unwrap();
        let other_frame = reserve(&budget, other, MAX_PEER_FRAME_SIZE).await;
        drop(blocked);
        assert_eq!(
            replacement.slots.available_permits(),
            PEER_INCOMING_SLOTS - 1
        );
        drop(first);
        drop(other_frame);
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);
        drop(replacement);
        assert!(old.upgrade().is_none());

        // Zero-byte lifecycle events also consume both slot budgets. An
        // unscheduled peer cannot consume all shared slots through controls.
        let quota = budget.peer(peer).unwrap();
        let mut controls = Vec::new();
        for _ in 0..PEER_INCOMING_SLOTS {
            controls.push(reserve(&budget, quota.clone(), 0).await);
        }
        let mut blocked = Box::pin(budget.reserve(quota, 0));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(blocked.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(
            budget.available_slots(),
            INCOMING_QUEUE - PEER_INCOMING_SLOTS
        );
        drop(blocked);
        drop(controls);
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);
        // A bounded weak cache must eventually reclaim expired peer entries.
        {
            let mut peers = budget.peers.lock().unwrap();
            peers.clear();
            for index in 0..MAX_TRANSPORT_CONNECTIONS {
                let mut peer = [0; 32];
                peer[..8].copy_from_slice(&(index as u64).to_le_bytes());
                peers.insert(peer, std::sync::Weak::new());
            }
        }
        let fresh = budget.peer([93; 32]).unwrap();
        assert_eq!(budget.peers.lock().unwrap().len(), 1);
        assert_eq!(fresh.bytes.available_permits(), PEER_INCOMING_BYTES);
    }

    #[tokio::test]
    async fn cancelled_startup_drops_and_aborts_owned_swarm_task() {
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        let startup = async move {
            let _owner = SwarmStartupTask(Some(task));
            std::future::pending::<()>().await;
        };
        let mut startup = Box::pin(startup);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(startup.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(startup);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled startup must not detach its actor");
    }

    #[tokio::test]
    async fn completed_startup_transfers_its_swarm_task_without_aborting() {
        let (release, released) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = released.await;
        });
        let task = SwarmStartupTask(Some(task)).into_inner();
        assert!(!task.is_finished());
        release.send(()).unwrap();
        task.await
            .expect("ownership transfer must not cancel the actor");
    }

    #[test]
    fn peer_frame_size_limit_applies_before_transport_queueing() {
        assert!(validate_frame_size(MAX_PEER_FRAME_SIZE).is_ok());
        assert!(validate_frame_size(MAX_PEER_FRAME_SIZE + 1).is_err());
        assert!(validate_frame_size(centeral_core::protocol::MAX_FRAME_SIZE).is_err());
    }

    #[tokio::test]
    async fn replaced_connection_generation_is_not_current() {
        use std::future::Future;

        let peer = [7_u8; 32];
        let (sender, _receiver) = mpsc::channel(1);
        let (stop, _closed) = oneshot::channel();
        let (generation_lifetime, superseded) = oneshot::channel();
        let observation = ConnectionObserver::new_with_provenance(|| {
            Some(project_route_observation(
                false,
                false,
                true,
                Some(("127.0.0.1:1234".parse().unwrap(), 1)),
                None,
            ))
        });
        let observation = observation.with_transport_socket(|| {
            Some(TransportSocketObservation {
                local_addr: "127.0.0.1:4200".parse().unwrap(),
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                revision: 1,
            })
        });
        let old_counters = observation.counters.clone();
        old_counters.sent(71);
        old_counters.received(29);
        let connections = Arc::new(Mutex::new(ConnectionTable::from(HashMap::from([(
            peer,
            ConnectionEntry {
                generation: 2,
                last_connected_generation: Some(2),
                observation: Some(observation),
                sender,
                stop: Some(stop),
                liveness: Arc::new(GenerationClosure::default()),
                _generation_lifetime: generation_lifetime,
            },
        )]))));
        assert!(connection_generation_is_current(&connections, &peer, 2));
        assert!(!connection_generation_is_current(&connections, &peer, 1));
        let observed = connection_observations(&connections);
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].generation, 2);
        assert_eq!(observed[0].sent_frame_bytes, 71);
        assert!(observed[0].transport_socket.is_some());
        assert_eq!(observed[0].received_frame_bytes, 29);

        let budget = Arc::new(IncomingBudget::new());
        let (events, mut received) = mpsc::channel(1);
        let incoming = IncomingPeer {
            events: IncomingEvents {
                sender: events,
                budget: budget.clone(),
                bytes: Arc::new(Semaphore::new(NETWORK_INCOMING_QUEUE_BYTES)),
            },
            budget: budget.peer(peer).expect("peer budget"),
        };
        let held_slot = incoming
            .events
            .sender
            .clone()
            .reserve_owned()
            .await
            .unwrap();
        let mut finishing = Box::pin(finish_connection(
            &connections,
            &incoming,
            peer,
            2,
            superseded,
        ));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(finishing.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        assert!(!connection_generation_is_current(&connections, &peer, 2));
        assert!(connection_observations(&connections).is_empty());
        assert_eq!(
            incoming.budget.slots.available_permits(),
            PEER_INCOMING_SLOTS - 1
        );

        let (sender, _replacement_receiver) = mpsc::channel(1);
        let (stop, _replacement_closed) = oneshot::channel();
        let (generation_lifetime, superseded) = oneshot::channel();
        let observation = ConnectionObserver::new(|| {
            Some((
                NetworkRoute::Relayed,
                Some("127.0.0.1:5678".parse().unwrap()),
            ))
        });
        observation.counters.received(13);
        let replaced = connections.lock().unwrap().insert(
            peer,
            ConnectionEntry {
                generation: 3,
                last_connected_generation: Some(3),
                observation: Some(observation),
                sender,
                stop: Some(stop),
                liveness: Arc::new(GenerationClosure::default()),
                _generation_lifetime: generation_lifetime,
            },
        );
        drop(replaced);
        tokio::time::timeout(std::time::Duration::from_secs(1), finishing)
            .await
            .expect("superseded completion must not wait for queue capacity");
        assert!(received.try_recv().is_err());
        assert!(connection_generation_is_current(&connections, &peer, 3));
        // Completion of an old writer cannot credit a replacement generation.
        old_counters.sent(999);
        let observed = connection_observations(&connections);
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].generation, 3);
        assert_eq!(observed[0].route, NetworkRoute::Relayed);
        assert!(observed[0].transport_socket.is_none());
        assert_eq!(observed[0].sent_frame_bytes, 0);
        assert_eq!(observed[0].sent_frames, 0);
        assert_eq!(observed[0].received_frame_bytes, 13);
        assert_eq!(observed[0].received_frames, 1);
        assert_eq!(
            incoming.budget.slots.available_permits(),
            PEER_INCOMING_SLOTS
        );
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);

        // The current generation still waits for admission and publishes once.
        let mut finishing = Box::pin(finish_connection(
            &connections,
            &incoming,
            peer,
            3,
            superseded,
        ));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(finishing.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        assert!(!connection_generation_is_current(&connections, &peer, 3));
        assert!(connection_observations(&connections).is_empty());
        assert!(connections.lock().unwrap().contains_key(&peer));
        drop(held_slot);
        tokio::time::timeout(std::time::Duration::from_secs(1), finishing)
            .await
            .expect("current disconnect follows queue admission");
        let disconnected = received.try_recv().expect("current disconnect");
        assert!(matches!(
            &disconnected.event,
            NetworkEvent::Disconnected { peer: actual, generation: 3 } if *actual == peer
        ));
        assert!(!connections.lock().unwrap().contains_key(&peer));
        assert!(received.try_recv().is_err());
        drop(disconnected);
        assert_eq!(
            incoming.budget.slots.available_permits(),
            PEER_INCOMING_SLOTS
        );
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);
    }

    #[tokio::test]
    async fn unannounced_replacements_retire_the_last_connected_generation() {
        use std::future::Future;

        fn entry(
            generation: u64,
        ) -> (
            ConnectionEntry,
            mpsc::Receiver<OutgoingFrame>,
            oneshot::Receiver<()>,
            oneshot::Receiver<()>,
        ) {
            let (sender, outgoing) = mpsc::channel(1);
            let (stop, stopped) = oneshot::channel();
            let (generation_lifetime, superseded) = oneshot::channel();
            (
                ConnectionEntry {
                    generation,
                    sender,
                    stop: Some(stop),
                    liveness: Arc::new(GenerationClosure::default()),
                    _generation_lifetime: generation_lifetime,
                    last_connected_generation: None,
                    observation: None,
                },
                outgoing,
                stopped,
                superseded,
            )
        }

        let peer = [8_u8; 32];
        let connections = Arc::new(Mutex::new(ConnectionTable::default()));
        let budget = Arc::new(IncomingBudget::new());
        let (events, mut received) = mpsc::channel(1);
        let incoming = IncomingPeer {
            events: IncomingEvents {
                sender: events,
                budget: budget.clone(),
                bytes: Arc::new(Semaphore::new(NETWORK_INCOMING_QUEUE_BYTES)),
            },
            budget: budget.peer(peer).unwrap(),
        };

        let (first, _first_outgoing, _first_stopped, first_superseded) = entry(1);
        assert!(register_connection(&connections, peer, first));
        assert!(publish_connected(
            &connections,
            peer,
            1,
            incoming.reserve(0).await.unwrap(),
        ));
        let connected = received.recv().await.unwrap();
        assert!(matches!(
            &connected.event,
            NetworkEvent::Connected { generation: 1, .. }
        ));
        drop(connected);

        let occupied = incoming
            .events
            .sender
            .clone()
            .reserve_owned()
            .await
            .unwrap();
        let mut first_finish = Box::pin(finish_connection(
            &connections,
            &incoming,
            peer,
            1,
            first_superseded,
        ));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(first_finish.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let (second, _second_outgoing, _second_stopped, second_superseded) = entry(2);
        assert!(register_connection(&connections, peer, second));
        let (third, _third_outgoing, _third_stopped, third_superseded) = entry(3);
        assert!(register_connection(&connections, peer, third));
        assert_eq!(
            connections.lock().unwrap()[&peer].last_connected_generation,
            Some(1),
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), first_finish)
            .await
            .expect("superseded finisher must release its admission wait");
        finish_connection(&connections, &incoming, peer, 2, second_superseded).await;
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let mut third_finish = Box::pin(finish_connection(
            &connections,
            &incoming,
            peer,
            3,
            third_superseded,
        ));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(third_finish.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        drop(occupied);
        tokio::time::timeout(std::time::Duration::from_secs(1), third_finish)
            .await
            .expect("current unannounced replacement must retire the announced generation");
        let disconnected = received.recv().await.unwrap();
        assert!(matches!(
            &disconnected.event,
            NetworkEvent::Disconnected { generation: 1, .. }
        ));
        drop(disconnected);
        assert!(!connections.lock().unwrap().contains_key(&peer));
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);
        assert_eq!(
            incoming.budget.slots.available_permits(),
            PEER_INCOMING_SLOTS
        );

        // A chain that never queued Connected has no lifecycle event to retire.
        let (fourth, _fourth_outgoing, _fourth_stopped, fourth_superseded) = entry(4);
        assert!(register_connection(&connections, peer, fourth));
        let (fifth, _fifth_outgoing, _fifth_stopped, fifth_superseded) = entry(5);
        assert!(register_connection(&connections, peer, fifth));
        let occupied = incoming
            .events
            .sender
            .clone()
            .reserve_owned()
            .await
            .unwrap();
        finish_connection(&connections, &incoming, peer, 4, fourth_superseded).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            finish_connection(&connections, &incoming, peer, 5, fifth_superseded),
        )
        .await
        .expect("never-announced cleanup must not wait for event capacity");
        assert!(!connections.lock().unwrap().contains_key(&peer));
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop(occupied);
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);

        // Cancellation and newer Connected admission can make progress together.
        let (sixth, _sixth_outgoing, _sixth_stopped, sixth_superseded) = entry(6);
        assert!(register_connection(&connections, peer, sixth));
        assert!(publish_connected(
            &connections,
            peer,
            6,
            incoming.reserve(0).await.unwrap(),
        ));
        drop(received.recv().await.unwrap());
        let occupied = incoming
            .events
            .sender
            .clone()
            .reserve_owned()
            .await
            .unwrap();
        let mut sixth_finish = Box::pin(finish_connection(
            &connections,
            &incoming,
            peer,
            6,
            sixth_superseded,
        ));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(sixth_finish.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let (seventh, _seventh_outgoing, _seventh_stopped, seventh_superseded) = entry(7);
        assert!(register_connection(&connections, peer, seventh));
        drop(occupied);
        let ((), published) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(sixth_finish, async {
                publish_connected(&connections, peer, 7, incoming.reserve(0).await.unwrap())
            })
        })
        .await
        .expect("old cancellation and newer Connected must make progress");
        assert!(published);
        let connected = received.recv().await.unwrap();
        assert!(matches!(
            &connected.event,
            NetworkEvent::Connected { generation: 7, .. }
        ));
        drop(connected);
        assert!(connection_generation_is_current(&connections, &peer, 7));
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        finish_connection(&connections, &incoming, peer, 7, seventh_superseded).await;
        let disconnected = received.recv().await.unwrap();
        assert!(matches!(
            &disconnected.event,
            NetworkEvent::Disconnected { generation: 7, .. }
        ));
        drop(disconnected);
        assert!(!connections.lock().unwrap().contains_key(&peer));
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(budget.available_slots(), INCOMING_QUEUE);
        assert_eq!(
            incoming.budget.slots.available_permits(),
            PEER_INCOMING_SLOTS
        );
    }

    #[test]
    fn pairing_codes_are_case_and_whitespace_insensitive() {
        assert_eq!(
            pairing_discovery_key("cnt-abcd-1234"),
            pairing_discovery_key("  CNT-ABCD-1234  ")
        );
        assert_ne!(
            pairing_discovery_key("CNT-ABCD-1234"),
            pairing_discovery_key("CNT-ABCD-1235")
        );
    }

    #[test]
    fn account_rendezvous_is_stable_and_identity_specific() {
        assert_eq!(
            account_discovery_key(&[1; 32]),
            account_discovery_key(&[1; 32])
        );
        assert_ne!(
            account_discovery_key(&[1; 32]),
            account_discovery_key(&[2; 32])
        );
    }

    // Only the synthetic ignored test installs this subscriber. Format the dedicated
    // endpoint-free discovery events and whitelist message literals for dial stages.
    mod frame_probe {
        use super::*;
        use futures::FutureExt;
        use std::hash::BuildHasher;
        use std::panic::{AssertUnwindSafe, resume_unwind};
        use std::time::Duration;
        struct StageLog {
            started: std::time::Instant,
            a_prefix: String,
            b_prefix: String,
        }

        #[derive(Default)]
        struct Fields {
            stage: String,
            counts: String,
            peer_prefix: String,
        }

        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                match field.name() {
                    "pk" => self.peer_prefix = format!("{value:?}"),
                    "message" => {
                        let msg = format!("{value:?}");
                        if matches!(
                            msg.as_str(),
                            "announce complete"
                                | "discovered peer"
                                | "connecting to peer"
                                | "connect failed"
                                | "handshake complete, deciding direct route"
                        ) {
                            self.stage = msg;
                        }
                    }
                    "phase" => self.stage = format!("{value:?}"),
                    "local_prefix" | "topic_prefix" | "generation" | "refresh_ordinal"
                    | "raw_replies" | "eligible_nodes" | "accepted_nodes" | "response_errors"
                    | "transport_errors" | "usable_pages" | "advertised_peers"
                    | "server_announce" | "advertised_relays" | "relay_count" | "bootstrap_ok"
                    | "outcome" | "next_delay_ms" => {
                        let _ = write!(self.counts, " {}={value:?}", field.name());
                    }
                    _ => {}
                }
            }
        }

        // This callsite records %SwarmError::Dht, so the typed error is
        // already erased. Only these fixed categories may leave the visitor.
        struct DialError(&'static str);

        impl tracing::field::Visit for DialError {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() != "err" {
                    return;
                }
                let display = format!("{value:?}");
                let Some(inner) = display.strip_prefix("DHT error: ") else {
                    return;
                };
                self.0 = match inner {
                    "DHT error: request failed: timeout" => "dht_request_timeout",
                    "holepunch probe timed out" => "holepunch_probe_timeout",
                    "handshake failed: relay connect timeout" => "relay_connect_timeout",
                    "handshake failed: relay open/pair timeout" => "relay_pair_timeout",
                    "peer not found" => "peer_not_found",
                    "no relay nodes available" => "no_relay_nodes",
                    "holepunch failed"
                    | "holepunch aborted"
                    | "cannot holepunch to remote"
                    | "remote is not holepunching"
                    | "remote is not holepunchable"
                    | "both local and remote NATs are randomized" => "holepunch",
                    "firewall rejected" => "firewall_rejected",
                    "remote aborted handshake"
                    | "remote protocol version mismatch"
                    | "remote asked to try again later" => "remote_handshake",
                    _ if inner.starts_with("noise error: ")
                        || inner.starts_with("noise wrap error: ") =>
                    {
                        "noise"
                    }
                    _ if inner.starts_with("router error: ") => "router",
                    _ if inner.starts_with("handshake failed: ") => "handshake",
                    _ if inner.starts_with("relay error: ") => "relay",
                    _ if inner.starts_with("UDX error: ")
                        || inner.starts_with("stream establishment failed: ") =>
                    {
                        "transport"
                    }
                    _ if inner.starts_with("secret stream error: ") => "secret_stream",
                    _ if inner.starts_with("server error: ") => "server",
                    _ if inner.starts_with("DHT error: ") => "dht",
                    _ => "unclassified",
                };
            }
        }

        impl tracing::Subscriber for StageLog {
            fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
                m.is_event()
                    && *m.level() == tracing::Level::DEBUG
                    && matches!(
                        m.target(),
                        "centeral_owned_discovery_diag"
                            | "peeroxide::swarm"
                            | "peeroxide::peer_discovery"
                            | "peeroxide_dht::hyperdht"
                    )
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut fields = Fields::default();
                event.record(&mut fields);
                if !fields.stage.is_empty() {
                    let peer = if fields.peer_prefix.is_empty() {
                        "unspecified"
                    } else if fields.peer_prefix == self.a_prefix {
                        "A"
                    } else if fields.peer_prefix == self.b_prefix {
                        "B"
                    } else {
                        "other"
                    };
                    if fields.stage == "connect failed"
                        && event.metadata().target() == "peeroxide::swarm"
                    {
                        let mut error = DialError("unclassified");
                        event.record(&mut error);
                        fields.counts.push_str(" dial_error=");
                        fields.counts.push_str(error.0);
                    }
                    eprintln!(
                        "frame_probe ms={} stage={} peer_prefix_match={peer}{}",
                        self.started.elapsed().as_millis(),
                        fields.stage,
                        fields.counts
                    );
                }
            }
        }

        fn relay_label(
            key: &std::collections::hash_map::RandomState,
            relays: &[peeroxide::Ipv4Peer],
        ) -> u64 {
            let mut addresses: Vec<_> = relays.iter().map(|r| (&r.host, r.port)).collect();
            addresses.sort_unstable();
            addresses.dedup();
            key.hash_one(addresses)
        }

        async fn cleanup(mut swarm: Arc<Swarm>) -> Result<(), &'static str> {
            let drain = async {
                while swarm.receive().await.is_some() {}
                std::future::pending::<()>().await
            };
            tokio::select! {
                result = swarm.prepare_qualification_shutdown() => result.map_err(|_| "destroy failed")?,
                () = drain => unreachable!(),
            }
            Arc::get_mut(&mut swarm)
                .ok_or("swarm still shared")?
                .join_qualification_shutdown()
                .await
                .map_err(|_| "original task join failed")
        }

        async fn exchange(
            first: &Swarm,
            second: &Swarm,
            first_public: [u8; 32],
            second_public: [u8; 32],
            started: std::time::Instant,
        ) -> Result<(), &'static str> {
            second
                .connect_account(first_public)
                .await
                .map_err(|_| "join failed")?;
            tokio::time::timeout(Duration::from_secs(30), async {
                while let Some(event) = second.receive().await {
                    if matches!(event, NetworkEvent::Connected { peer, .. } if peer == first_public)
                    {
                        return Ok(());
                    }
                }
                Err("second event stream closed")
            })
            .await
            .map_err(|_| "Connected timeout")??;
            eprintln!(
                "frame_probe ms={} stage=expected_connected expected_retained={}",
                started.elapsed().as_millis(),
                second.connected_keys().contains(&first_public)
            );
            second
                .send(first_public, b"encrypted ping".to_vec())
                .await
                .map_err(|_| "send failed")?;
            tokio::time::timeout(Duration::from_secs(30), async {
                while let Some(event) = first.receive().await {
                    if let NetworkEvent::Frame { peer, bytes, .. } = event
                        && peer == second_public
                    {
                        return if bytes == b"encrypted ping" {
                            Ok(())
                        } else {
                            Err("payload mismatch")
                        };
                    }
                }
                Err("first event stream closed")
            })
            .await
            .map_err(|_| "frame timeout")?
        }

        async fn snapshot(
            side: &str,
            swarm: &Swarm,
            target: [u8; 32],
            labels: &std::collections::hash_map::RandomState,
        ) {
            let dht = swarm.handle.dht();
            let relays = dht.current_relay_addresses();
            eprintln!(
                "frame_probe side={side} current_self_relays={} label={:x}",
                relays.len(),
                relay_label(labels, &relays)
            );
            // This helper normalizes errors and prints counters and four-byte ID prefixes.
            eprintln!(
                "frame_probe side={side} {}",
                swarm.dht_state_for_test().await
            );
            let role = swarm.handle.status(account_discovery_key(&target)).await;
            match role {
                Ok(Some(r)) => eprintln!(
                    "frame_probe side={side} server={} client={} refreshed={}",
                    r.server, r.client, r.refreshed
                ),
                Ok(None) => eprintln!("frame_probe side={side} topic_absent"),
                Err(_) => eprintln!("frame_probe side={side} status_unavailable"),
            }
            match swarm.handle.peers().get(&target).await {
                Ok(Some(peer)) => eprintln!(
                    "frame_probe side={side} expected_cached=true queued={} connecting={} tried={} attempts={} cached_peer_relays={} label={:x}",
                    peer.queued,
                    peer.connecting,
                    peer.tried,
                    peer.attempts,
                    peer.relay_addresses.len(),
                    relay_label(labels, &peer.relay_addresses)
                ),
                Ok(None) => eprintln!("frame_probe side={side} expected_cached=false"),
                Err(_) => eprintln!("frame_probe side={side} peer_cache_unavailable"),
            }
        }

        pub(super) async fn run() {
            // Both actors run on this test's current-thread Tokio runtime.
            let labels = std::collections::hash_map::RandomState::new();
            let first_key = peeroxide::KeyPair::from_seed([41; 32]);
            let first_public = first_key.public_key;
            let second_key = peeroxide::KeyPair::from_seed([42; 32]);
            let second_public = second_key.public_key;
            let started = std::time::Instant::now();
            let _trace = tracing::subscriber::set_default(StageLog {
                started,
                a_prefix: hex::encode(&first_public[..4]),
                b_prefix: hex::encode(&second_public[..4]),
            });
            let first = start(first_key)
                .await
                .unwrap_or_else(|_| panic!("first startup failed"));
            // Ownership stays outside the unwind boundary, including during B startup.
            let mut second_owner = None;
            let exercise = AssertUnwindSafe(async {
                second_owner = Some(
                    start(second_key)
                        .await
                        .map_err(|_| "second startup failed")?,
                );
                let second = second_owner.as_ref().expect("second owner installed");
                eprintln!(
                    "frame_probe ms={} stage=both_started topic_A={:?} topic_B={:?}",
                    started.elapsed().as_millis(),
                    &account_discovery_key(&first_public)[..4],
                    &account_discovery_key(&second_public)[..4]
                );
                let outcome = exchange(&first, second, first_public, second_public, started).await;
                eprintln!(
                    "frame_probe ms={} original={outcome:?} expected_retained={}",
                    started.elapsed().as_millis(),
                    second.connected_keys().contains(&first_public)
                );
                snapshot("A", &first, second_public, &labels).await;
                snapshot("B", second, first_public, &labels).await;
                outcome
            })
            .catch_unwind()
            .await;
            let retire_second = async {
                match second_owner {
                    Some(swarm) => cleanup(swarm).await.map(Some),
                    None => Ok(None),
                }
            };
            let (a, b) = tokio::join!(
                AssertUnwindSafe(cleanup(first)).catch_unwind(),
                AssertUnwindSafe(retire_second).catch_unwind()
            );
            // Never print a panic payload. Preserve the original unwind after both cleanups.
            eprintln!(
                "frame_probe cleanup A={:?} B={:?}",
                a.as_ref().map_err(|_| "panic"),
                b.as_ref().map_err(|_| "panic")
            );
            let outcome = exercise.unwrap_or_else(|panic| resume_unwind(panic));
            let a = a.unwrap_or_else(|panic| resume_unwind(panic));
            let b = b.unwrap_or_else(|panic| resume_unwind(panic));
            assert!(
                outcome.is_ok() && a.is_ok() && b.is_ok(),
                "original={outcome:?} cleanup A={a:?} B={b:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn two_peeroxide_instances_exchange_encrypted_frames() {
        frame_probe::run().await;
    }

    #[tokio::test]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn explicit_lan_endpoint_connects_without_topic_discovery() {
        let first_key = peeroxide::KeyPair::from_seed([51; 32]);
        let first_public = first_key.public_key;
        let second_key = peeroxide::KeyPair::from_seed([52; 32]);
        let second_public = second_key.public_key;
        let first = start(first_key).await.unwrap();
        let second = start(second_key).await.unwrap();
        let endpoints = first
            .local_endpoints()
            .await
            .into_iter()
            .filter(|endpoint| endpoint.starts_with("192.168.1."))
            .collect::<Vec<_>>();
        assert!(!endpoints.is_empty());
        second
            .connect_peer_at(first_public, &endpoints)
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(NetworkEvent::Connected { peer, .. }) = second.receive().await
                    && peer == first_public
                {
                    break;
                }
            }
        })
        .await
        .expect("explicit endpoint did not connect");
        assert!(first.connected_keys().contains(&second_public));
    }
}

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod qualification_worker;

#[cfg(test)]
mod generation_liveness_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn entry(generation: u64) -> (ConnectionEntry, Arc<GenerationClosure>) {
        let (sender, _receiver) = mpsc::channel(1);
        let (stop, _stopped) = oneshot::channel();
        let (generation_lifetime, _superseded) = oneshot::channel();
        let liveness = Arc::new(GenerationClosure::default());
        (
            ConnectionEntry {
                generation,
                liveness: liveness.clone(),
                sender,
                stop: Some(stop),
                _generation_lifetime: generation_lifetime,
                last_connected_generation: None,
                observation: None,
            },
            liveness,
        )
    }

    fn count_guard(
        connections: &ConnectionRegistry,
        peer: [u8; 32],
        generation: u64,
        calls: &Arc<AtomicUsize>,
    ) -> ConnectionGenerationGuard {
        let calls = calls.clone();
        let registry = connections.clone();
        watch_connection_generation(connections, peer, generation, move || {
            // Inspection only: proves callbacks run outside the registry lock.
            assert!(registry.try_lock().is_ok());
            calls.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap()
    }

    #[test]
    fn stop_revokes_before_queued_disconnect_and_rejects_late_registration() {
        let peer = [1; 32];
        let (entry, _liveness) = entry(17);
        let connections = Arc::new(Mutex::new(ConnectionTable::from(HashMap::from([(
            peer, entry,
        )]))));
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = count_guard(&connections, peer, 17, &calls);
        assert!(watch_connection_generation(&connections, peer, 16, || {}).is_err());
        assert!(request_connection_stop(&connections, peer, Some(17)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // No Disconnected consumer or event queue is required for revocation.
        assert!(connections.lock().unwrap().contains_key(&peer));
        assert!(!connection_generation_is_current(&connections, &peer, 17));
        assert!(watch_connection_generation(&connections, peer, 17, || {}).is_err());
        drop(guard);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn replacement_and_stale_task_drop_revoke_only_original_session() {
        let peer = [2; 32];
        let (old, old_liveness) = entry(20);
        let connections = Arc::new(Mutex::new(ConnectionTable::from(HashMap::from([(
            peer, old,
        )]))));
        let old_calls = Arc::new(AtomicUsize::new(0));
        let old_guard = count_guard(&connections, peer, 20, &old_calls);
        let old_task = ConnectionTaskClose(old_liveness);
        let (new, _new_liveness) = entry(21);
        assert!(register_connection(&connections, peer, new));
        assert_eq!(old_calls.load(Ordering::SeqCst), 1);
        let new_calls = Arc::new(AtomicUsize::new(0));
        let new_guard = count_guard(&connections, peer, 21, &new_calls);
        drop(old_task);
        drop(old_guard);
        assert!(!request_connection_stop(&connections, peer, Some(20)));
        assert_eq!(new_calls.load(Ordering::SeqCst), 0);
        assert!(connection_generation_is_current(&connections, &peer, 21));
        drop(new_guard);
        assert_eq!(new_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn abort_before_first_child_poll_closes_admission_without_events() {
        let peer = [3; 32];
        let (entry, liveness) = entry(30);
        let connections = Arc::new(Mutex::new(ConnectionTable::from(HashMap::from([(
            peer, entry,
        )]))));
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = count_guard(&connections, peer, 30, &calls);
        let lifetime = ConnectionTaskClose(liveness);
        let task = tokio::spawn(async move {
            let _lifetime = lifetime;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!connection_generation_is_current(&connections, &peer, 30));
        assert!(watch_connection_generation(&connections, peer, 30, || {}).is_err());
        drop(guard);
    }

    #[test]
    fn subscriber_drop_revokes_once_without_stopping_other_subscribers() {
        let liveness = GenerationClosure::default();
        let first_calls = Arc::new(AtomicUsize::new(0));
        let first_count = first_calls.clone();
        let first = liveness
            .watch(move || {
                first_count.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        let second_calls = Arc::new(AtomicUsize::new(0));
        let second_count = second_calls.clone();
        let second = liveness
            .watch(move || {
                second_count.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        drop(first);
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);
        assert!(!liveness.closed.load(Ordering::Acquire));
        liveness.close();
        drop(second);
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn provider_shutdown_revokes_all_before_abort_and_denies_registration() {
        let connections = Arc::new(Mutex::new(ConnectionTable::default()));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut guards = Vec::new();
        for id in 1_u8..=3 {
            let (entry, _) = entry(u64::from(id));
            assert!(register_connection(&connections, [id; 32], entry));
            guards.push(count_guard(&connections, [id; 32], u64::from(id), &calls));
        }
        close_all_connection_admission(&connections);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let (late, _) = entry(99);
        assert!(!register_connection(&connections, [99; 32], late));
        for id in 1_u8..=3 {
            assert!(
                watch_connection_generation(&connections, [id; 32], u64::from(id), || {}).is_err()
            );
        }
        close_all_connection_admission(&connections);
        drop(guards);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn checked_generations_do_not_reuse_ids_or_wrap() {
        let counter = AtomicU64::new(1);
        let mut previous = allocate_connection_generation(&counter).unwrap();
        for _ in 0..100 {
            let current = allocate_connection_generation(&counter).unwrap();
            assert!(current > previous);
            previous = current;
        }
        let exhausted = AtomicU64::new(u64::MAX - 1);
        assert_eq!(
            allocate_connection_generation(&exhausted),
            Some(u64::MAX - 1)
        );
        assert_eq!(allocate_connection_generation(&exhausted), None);
        assert_eq!(allocate_connection_generation(&exhausted), None);
        assert_eq!(exhausted.load(Ordering::Relaxed), u64::MAX);
    }
}

#[cfg(test)]
mod orderly_test_shutdown_tests {
    use super::*;

    #[tokio::test]
    async fn ordinary_join_cache_retains_pending_handle_without_reawaiting_completed_task() {
        let mut first = tokio::spawn(async {});
        let (release, blocked) = oneshot::channel();
        let mut second = tokio::spawn(async {
            blocked.await.expect("owned join test release");
        });
        let mut first_result = None;
        let mut second_result = None;
        cache_owned_test_join(&mut first, &mut first_result).await;
        assert_eq!(first_result, Some(Ok(())));
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(1),
                cache_owned_test_join(&mut second, &mut second_result)
            )
            .await
            .is_err()
        );
        assert!(second_result.is_none());
        release.send(()).expect("pending original worker retained");
        // This would panic if the already completed original handle was polled
        // again instead of using its stored result.
        cache_owned_test_join(&mut first, &mut first_result).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            cache_owned_test_join(&mut second, &mut second_result),
        )
        .await
        .expect("normal original join");
        assert_eq!(first_result, Some(Ok(())));
        assert_eq!(second_result, Some(Ok(())));
    }

    #[tokio::test]
    async fn ordinary_join_cache_preserves_failure_instead_of_reporting_later_success() {
        let mut task = tokio::spawn(async {
            panic!("owned synthetic task failure");
        });
        let mut result = None;
        cache_owned_test_join(&mut task, &mut result).await;
        let original = result.clone();
        assert!(matches!(original, Some(Err(_))));
        cache_owned_test_join(&mut task, &mut result).await;
        assert_eq!(result, original);
    }
}
