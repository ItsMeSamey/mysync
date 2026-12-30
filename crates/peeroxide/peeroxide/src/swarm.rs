use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::{SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use rand::RngExt;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;

use std::sync::Arc;

use libudx::{RuntimeHandle, UdxRuntime, UdxSocket, UdxStreamControl};
use peeroxide_dht::crypto::hash;
use peeroxide_dht::hyperdht::{
    self, HyperDhtConfig, HyperDhtHandle, HyperDhtServerEngine, KeyPair, PeerConnection,
    ServerEvent, ServerRouteEvent,
};
use peeroxide_dht::hyperdht_messages::{
    ERROR_NONE, FIREWALL_OPEN, FIREWALL_RANDOM, FIREWALL_UNKNOWN, HandshakeMessage, HolepunchInfo,
    HolepunchMessage, NoisePayload, RelayThroughInfo, SecretStreamInfo, UdxInfo,
};
use peeroxide_dht::messages::Ipv4Peer;
use peeroxide_dht::secret_stream::SecretStreamKeepAlive;

use crate::connection_set::{ConnectionInfo, ConnectionSet};
use crate::error::SwarmError;
use crate::peer_discovery::{DiscoveryEvent, PeerDiscoveryConfig, run_discovery};
use crate::peer_info::{LocalPeerHint, PeerInfo, Priority};

const DEFAULT_MAX_PEERS: usize = 64;
const DEFAULT_MAX_PARALLEL: usize = 3;
const DEFAULT_MAX_CLIENT_CONNECTIONS: usize = usize::MAX;
const DEFAULT_MAX_SERVER_CONNECTIONS: usize = usize::MAX;
const MAX_DISCOVERY_EVENT_BACKLOG: usize = 512;
const MAX_CONNECTION_EVENT_BACKLOG: usize = 512;
const MAX_INFLIGHT_SERVER_ESTABLISHMENTS: usize = 256;
const MAX_CACHED_FIREWALL_BANS: usize = 4096;

/// Per-peer firewall callback, matching Hyperswarm's `firewall` option.
///
/// Return `true` to reject the peer. Outgoing checks receive `None` for the
/// handshake payload; incoming checks receive the decoded remote Noise payload.
pub type PeerFirewall =
    Arc<dyn Fn(&[u8; 32], Option<&NoisePayload>) -> bool + Send + Sync + 'static>;

/// Dynamic blind-relay selector matching Hyperswarm's function-valued
/// `relayThrough(force, swarm)` option. The DHT handle exposes the network
/// state relevant to relay policy without requiring a self-referential swarm
/// handle inside the actor.
pub type RelayThroughPolicy =
    Arc<dyn Fn(bool, &HyperDhtHandle) -> Option<[u8; 32]> + Send + Sync + 'static>;

type NetworkProbe = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

type SessionFlushWaiter = (u64, oneshot::Sender<Result<(), SwarmError>>);
type SessionFlushWaiters = HashMap<[u8; 32], Vec<SessionFlushWaiter>>;
type DirectConnectionFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    (PeerConnection, UdxRuntime),
                    peeroxide_dht::hyperdht::HyperDhtError,
                >,
            > + Send
            + 'a,
    >,
>;

// ── Retry backoff tiers (matching Node.js lib/retry-timer.js) ────────────────
const DEFAULT_RETRY_BASE_MS: [u64; 4] = [1_000, 5_000, 15_000, 600_000];
const DEFAULT_RETRY_INITIAL_JITTER_MS: [u64; 4] = [500, 1_000, 2_000, 120_000];
const DEFAULT_RETRY_JITTER_MS: u64 = 500;

fn build_retry_delays(backoffs: Option<[Duration; 4]>, jitter: Duration) -> [Duration; 4] {
    let mut rng = rand::rng();
    let jitter_ms = u64::try_from(jitter.as_millis()).unwrap_or(u64::MAX);
    std::array::from_fn(|i| {
        let base_ms = backoffs
            .as_ref()
            .map_or(DEFAULT_RETRY_BASE_MS[i], |values| {
                u64::try_from(values[i].as_millis()).unwrap_or(u64::MAX)
            });
        let initial_jitter = if backoffs.is_some() {
            0
        } else {
            rng.random_range(0..=DEFAULT_RETRY_INITIAL_JITTER_MS[i])
        };
        let timer_jitter = if jitter_ms == 0 {
            0
        } else {
            rng.random_range(0..=jitter_ms)
        };
        Duration::from_millis(
            base_ms
                .saturating_add(initial_jitter)
                .saturating_add(timer_jitter),
        )
    })
}

fn retry_delay(info: &PeerInfo, delays: &[Duration; 4]) -> Option<Duration> {
    if info.banned || !info.reconnecting {
        return None;
    }
    let index = match (info.proven, info.attempts) {
        (_, 0) => 0,
        (true, 1) => 0,
        (true, 2) => 1,
        (true, 3) => 2,
        (false, 1) => 1,
        (false, 2 | 3) => 2,
        (_, n) if n > 3 && info.explicit => 3,
        _ => return None,
    };
    Some(delays[index])
}

fn announcer_needs_refresh(active: usize, total: usize) -> bool {
    active < total.min(3)
}

async fn count_live_relays(dht: &HyperDhtHandle) -> (usize, usize) {
    let relays = dht.current_relays();
    let total = relays.len();
    let mut tasks = tokio::task::JoinSet::new();
    for relay in relays {
        let dht = dht.clone();
        tasks.spawn(async move { dht.ping_relay(&relay).await });
    }

    let mut active = 0;
    while let Some(result) = tasks.join_next().await {
        if matches!(result, Ok(Ok(()))) {
            active += 1;
        }
    }
    (active, total)
}

const LISTENER_HEALTH_INTERVAL: Duration = Duration::from_secs(3);
const LISTENER_MAX_RETRY: Duration = Duration::from_secs(60);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListenerAction { Health, Announce }

/// Listener refresh is one owner, not an independent retry per relay or
/// interface event. Normal healthy cadence is unchanged. Failed announce
/// and failed post-announce relay check share one exponential retry episode.
struct ListenerSchedule {
    action: ListenerAction,
    due: tokio::time::Instant,
    healthy_rounds: usize,
    repairing: bool,
    retry: Duration,
    network_pending: bool,
    network_due: Option<tokio::time::Instant>,
    last_network_attempt: Option<tokio::time::Instant>,
    early_network_used: bool,
}
impl ListenerSchedule {
    fn new(now: tokio::time::Instant) -> Self {
        Self { action:ListenerAction::Health, due:now, healthy_rounds:0,
            repairing:false,retry:LISTENER_HEALTH_INTERVAL,network_pending:false,
            network_due:None,last_network_attempt:None,early_network_used:false }
    }
    fn deadline(&self)->tokio::time::Instant {
        self.network_due.map_or(self.due, |network|network.min(self.due))
    }
    fn network_changed(&mut self,now:tokio::time::Instant) {
        self.network_pending=true;
        // One useful early reannounce during a degraded retry interval.
        // Further events coalesce into that interval's scheduled attempt.
        if self.repairing && self.early_network_used { return }
        let earliest=self.last_network_attempt.map_or(now,|last|(last+LISTENER_HEALTH_INTERVAL).max(now));
        self.network_due=Some(self.network_due.map_or(earliest,|due|due.min(earliest)));
    }
    fn take_due(&mut self,now:tokio::time::Instant)->Option<ListenerAction>{
        // A scheduled due announce is already recovery work; consume any
        // pending network event here, without starting a separate second one.
        if self.due<=now && self.action==ListenerAction::Announce {
            if self.network_pending {
                self.network_pending=false;self.network_due=None;self.last_network_attempt=Some(now);
            }
            self.early_network_used=false;
            self.repairing=true;
            return Some(ListenerAction::Announce)
        }
        if self.network_due.is_some_and(|due|due<=now) {
            self.network_pending=false;self.network_due=None;self.last_network_attempt=Some(now);
            self.early_network_used=true;self.repairing=true;
            return Some(ListenerAction::Announce)
        }
        (self.due<=now).then_some(self.action)
    }
    // If an already queued level-trigger races the scheduled timer, this
    // very announce observes the current route. Consume the queued signal
    // before starting I/O; a newer signal arriving during I/O remains queued.
    fn coalesce_before_announce(&mut self,now:tokio::time::Instant) {
        self.network_pending=false;self.network_due=None;self.last_network_attempt=Some(now);
    }
    fn retry_after(&mut self,now:tokio::time::Instant) {
        self.repairing=true;
        self.action=ListenerAction::Announce;
        self.due=now+self.retry;
        self.retry=self.retry.saturating_mul(2).min(LISTENER_MAX_RETRY);
        // If an early network attempt used the bypass, a future queued event
        // must wait for the scheduled retry rather than another early attempt.
        if self.early_network_used { self.network_due=None; }
    }
    fn announced(&mut self,ok:bool,now:tokio::time::Instant){
        self.healthy_rounds=0;
        if ok { self.action=ListenerAction::Health;self.due=now; }
        else { self.retry_after(now); }
    }
    fn checked(&mut self,active:usize,total:usize,now:tokio::time::Instant) {
        // Preserve the existing direct/no-relay 0/0 semantics. Recovery
        // bounds known forwarding-relay loss and actual announce failures.
        if announcer_needs_refresh(active,total) {
            if self.repairing { self.retry_after(now); }
            else {
                self.repairing=true;self.action=ListenerAction::Announce;self.due=now;
            }
            return
        }
        // An announce returning Ok alone is not sufficient to reset backoff;
        // the actual following relay health check must be healthy.
        self.repairing=false;self.retry=LISTENER_HEALTH_INTERVAL;self.early_network_used=false;
        self.healthy_rounds=self.healthy_rounds.saturating_add(1);
        if self.healthy_rounds>=100 { self.action=ListenerAction::Announce;self.due=now; }
        else { self.action=ListenerAction::Health;self.due=now+LISTENER_HEALTH_INTERVAL; }
        if self.network_pending && self.network_due.is_none() {self.network_changed(now);}
    }
}

/// One owned worker. Network notifications are a one-slot level trigger:
/// events during current I/O are consumed once after it finishes, never
/// cancel/restart the same DHT request. Shutdown can still cancel either I/O.
async fn run_listener_announcer<A,AF,H,HF>(
    mut cancel:oneshot::Receiver<()>,mut refresh:mpsc::Receiver<()>,
    mut announce:A,mut health:H,
) where A:FnMut()->AF, AF:std::future::Future<Output=bool>,
        H:FnMut()->HF, HF:std::future::Future<Output=(usize,usize)> {
    let mut schedule=ListenerSchedule::new(tokio::time::Instant::now());
    loop {
        tokio::select! {biased;
            _=&mut cancel=>break,
            _=tokio::time::sleep_until(schedule.deadline())=>{},
            signal=refresh.recv()=>{
                if signal.is_none(){break}
                schedule.network_changed(tokio::time::Instant::now());
                continue
            }
        }
        match schedule.take_due(tokio::time::Instant::now()) {
            Some(ListenerAction::Announce)=>{
                if refresh.try_recv().is_ok(){schedule.coalesce_before_announce(tokio::time::Instant::now());}
                let ok=tokio::select!{biased;_=&mut cancel=>break,ok=announce()=>ok};
                schedule.announced(ok,tokio::time::Instant::now());
            }
            Some(ListenerAction::Health)=>{
                let (active,total)=tokio::select!{biased;_=&mut cancel=>break,result=health()=>result};
                schedule.checked(active,total,tokio::time::Instant::now());
            }
            None=>{}
        }
    }
}

fn should_use_configured_relay(force: bool, firewall: u64) -> bool {
    force || firewall == FIREWALL_RANDOM
}

fn has_relay_config(config: &ActorConfig) -> bool {
    config.relay_through.is_some()
        || !config.relay_through_candidates.is_empty()
        || config.relay_through_policy.is_some()
}

fn select_configured_relay(
    config: &ActorConfig,
    force: bool,
    firewall: u64,
    dht: &HyperDhtHandle,
) -> Option<[u8; 32]> {
    select_relay_from_parts(
        config.relay_through,
        &config.relay_through_candidates,
        config.relay_through_policy.as_ref(),
        force,
        firewall,
        dht,
    )
}

fn select_relay_from_parts(
    relay_through: Option<[u8; 32]>,
    relay_through_candidates: &[[u8; 32]],
    relay_through_policy: Option<&RelayThroughPolicy>,
    force: bool,
    firewall: u64,
    dht: &HyperDhtHandle,
) -> Option<[u8; 32]> {
    if let Some(policy) = relay_through_policy {
        return policy(force, dht);
    }
    if !should_use_configured_relay(force, firewall) {
        return None;
    }
    if !relay_through_candidates.is_empty() {
        let mut rng = rand::rng();
        let index = rng.random_range(0..relay_through_candidates.len());
        return Some(relay_through_candidates[index]);
    }
    relay_through
}

/// Mirror Hyperswarm's `_flushAllMaybe()` followed by its pending queue check.
/// `active_connects` is the Rust equivalent of Node's pending `_allConnections`
/// entries and must be zero before the queue can be considered flushed.
fn hyperswarm_flush_ready(
    all_topics_refreshed: bool,
    active_connects: usize,
    within_max_peers: bool,
    client_connections: usize,
    max_client_connections: usize,
    queue_empty: bool,
) -> bool {
    if !all_topics_refreshed || active_connects > 0 {
        return false;
    }

    // Hyperswarm's `_flushAllMaybe()` resolves all pending flushes once
    // normal connection limits prevent further progress, even if explicit
    // peers remain queued. Preserve that reference behavior exactly.
    if !within_max_peers || client_connections >= max_client_connections {
        return true;
    }

    queue_empty
}

fn server_connection_capacity_available(
    current: usize,
    limit: usize,
    within_max_peers: bool,
    replacing_existing_server: bool,
) -> bool {
    replacing_existing_server || (current < limit && within_max_peers)
}

fn should_replace_duplicate(
    local_public_key: &[u8; 32],
    remote_public_key: &[u8; 32],
    existing_is_initiator: bool,
    existing_is_closed: bool,
    new_is_initiator: bool,
) -> bool {
    if existing_is_closed {
        return true;
    }
    let expected_initiator = local_public_key > remote_public_key;
    // If the existing connection already has the expected role, keep it.
    // Otherwise the new candidate wins exactly when it has that role.
    existing_is_initiator != expected_initiator && new_is_initiator == expected_initiator
}

fn should_force_relaying(err: &SwarmError) -> bool {
    matches!(
        err,
        SwarmError::Dht(
            peeroxide_dht::hyperdht::HyperDhtError::HolepunchFailed
                | peeroxide_dht::hyperdht::HyperDhtError::HolepunchAborted
                | peeroxide_dht::hyperdht::HyperDhtError::HolepunchProbeTimeout
                | peeroxide_dht::hyperdht::HyperDhtError::HolepunchDoubleRandomizedNats
                | peeroxide_dht::hyperdht::HyperDhtError::CannotHolepunch
                | peeroxide_dht::hyperdht::HyperDhtError::RemoteNotHolepunching
                | peeroxide_dht::hyperdht::HyperDhtError::RemoteNotHolepunchable
        )
    )
}

fn short_hex(bytes: &[u8]) -> String {
    bytes.iter().take(4).fold(String::new(), |mut s, b| {
        use fmt::Write;
        write!(s, "{b:02x}").ok();
        s
    })
}

fn select_key_pair(key_pair: Option<KeyPair>, seed: Option<[u8; 32]>) -> KeyPair {
    key_pair
        .or_else(|| seed.map(KeyPair::from_seed))
        .unwrap_or_else(KeyPair::generate)
}

#[derive(Debug, Clone)]
struct ServerRelayRequest {
    public_key: [u8; 32],
    token: [u8; 32],
    is_initiator: bool,
    direct_address: Option<SocketAddr>,
    address_hints: Vec<Ipv4Peer>,
}

fn select_server_relay_request(
    local_public_key: Option<[u8; 32]>,
    local_token: Option<[u8; 32]>,
    local_address: Option<SocketAddr>,
    remote: Option<&RelayThroughInfo>,
    remote_addresses: Option<&[Ipv4Peer]>,
) -> Option<ServerRelayRequest> {
    if let (Some(public_key), Some(token)) = (local_public_key, local_token) {
        return Some(ServerRelayRequest {
            public_key,
            token,
            is_initiator: true,
            direct_address: local_address,
            address_hints: Vec::new(),
        });
    }

    remote.map(|relay| ServerRelayRequest {
        public_key: relay.public_key,
        token: relay.token,
        is_initiator: false,
        direct_address: None,
        address_hints: remote_addresses.unwrap_or_default().to_vec(),
    })
}

fn should_attempt_passive_holepunch(
    advertised_firewall: u64,
    _local_relay: bool,
    _remote_relay: bool,
) -> bool {
    advertised_firewall != FIREWALL_OPEN
}

fn server_advertised_firewall(legacy_firewall: u64, has_remote_address: bool) -> u64 {
    if legacy_firewall != FIREWALL_UNKNOWN {
        legacy_firewall
    } else if has_remote_address {
        FIREWALL_OPEN
    } else {
        FIREWALL_UNKNOWN
    }
}

fn apply_discovery_peer_update(
    info: &mut PeerInfo,
    relay_addresses: Vec<Ipv4Peer>,
    topic: [u8; 32],
) {
    // Hyperswarm's _upsertPeer treats the newest discovery record as
    // authoritative, including an empty relay-address list.
    info.relay_addresses = relay_addresses;
    if !info.topics.contains(&topic) {
        info.topics.push(topic);
    }
}

fn discovery_limit_remaining(
    limit: Option<usize>,
    connected_from_previous_refresh: usize,
) -> Option<usize> {
    limit.map(|limit| limit.saturating_sub(connected_from_previous_refresh))
}

fn consume_discovery_limit(remaining: &mut Option<usize>, already_connected: bool) -> bool {
    if *remaining == Some(0) {
        return false;
    }
    if !already_connected && let Some(remaining) = remaining.as_mut() {
        *remaining = remaining.saturating_sub(1);
    }
    true
}

// ── Public types ─────────────────────────────────────────────────────────────

/// Configuration for a [`Hyperswarm`](SwarmHandle) instance.
#[non_exhaustive]
pub struct SwarmConfig {
    /// Optional deterministic 32-byte seed, matching Hyperswarm's `seed` option.
    /// Ignored when [`SwarmConfig::key_pair`] is explicitly set.
    pub seed: Option<[u8; 32]>,
    /// Ed25519 key pair. Auto-generated from `seed` or randomly when `None`.
    pub key_pair: Option<KeyPair>,
    /// Underlying HyperDHT configuration used when [`Self::dht_instance`] is `None`.
    pub dht: HyperDhtConfig,
    /// Reuse an already-running HyperDHT instance, matching Hyperswarm's `opts.dht`.
    ///
    /// When present, the swarm uses this exact instance for discovery, listening,
    /// suspend/resume, and destruction instead of spawning a second DHT.
    pub dht_instance: Option<HyperDhtHandle>,
    /// Maximum total peer connections (default 64).
    pub max_peers: usize,
    /// Maximum concurrent outgoing connection attempts (default 3).
    pub max_parallel: usize,
    /// Maximum outgoing client connections (default unlimited).
    pub max_client_connections: usize,
    /// Maximum incoming server connections (default unlimited).
    ///
    /// The total [`SwarmConfig::max_peers`] budget still applies. An explicit
    /// finite value adds a stricter server-side cap.
    pub max_server_connections: usize,
    /// Optional retry backoff tiers `[short, medium, long, extra-long]`.
    /// `None` uses Hyperswarm 4.17's defaults.
    pub backoffs: Option<[Duration; 4]>,
    /// Retry-timer jitter added to each tier (default 500 ms).
    pub jitter: Duration,
    /// Legacy numeric firewall override. `0` (the default / UNKNOWN) uses the
    /// DHT's live NAT classification like Hyperswarm; nonzero values retain
    /// the historical Peeroxide forced-advertisement behavior.
    pub firewall: u64,
    /// Optional per-peer firewall callback. `None` means allow all peers.
    pub peer_firewall: Option<PeerFirewall>,
    /// Public key of a blind-relay node, matching Hyperswarm's static
    /// `relayThrough` option. The relay is selected for randomized NATs and
    /// for outgoing peers whose holepunch path has entered forced-relay retry.
    pub relay_through: Option<[u8; 32]>,
    /// Candidate blind-relay public keys. For a static relay policy,
    /// Hyperswarm chooses one candidate per connection attempt when relaying
    /// is forced or the local NAT is randomized.
    pub relay_through_candidates: Vec<[u8; 32]>,
    /// Dynamic relay selector. Unlike the static form this callback is invoked
    /// for every decision, matching Hyperswarm's function-valued
    /// `relayThrough` option.
    pub relay_through_policy: Option<RelayThroughPolicy>,
    /// Socket address of the relay node. When provided alongside `relay_through`,
    /// the server connects to the relay directly instead of discovering it via DHT.
    pub relay_address: Option<std::net::SocketAddr>,
    /// Enable the same-NAT LAN-shortcut (default `true`). When `false`,
    /// receivers ignore the loopback/private addresses advertised in the
    /// server's `addresses4` and always dial the public IP (= FE-holder's
    /// peer_address tag). Mirrors Node hyperdht `opts.localConnection`.
    ///
    /// Tests that want to exercise the real network path (without leaning
    /// on same-host loopback) should set this to `false`.
    pub local_connection: bool,
    /// Reuse a proven UDX socket/route on reconnect when the remote peer also
    /// advertises support. Disabled by default, matching HyperDHT.
    pub reusable_socket: bool,
    /// How long the HyperDHT server keeps an unfinished authenticated
    /// handshake eligible for continuation. Defaults to 10 seconds, matching
    /// Hyperswarm's `handshakeClearWait` option.
    pub handshake_clear_wait: Duration,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            seed: None,
            key_pair: None,
            dht: HyperDhtConfig::default(),
            dht_instance: None,
            max_peers: DEFAULT_MAX_PEERS,
            max_parallel: DEFAULT_MAX_PARALLEL,
            max_client_connections: DEFAULT_MAX_CLIENT_CONNECTIONS,
            max_server_connections: DEFAULT_MAX_SERVER_CONNECTIONS,
            backoffs: None,
            jitter: Duration::from_millis(DEFAULT_RETRY_JITTER_MS),
            firewall: 0,
            peer_firewall: None,
            relay_through: None,
            relay_through_candidates: Vec::new(),
            relay_through_policy: None,
            relay_address: None,
            local_connection: true,
            reusable_socket: false,
            handshake_clear_wait: Duration::from_secs(10),
        }
    }
}

impl SwarmConfig {
    /// Create a config pre-populated with the public HyperDHT bootstrap nodes.
    pub fn with_public_bootstrap() -> Self {
        Self {
            dht: HyperDhtConfig::with_public_bootstrap(),
            ..Self::default()
        }
    }
}

/// Options for joining a topic.
#[non_exhaustive]
pub struct JoinOpts {
    /// Announce on this topic (server mode).
    pub server: bool,
    /// Look up peers on this topic (client mode).
    pub client: bool,
    /// Maximum number of peers emitted per discovery refresh. `None` is unlimited.
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct JoinSpec {
    server: bool,
    client: bool,
    limit: Option<usize>,
}

impl JoinSpec {
    fn merge(self, other: Self) -> Self {
        Self {
            server: self.server || other.server,
            client: self.client || other.client,
            // The caller overwrites this with the topic-global current limit
            // after role aggregation. Keep the accumulator value here rather
            // than merging per-session limits.
            limit: self.limit,
        }
    }
}

impl Default for JoinOpts {
    fn default() -> Self {
        Self {
            server: true,
            client: true,
            limit: None,
        }
    }
}

/// Client-side connection counters, matching `swarm.stats.connects.client`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientConnectionStats {
    /// Successfully opened outgoing connections.
    pub opened: u64,
    /// Closed outgoing transports, including attempts that failed before opening.
    pub closed: u64,
    /// Outgoing connection attempts started.
    pub attempted: u64,
}

/// Server-side connection counters, matching `swarm.stats.connects.server`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerConnectionStats {
    /// Successfully opened incoming connections.
    pub opened: u64,
    /// Closed incoming connections.
    pub closed: u64,
}

/// Grouped connection counters, matching `swarm.stats.connects`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SwarmConnectionStats {
    /// Outgoing/client counters.
    pub client: ClientConnectionStats,
    /// Incoming/server counters.
    pub server: ServerConnectionStats,
}

/// Snapshot of Hyperswarm-compatible swarm statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SwarmStats {
    /// Number of observable swarm-state updates recorded by the actor.
    pub updates: u64,
    /// Connection counters split by client/server role.
    pub connects: SwarmConnectionStats,
    /// Number of peers banned by the configured peer firewall.
    pub banned_peers: u64,
}

/// Snapshot of a topic-discovery session, analogous to Hyperswarm `status()`/`topics()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TopicStatus {
    /// Topic key.
    pub topic: [u8; 32],
    /// Whether the swarm is announcing on this topic.
    pub server: bool,
    /// Whether the swarm is looking up peers on this topic.
    pub client: bool,
    /// Per-refresh peer discovery limit; `None` is unlimited.
    pub limit: Option<usize>,
    /// Whether the current discovery generation completed at least one refresh.
    pub refreshed: bool,
}

/// An established swarm connection.
#[non_exhaustive]
pub struct SwarmConnection {
    /// The underlying encrypted peer connection.
    pub peer: PeerConnection,
    /// `true` if we initiated this connection.
    pub is_initiator: bool,
    /// Topic(s) associated with this connection.
    pub topics: Vec<[u8; 32]>,
    _runtime: UdxRuntime,
}

impl SwarmConnection {
    /// Returns the remote peer's static public key.
    pub fn remote_public_key(&self) -> &[u8; 32] {
        &self.peer.remote_public_key
    }
}

impl fmt::Debug for SwarmConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmConnection")
            .field(
                "remote_public_key",
                &short_hex(&self.peer.remote_public_key),
            )
            .field("is_initiator", &self.is_initiator)
            .field("topics", &self.topics.len())
            .finish()
    }
}

/// Live view entry for one currently-open Hyperswarm connection.
///
/// The application-facing [`SwarmConnection`] retains exclusive ownership of
/// the encrypted byte stream for zero-overhead I/O. This cloneable entry keeps
/// the same connection observable/control-capable without placing a mutex in
/// that data path.
#[derive(Clone)]
pub struct SwarmConnectionState {
    /// Remote Noise public key.
    pub public_key: [u8; 32],
    /// Whether the local swarm initiated this connection.
    pub is_initiator: bool,
    /// Topics associated with the peer at the time of the live query.
    pub topics: Vec<[u8; 32]>,
    control: UdxStreamControl,
}

impl SwarmConnectionState {
    /// Return whether the underlying UDX transport is still connected.
    pub fn connected(&self) -> bool {
        self.control.is_connected()
    }

    /// Current remote UDP address, if the transport has committed a route.
    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.control.current_remote_addr()
    }

    /// Destroy this connection's underlying transport.
    pub fn destroy(&self) {
        self.control.destroy();
    }

    /// Cloneable low-level transport control for advanced integrations.
    pub fn transport_control(&self) -> UdxStreamControl {
        self.control.clone()
    }
}

impl fmt::Debug for SwarmConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmConnectionState")
            .field("public_key", &short_hex(&self.public_key))
            .field("is_initiator", &self.is_initiator)
            .field("topics", &self.topics.len())
            .field("connected", &self.connected())
            .finish()
    }
}

/// Live Map-like view of Hyperswarm's tracked peers.
///
/// Each query is answered by the swarm actor, so a retained view always sees
/// current state without a shared lock on discovery or connection hot paths.
#[derive(Clone)]
pub struct SwarmPeers {
    cmd_tx: mpsc::Sender<SwarmCommand>,
}

impl SwarmPeers {
    /// Return a deterministic snapshot of all currently tracked peers.
    pub async fn snapshot(&self) -> Result<Vec<PeerInfo>, SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::PeersSnapshot { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)
    }

    /// Return the current metadata for one peer.
    pub async fn get(&self, public_key: &[u8; 32]) -> Result<Option<PeerInfo>, SwarmError> {
        Ok(self
            .snapshot()
            .await?
            .into_iter()
            .find(|peer| &peer.public_key == public_key))
    }

    /// Return whether a peer is currently tracked.
    pub async fn contains_key(&self, public_key: &[u8; 32]) -> Result<bool, SwarmError> {
        Ok(self.get(public_key).await?.is_some())
    }

    /// Return the current number of tracked peers.
    pub async fn len(&self) -> Result<usize, SwarmError> {
        Ok(self.snapshot().await?.len())
    }

    /// Return whether no peers are currently tracked.
    pub async fn is_empty(&self) -> Result<bool, SwarmError> {
        Ok(self.len().await? == 0)
    }
}

/// Live Set-like view of Hyperswarm's currently-open connections.
///
/// Connection I/O remains exclusively owned by the values delivered on the
/// swarm connection receiver; this view provides live membership, metadata,
/// and transport control without adding synchronization to stream reads/writes.
#[derive(Clone)]
pub struct SwarmConnections {
    cmd_tx: mpsc::Sender<SwarmCommand>,
}

impl SwarmConnections {
    /// Return a deterministic snapshot of all currently-open connections.
    pub async fn snapshot(&self) -> Result<Vec<SwarmConnectionState>, SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::ConnectionsSnapshot { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)
    }

    /// Return the current open connection for one remote public key.
    pub async fn get(
        &self,
        public_key: &[u8; 32],
    ) -> Result<Option<SwarmConnectionState>, SwarmError> {
        Ok(self
            .snapshot()
            .await?
            .into_iter()
            .find(|connection| &connection.public_key == public_key))
    }

    /// Return whether an open connection exists for one remote public key.
    pub async fn contains(&self, public_key: &[u8; 32]) -> Result<bool, SwarmError> {
        Ok(self.get(public_key).await?.is_some())
    }

    /// Return the current number of open connections.
    pub async fn len(&self) -> Result<usize, SwarmError> {
        Ok(self.snapshot().await?.len())
    }

    /// Return whether there are no open connections.
    pub async fn is_empty(&self) -> Result<bool, SwarmError> {
        Ok(self.len().await? == 0)
    }
}

/// Clone-able handle for controlling a running Hyperswarm.
#[derive(Clone)]
pub struct SwarmHandle {
    #[cfg(windows)]
    owned_dht: Option<peeroxide_dht::io::DhtOriginalPair>,
    cmd_tx: mpsc::Sender<SwarmCommand>,
    dht: HyperDhtHandle,
    key_pair: KeyPair,
}

/// Independently owned topic-discovery session.
///
/// Multiple sessions may join the same topic with different client/server
/// roles. Closing or dropping one session removes only that session's role;
/// the topic remains active while another session or legacy `join()` remains.
pub struct DiscoverySession {
    cmd_tx: mpsc::Sender<SwarmCommand>,
    topic: [u8; 32],
    id: u64,
    closed: bool,
}

impl DiscoverySession {
    /// Update this session's discovery roles/limit and force a fresh discovery
    /// cycle for the shared topic.
    pub async fn refresh(&self, opts: JoinOpts) -> Result<(), SwarmError> {
        if self.closed {
            return Err(SwarmError::DiscoverySessionClosed);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::RefreshSession {
                topic: self.topic,
                id: self.id,
                server: opts.server,
                client: opts.client,
                limit: opts.limit,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Wait until the current discovery refresh for this session's topic has
    /// completed.
    pub async fn flushed(&self) -> Result<(), SwarmError> {
        if self.closed {
            return Err(SwarmError::DiscoverySessionClosed);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::FlushSession {
                topic: self.topic,
                id: self.id,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Close only this discovery session.
    pub async fn close(mut self) -> Result<(), SwarmError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::CloseSession {
                topic: self.topic,
                id: self.id,
                reply_tx: Some(reply_tx),
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }
}

impl Drop for DiscoverySession {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let cmd = SwarmCommand::CloseSession {
            topic: self.topic,
            id: self.id,
            reply_tx: None,
        };
        match self.cmd_tx.try_send(cmd) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(cmd)) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let tx = self.cmd_tx.clone();
                    handle.spawn(async move {
                        let _ = tx.send(cmd).await;
                    });
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

impl SwarmHandle {
    /// Returns the pair only for the DHT actor spawned and joined by this swarm.
    #[cfg(windows)]
    pub fn owned_dht_originals(&self) -> Option<peeroxide_dht::io::DhtOriginalPair> {
        self.owned_dht.clone()
    }

    /// Access the underlying [`HyperDhtHandle`] for low-level DHT operations.
    ///
    /// This exposes mutable/immutable storage, manual peer lookup, and other
    /// DHT primitives not covered by the high-level swarm API.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use peeroxide::{spawn, discovery_key, JoinOpts, SwarmConfig, KeyPair};
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = SwarmConfig::with_public_bootstrap();
    /// let (_task, handle, _conn_rx) = spawn(config).await?;
    ///
    /// // Publish a mutable record under the swarm's own keypair
    /// let kp = handle.key_pair();
    /// handle.dht().mutable_put(kp, b"hello", 0).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Caveats
    ///
    /// - **Do not call `destroy()`** on the returned handle. The swarm owns
    ///   the DHT lifecycle; destroying it here will break discovery and
    ///   connection establishment.
    /// - Prefer swarm-level joins/connects when the connection should participate
    ///   in Hyperswarm deduplication, retry, peer accounting, and live views.
    pub fn dht(&self) -> &HyperDhtHandle {
        &self.dht
    }

    /// Deliver a test-owned encrypted transport through this actor's normal connection table.
    #[cfg(feature = "owned-relay-fixture")]
    pub async fn admit_owned_relay(
        &self,
        peer: PeerConnection,
        initiator: bool,
    ) -> Result<(), SwarmError> {
        let (reply, receipt) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::AdmitOwnedRelay {
                peer: Box::new(peer),
                initiator,
                reply,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        receipt.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Return a retained live view of the swarm's peer map.
    pub fn peers(&self) -> SwarmPeers {
        SwarmPeers {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    /// Return a retained live view of the swarm's open connection set.
    pub fn connections(&self) -> SwarmConnections {
        SwarmConnections {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    /// The Ed25519 key pair identifying this swarm node.
    ///
    /// This is the same key pair used for topic announcements and Noise
    /// handshakes. It can also be used with [`HyperDhtHandle::mutable_put`]
    /// to publish data that other peers can discover and verify.
    pub fn key_pair(&self) -> &KeyPair {
        &self.key_pair
    }

    /// Join a topic for peer discovery.
    ///
    /// When `opts.server` is true, the swarm announces so other peers can
    /// connect to us. When `opts.client` is true, the swarm looks up peers
    /// and initiates connections.
    pub async fn join(&self, topic: [u8; 32], opts: JoinOpts) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Join {
                topic,
                server: opts.server,
                client: opts.client,
                limit: opts.limit,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Join a topic with an independently closeable discovery lifetime.
    ///
    /// Unlike legacy [`Self::join`], each returned session owns only its own
    /// client/server contribution. Dropping the session asynchronously removes
    /// that contribution without disturbing other sessions on the topic.
    pub async fn join_session(
        &self,
        topic: [u8; 32],
        opts: JoinOpts,
    ) -> Result<DiscoverySession, SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::JoinSession {
                topic,
                server: opts.server,
                client: opts.client,
                limit: opts.limit,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        let id = reply_rx.await.map_err(|_| SwarmError::ChannelClosed)??;
        Ok(DiscoverySession {
            cmd_tx: self.cmd_tx.clone(),
            topic,
            id,
            closed: false,
        })
    }

    /// Leave a topic, stopping discovery and unannouncing.
    pub async fn leave(&self, topic: [u8; 32]) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Leave { topic, reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Suspend network activity while preserving desired topics and explicit peers.
    ///
    /// Active transports, punch state, discovery workers, and cached NAT routes
    /// are discarded so a later [`Self::resume`] starts from current network state.
    pub async fn suspend(&self) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Suspend { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Resume a suspended swarm and restart its desired discovery/listen state.
    pub async fn resume(&self) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Resume { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Rebuild network-dependent state after an interface/address change.
    ///
    /// Desired topics and explicit peers are preserved, while stale transports,
    /// NAT routes, discovery generations, and in-flight dials are invalidated.
    pub async fn network_changed(&self) -> Result<(), SwarmError> {
        let generation = self.dht.network_changed().await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::NetworkChanged {
                generation,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Return the current discovery state for `topic`, if joined.
    pub async fn status(&self, topic: [u8; 32]) -> Result<Option<TopicStatus>, SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Status { topic, reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)
    }

    /// Return snapshots for all currently joined topics.
    pub async fn topics(&self) -> Result<Vec<TopicStatus>, SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Topics { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)
    }

    /// Return a snapshot of Hyperswarm-compatible connection/firewall statistics.
    pub async fn stats(&self) -> Result<SwarmStats, SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Stats { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)
    }

    /// Start listening under this swarm's public key for explicit `join_peer` connections.
    pub async fn listen(&self) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Listen { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Explicitly connect to a peer by public key, matching `Hyperswarm.joinPeer`.
    pub async fn join_peer(&self, public_key: [u8; 32]) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::JoinPeer {
                public_key,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Explicitly connect to a peer while trying known network addresses
    /// before public DHT lookup. This is useful for same-LAN and invite-based
    /// rendezvous where NAT hairpinning is unavailable.
    pub async fn join_peer_at(
        &self,
        public_key: [u8; 32],
        addresses: Vec<peeroxide_dht::messages::Ipv4Peer>,
    ) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::JoinPeerAt {
                public_key,
                addresses,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Replace the independent, expiring local route hint for an already
    /// authenticated device. The caller owns roster/signature/link scope.
    /// This does not add explicit DHT intent or replace relay addresses.
    pub async fn update_local_peer_hint(
        &self,
        public_key: [u8; 32],
        revision: [u8; 24],
        expires: Instant,
        endpoints: Vec<SocketAddrV4>,
    ) -> Result<(), SwarmError> {
        self.update_local_peer_hint_inner(public_key, revision, expires, endpoints, None)
            .await
    }

    /// Replace an authenticated, expiring local route hint only when the
    /// actor has processed exactly the caller's actual network notification.
    /// On mismatch, the returned observed notification is the actor's last
    /// processed value; the hint is not installed. The caller must
    /// revalidate its scope before re-admission, retaining the original
    /// monotonic expiration deadline (not a wall-clock timestamp). This
    /// does not add ordinary DHT intent or modify relay addresses.
    pub async fn update_local_peer_hint_at(
        &self,
        public_key: [u8; 32],
        revision: [u8; 24],
        expires: Instant,
        endpoints: Vec<SocketAddrV4>,
        notice: u64,
    ) -> Result<(), SwarmError> {
        self.update_local_peer_hint_inner(public_key, revision, expires, endpoints, Some(notice))
            .await
    }

    async fn update_local_peer_hint_inner(
        &self,
        public_key: [u8; 32],
        revision: [u8; 24],
        expires: Instant,
        endpoints: Vec<SocketAddrV4>,
        notice: Option<u64>,
    ) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::UpdateLocalPeerHint {
                public_key,
                revision,
                expires,
                endpoints,
                notice,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Withdraw only the exact current hint revision, never a newer record.
    /// Healthy admitted connections and ordinary DHT intent remain intact.
    pub async fn remove_local_peer_hint(
        &self,
        public_key: [u8; 32],
        revision: [u8; 24],
    ) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::RemoveLocalPeerHint {
                public_key,
                revision,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Stop reconnecting to a peer previously added with [`SwarmHandle::join_peer`].
    pub async fn leave_peer(&self, public_key: [u8; 32]) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::LeavePeer {
                public_key,
                reply_tx,
            })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Leave all topic-discovery sessions while keeping the swarm itself alive.
    pub async fn clear(&self) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Clear { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Wait until all joined topics have completed their initial discovery.
    pub async fn flush(&self) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Flush { reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Destroy the swarm, cancelling discovery, unannouncing, and shutting down the DHT.
    pub async fn destroy(&self) -> Result<(), SwarmError> {
        self.destroy_force(false).await
    }

    /// Destroy the swarm with Hyperswarm-compatible force semantics.
    ///
    /// Forced destruction skips topic unannounces but still tears down the
    /// listening server and passes the force flag through to HyperDHT.
    pub async fn destroy_force(&self, force: bool) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SwarmCommand::Destroy { force, reply_tx })
            .await
            .is_err()
        {
            // Hyperswarm destroy() is idempotent. Once the actor is gone,
            // there is nothing left for another destroy call to do.
            return Ok(());
        }
        let result = reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?;
        // The actor replies immediately before returning from its command
        // loop. Wait until the receiver is actually dropped so a second
        // destroy cannot race into a now-unconsumed channel and wait forever.
        self.cmd_tx.closed().await;
        result
    }
}

// ── Internal types ───────────────────────────────────────────────────────────

enum SwarmCommand {
    #[cfg(feature = "owned-relay-fixture")]
    AdmitOwnedRelay {
        peer: Box<PeerConnection>,
        initiator: bool,
        reply: oneshot::Sender<Result<(), SwarmError>>,
    },
    Join {
        topic: [u8; 32],
        server: bool,
        client: bool,
        limit: Option<usize>,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    JoinSession {
        topic: [u8; 32],
        server: bool,
        client: bool,
        limit: Option<usize>,
        reply_tx: oneshot::Sender<Result<u64, SwarmError>>,
    },
    CloseSession {
        topic: [u8; 32],
        id: u64,
        reply_tx: Option<oneshot::Sender<Result<(), SwarmError>>>,
    },
    RefreshSession {
        topic: [u8; 32],
        id: u64,
        server: bool,
        client: bool,
        limit: Option<usize>,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    FlushSession {
        topic: [u8; 32],
        id: u64,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Leave {
        topic: [u8; 32],
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    PeersSnapshot {
        reply_tx: oneshot::Sender<Vec<PeerInfo>>,
    },
    ConnectionsSnapshot {
        reply_tx: oneshot::Sender<Vec<SwarmConnectionState>>,
    },
    Status {
        topic: [u8; 32],
        reply_tx: oneshot::Sender<Option<TopicStatus>>,
    },
    Topics {
        reply_tx: oneshot::Sender<Vec<TopicStatus>>,
    },
    Stats {
        reply_tx: oneshot::Sender<SwarmStats>,
    },
    Suspend {
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Resume {
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    NetworkChanged {
        generation: u64,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Listen {
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    JoinPeer {
        public_key: [u8; 32],
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    JoinPeerAt {
        public_key: [u8; 32],
        addresses: Vec<peeroxide_dht::messages::Ipv4Peer>,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    UpdateLocalPeerHint {
        public_key: [u8; 32],
        revision: [u8; 24],
        expires: Instant,
        endpoints: Vec<SocketAddrV4>,
        notice: Option<u64>,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    RemoveLocalPeerHint {
        public_key: [u8; 32],
        revision: [u8; 24],
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    LeavePeer {
        public_key: [u8; 32],
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Clear {
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Flush {
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Destroy {
        force: bool,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
}

struct TopicState {
    is_server: bool,
    is_client: bool,
    limit: Option<usize>,
    generation: u64,
    first_announce_done: bool,
    cancel_tx: Option<oneshot::Sender<bool>>,
    task: JoinHandle<()>,
    refreshed: bool,
    discovered: HashSet<[u8; 32]>,
    remaining: Option<usize>,
}

struct ActorConfig {
    max_peers: usize,
    max_parallel: usize,
    max_client_connections: usize,
    max_server_connections: usize,
    retry_delays: [Duration; 4],
    peer_firewall: Option<PeerFirewall>,
    legacy_firewall: u64,
    relay_through: Option<[u8; 32]>,
    relay_through_candidates: Vec<[u8; 32]>,
    relay_through_policy: Option<RelayThroughPolicy>,
    relay_address: Option<std::net::SocketAddr>,
    local_connection: bool,
    reusable_socket: bool,
}

struct SwarmActor {
    key_pair: KeyPair,
    dht: HyperDhtHandle,
    server_event_target: [u8; 32],
    config: ActorConfig,
    runtime_handle: Arc<RuntimeHandle>,
    local_port: u16,

    topics: HashMap<[u8; 32], TopicState>,
    legacy_topics: HashMap<[u8; 32], JoinSpec>,
    topic_sessions: HashMap<[u8; 32], HashMap<u64, JoinSpec>>,
    topic_limits: HashMap<[u8; 32], Option<usize>>,
    discovery_event_tx: mpsc::Sender<DiscoveryEvent>,

    peers: HashMap<[u8; 32], PeerInfo>,
    firewall_bans: VecDeque<[u8; 32]>,
    connections: ConnectionSet,
    // One retained, cooperatively polled probe per current connection.
    network_probes: HashMap<u64, NetworkProbe>,
    queue: Vec<[u8; 32]>,

    conn_tx: mpsc::Sender<SwarmConnection>,

    server_registered: bool,
    listen_requested: bool,
    listener_cancel_tx: Option<oneshot::Sender<()>>,
    listener_refresh_tx: Option<mpsc::Sender<()>>,
    listener_task: Option<JoinHandle<()>>,

    active_connects: usize,
    // A completion owns exactly one reservation, even across network epochs.
    pending_connects: HashMap<[u8; 32], (u64, u64)>,
    next_dial_id: u64,
    next_local_hint_expiry: Option<Instant>,
    client_connections: usize,
    server_connections: usize,
    stats: SwarmStats,
    dht_destroyed: bool,
    suspended: bool,
    network_generation: u64,
    last_network_notification: u64,
    next_topic_generation: u64,
    next_discovery_session_id: u64,
    next_connection_id: u64,
    flush_waiters: Vec<oneshot::Sender<Result<(), SwarmError>>>,
    session_flush_waiters: SessionFlushWaiters,
    connection_event_tx: mpsc::Sender<ConnectionEvent>,
    server_engine: HyperDhtServerEngine,

    // Route protocol state lives in server_engine. The actor only consumes
    // materialization/arbitration events and applies swarm admission policy.
    passive_hp_event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    server_establishment_slots: Arc<Semaphore>,
    // Materializers own delivery senders and may await a remote header forever.
    // Keep their exact tasks through cancellation; shutdown joins before DHT cleanup.
    server_establishments: tokio::task::JoinSet<()>,
    server_establishment_error: Option<String>,
}

impl Drop for SwarmActor {
    fn drop(&mut self) {
        // Aborting the actor skips its async shutdown tail. Its scoped workers
        // and active transports must still stop when startup/account ownership ends.
        for topic in self.topics.values() {
            topic.task.abort();
        }
        if let Some(task) = &self.listener_task {
            task.abort();
        }
        self.destroy_connections();
        self.destroy_inflight_holepunches();
        if self.server_registered {
            self.dht.unregister_server(&self.server_event_target);
        }
        self.dht
            .unsubscribe_server_events(&self.server_event_target);
    }
}

struct AbortOwnedTaskOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortOwnedTaskOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

// Extracted topic/listener tasks stay owned while their graceful stop is awaited.
// Construct the guard before returning the future, covering an unpolled join too.
fn join_owned_task(task: JoinHandle<()>) -> impl std::future::Future<Output = ()> {
    let owner = AbortOwnedTaskOnDrop(Some(task.abort_handle()));
    async move {
        let _owner = owner;
        let _ = task.await;
    }
}

fn accept_network_notification(generation: u64, observed: &mut u64, dial_epoch: &mut u64) -> bool {
    if generation <= *observed {
        return false;
    }
    *observed = generation;
    *dial_epoch = dial_epoch.wrapping_add(1).max(1);
    true
}

struct ConnectAttemptResult {
    public_key: [u8; 32],
    network_generation: u64,
    dial_id: u64,
    local_revision: Option<[u8; 24]>,
    local_cleanup_failed: bool,
    result: Result<(PeerConnection, UdxRuntime), SwarmError>,
}

enum ConnectionEvent {
    ServerOpened {
        public_key: [u8; 32],
        control: libudx::UdxStreamControl,
        keep_alive: SecretStreamKeepAlive,
        accepted_tx: oneshot::Sender<Option<(u64, Vec<[u8; 32]>)>>,
    },
    Closed {
        public_key: [u8; 32],
        connection_id: u64,
        is_initiator: bool,
    },
}

// ── Spawn ────────────────────────────────────────────────────────────────────

/// Create and start a Hyperswarm instance.
///
/// The spawned swarm discovers peers by topic and establishes encrypted
/// UDX connections for each [`SwarmConnection`]. By default, server-side
/// handshakes advertise the direct or hole-punched path selected by the
/// DHT/NAT logic. If [`SwarmConfig::relay_through`] is set, the server side
/// can pair through that blind-relay node, while outgoing connections use the
/// same relay on randomized NATs or after holepunch-class failures. A known
/// [`SwarmConfig::relay_address`] is used as a direct hint for the server-side
/// relay control connection; otherwise the relay is discovered through DHT.
///
/// Returns a background task handle, a control handle, and a receiver
/// that yields each new [`SwarmConnection`].
pub async fn spawn(
    config: SwarmConfig,
) -> Result<(JoinHandle<()>, SwarmHandle, mpsc::Receiver<SwarmConnection>), SwarmError> {
    spawn_inner(config, None).await
}

/// Start a swarm using the caller's runtime for bootstrap DNS and every UDX
/// transport, including direct, hole-punch, relay and local-address probes.
///
/// A supplied [`SwarmConfig::dht_instance`] must share this exact runtime;
/// mismatches return [`SwarmError::RuntimeMismatch`] before creating a swarm.
/// Existing [`spawn`] continues to adopt an injected DHT's own runtime.
pub async fn spawn_with_runtime(
    config: SwarmConfig,
    runtime: UdxRuntime,
) -> Result<(JoinHandle<()>, SwarmHandle, mpsc::Receiver<SwarmConnection>), SwarmError> {
    spawn_inner(config, Some(runtime)).await
}

async fn spawn_inner(
    config: SwarmConfig,
    supplied_runtime: Option<UdxRuntime>,
) -> Result<(JoinHandle<()>, SwarmHandle, mpsc::Receiver<SwarmConnection>), SwarmError> {
    let key_pair = select_key_pair(config.key_pair.clone(), config.seed);
    let (runtime, dht, dht_join) = if let Some(dht) = config.dht_instance.clone() {
        let existing_runtime = dht.shared_runtime();
        let runtime = match supplied_runtime {
            Some(runtime) => {
                if !runtime.same_runtime(&existing_runtime) {
                    return Err(SwarmError::RuntimeMismatch);
                }
                runtime
            }
            None => existing_runtime,
        };
        (runtime, dht, None)
    } else {
        let runtime = match supplied_runtime {
            Some(runtime) => runtime,
            None => UdxRuntime::new()?,
        };
        let (join, dht, _unscoped_server_rx) =
            hyperdht::spawn(&runtime, config.dht.clone()).await?;
        (runtime, dht, Some(join))
    };
    #[cfg(windows)]
    let owned_dht = dht_join.as_ref().map(|_| dht.dht().original_pair());
    let dht_owner = AbortOwnedTaskOnDrop(dht_join.as_ref().map(JoinHandle::abort_handle));
    dht.bootstrapped().await?;
    let local_port = dht.dht().local_port().await?;
    let server_event_target = hash(&key_pair.public_key);
    let server_rx = dht.subscribe_server_events(server_event_target)?;
    let network_change_rx = dht.subscribe_network_changes();
    let server_engine = HyperDhtServerEngine::new_with_handshake_clear_wait(
        key_pair.clone(),
        &dht,
        &runtime,
        config.handshake_clear_wait,
    );

    tracing::info!(
        target: "peeroxide::_events::swarm::started",
        port = local_port,
        "swarm started"
    );

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    // At most one delivery is needed per live peer. Keep the delivery queue
    // bounded by the swarm's own peer budget instead of inserting an
    // unbounded historical FIFO between the actor and the application.
    let (conn_tx, conn_rx) = mpsc::channel(config.max_peers.max(1));
    let (discovery_event_tx, discovery_event_rx) = mpsc::channel(MAX_DISCOVERY_EVENT_BACKLOG);
    let (connection_event_tx, connection_event_rx) = mpsc::channel(MAX_CONNECTION_EVENT_BACKLOG);
    let (passive_hp_event_tx, passive_hp_event_rx) = mpsc::unbounded_channel();

    let handle_dht = dht.clone();
    let handle_key_pair = key_pair.clone();

    let retry_delays = build_retry_delays(config.backoffs, config.jitter);

    let actor = SwarmActor {
        key_pair,
        dht,
        server_event_target,
        config: ActorConfig {
            max_peers: config.max_peers,
            max_parallel: config.max_parallel,
            max_client_connections: config.max_client_connections,
            max_server_connections: config.max_server_connections,
            retry_delays,
            peer_firewall: config.peer_firewall.clone(),
            legacy_firewall: config.firewall,
            relay_through: config.relay_through,
            relay_through_candidates: config.relay_through_candidates,
            relay_through_policy: config.relay_through_policy,
            relay_address: config.relay_address,
            local_connection: config.local_connection,
            reusable_socket: config.reusable_socket,
        },
        runtime_handle: runtime.handle(),
        // HyperDHT advertises LAN addresses on dht.io.serverSocket, whose
        // port is the DHT listen port even while outgoing traffic uses the
        // separate firewalled client socket.
        local_port,
        topics: HashMap::new(),
        legacy_topics: HashMap::new(),
        topic_sessions: HashMap::new(),
        topic_limits: HashMap::new(),
        discovery_event_tx,
        peers: HashMap::new(),
        firewall_bans: VecDeque::new(),
        connections: ConnectionSet::new(),
        network_probes: HashMap::new(),
        queue: Vec::new(),
        conn_tx,
        server_registered: false,
        listen_requested: false,
        listener_cancel_tx: None,
        listener_refresh_tx: None,
        listener_task: None,
        active_connects: 0,
        pending_connects: HashMap::new(),
        next_dial_id: 1,
        next_local_hint_expiry: None,
        client_connections: 0,
        server_connections: 0,
        stats: SwarmStats::default(),
        dht_destroyed: false,
        suspended: false,
        network_generation: 1,
        last_network_notification: 1,
        next_topic_generation: 1,
        next_discovery_session_id: 1,
        next_connection_id: 1,
        flush_waiters: Vec::new(),
        session_flush_waiters: HashMap::new(),
        connection_event_tx,
        server_engine,
        passive_hp_event_tx,
        server_establishment_slots: Arc::new(Semaphore::new(MAX_INFLIGHT_SERVER_ESTABLISHMENTS)),
        server_establishments: tokio::task::JoinSet::new(),
        server_establishment_error: None,
    };

    // Keep the DHT runtime alive for the swarm's lifetime.
    // We must await dht_join AFTER actor.run() (which calls dht.destroy()),
    // so the DhtNode finishes closing its IO sockets before we drop the runtime.
    let join = tokio::spawn(async move {
        let _dht_owner = dht_owner;
        actor
            .run(
                cmd_rx,
                discovery_event_rx,
                server_rx,
                connection_event_rx,
                passive_hp_event_rx,
                network_change_rx,
            )
            .await;
        if let Some(dht_join) = dht_join {
            let _ = dht_join.await;
        }
        drop(runtime);
    });

    let handle = SwarmHandle {
        #[cfg(windows)]
        owned_dht,
        cmd_tx,
        dht: handle_dht,
        key_pair: handle_key_pair,
    };
    Ok((join, handle, conn_rx))
}

// ── Actor ────────────────────────────────────────────────────────────────────

impl SwarmActor {
    async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<SwarmCommand>,
        mut discovery_rx: mpsc::Receiver<DiscoveryEvent>,
        mut server_rx: mpsc::UnboundedReceiver<ServerEvent>,
        mut connection_event_rx: mpsc::Receiver<ConnectionEvent>,
        mut passive_hp_event_rx: mpsc::UnboundedReceiver<ServerRouteEvent>,
        mut network_change_rx: tokio::sync::broadcast::Receiver<u64>,
    ) {
        let (connect_result_tx, mut connect_result_rx) =
            mpsc::unbounded_channel::<ConnectAttemptResult>();
        loop {
            let local_expiry = self.next_local_hint_expiry;
            tokio::select! {
                _ = async {
                    match local_expiry {
                        Some(expiry) => tokio::time::sleep_until(tokio::time::Instant::from_std(expiry)).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.expire_local_hints(Instant::now());
                    self.attempt_connections(&connect_result_tx);
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    if self.handle_command(cmd, &connect_result_tx).await {
                        break;
                    }
                }
                event = discovery_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_discovery_event(event, &connect_result_tx);
                    }
                }
                event = server_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_server_event(event).await;
                    }
                }
                result = connect_result_rx.recv() => {
                    if let Some(result) = result {
                        self.handle_connect_result(result, &connect_result_tx);
                    }
                }
                event = connection_event_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_connection_event(event, &connect_result_tx);
                    }
                }
                event = passive_hp_event_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_passive_holepunch_event(event).await;
                    }
                }
                outcome = self.server_establishments.join_next(), if !self.server_establishments.is_empty() => {
                    self.record_server_establishment_join(outcome);
                }
                _ = std::future::poll_fn(|cx| Self::poll_network_probes(&mut self.network_probes, cx)),
                    if !self.network_probes.is_empty() => {}
                event = network_change_rx.recv() => {
                    if let Ok(generation) = event {
                        let _ = self.do_network_changed(generation, &connect_result_tx).await;
                    }
                }
            }
        }

        // Implicit shutdown (all handles dropped) follows the same cleanup
        // path as `destroy()`: wait for discovery workers to unannounce, then
        // stop the persistent public-key listener before destroying the DHT.
        let _ = self.clear_topics().await;
        self.stop_listening().await;
        self.destroy_inflight_holepunches();
        let _ = self.stop_server_establishments().await;
        self.destroy_connections();
        self.dht
            .unsubscribe_server_events(&self.server_event_target);
        if !self.dht_destroyed {
            let _ = self.dht.destroy().await;
            self.dht_destroyed = true;
        }
    }

    /// Returns `true` when the actor should shut down.
    async fn handle_command(
        &mut self,
        cmd: SwarmCommand,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> bool {
        match cmd {
            #[cfg(feature = "owned-relay-fixture")]
            SwarmCommand::AdmitOwnedRelay {
                peer,
                initiator,
                reply,
            } => {
                let mut peer = *peer;
                let key = peer.remote_public_key;
                let control = peer.transport_control();
                let admitted = peer.is_relayed()
                    && !self.suspended
                    && !self.connections.has(&key)
                    && self.can_accept_server_connection(&key);
                let slot = admitted
                    .then(|| {
                        self.reserve_connection_slot(
                            key,
                            initiator,
                            true,
                            Some(control.clone()),
                            Some(peer.keep_alive_handle()),
                        )
                    })
                    .flatten();
                let result = if let Some(id) = slot {
                    if initiator {
                        self.client_connections += 1
                    } else {
                        self.server_connections += 1
                    }
                    self.watch_connection_close(&mut peer, key, id, initiator);
                    self.conn_tx
                        .try_send(SwarmConnection {
                            peer,
                            is_initiator: initiator,
                            topics: Vec::new(),
                            _runtime: self.dht.shared_runtime(),
                        })
                        .map_err(|_| SwarmError::ChannelClosed)
                } else {
                    Err(SwarmError::ChannelClosed)
                };
                if result.is_err() {
                    control.destroy();
                }
                let _ = reply.send(result);
                false
            }
            SwarmCommand::Join {
                topic,
                server,
                client,
                limit,
                reply_tx,
            } => {
                let result = self.do_join(topic, server, client, limit).await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::JoinSession {
                topic,
                server,
                client,
                limit,
                reply_tx,
            } => {
                let result = self.do_join_session(topic, server, client, limit).await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::CloseSession {
                topic,
                id,
                reply_tx,
            } => {
                let result = self.do_close_session(topic, id).await;
                if let Some(reply_tx) = reply_tx {
                    let _ = reply_tx.send(result);
                }
                false
            }
            SwarmCommand::RefreshSession {
                topic,
                id,
                server,
                client,
                limit,
                reply_tx,
            } => {
                let result = self
                    .do_refresh_session(topic, id, server, client, limit)
                    .await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::FlushSession {
                topic,
                id,
                reply_tx,
            } => {
                if !self
                    .topic_sessions
                    .get(&topic)
                    .is_some_and(|sessions| sessions.contains_key(&id))
                {
                    let _ = reply_tx.send(Err(SwarmError::DiscoverySessionClosed));
                } else if self.topics.get(&topic).is_some_and(|state| state.refreshed) {
                    let _ = reply_tx.send(Ok(()));
                } else {
                    self.session_flush_waiters
                        .entry(topic)
                        .or_default()
                        .push((id, reply_tx));
                }
                false
            }
            SwarmCommand::Leave { topic, reply_tx } => {
                let result = self.do_leave(topic).await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::PeersSnapshot { reply_tx } => {
                let mut peers: Vec<_> = self.peers.values().cloned().collect();
                peers.sort_by_key(|peer| peer.public_key);
                let _ = reply_tx.send(peers);
                false
            }
            SwarmCommand::ConnectionsSnapshot { reply_tx } => {
                let mut connections: Vec<_> = self
                    .connections
                    .iter()
                    .filter_map(|(public_key, info)| {
                        let control = info.control.clone()?;
                        Some(SwarmConnectionState {
                            public_key: *public_key,
                            is_initiator: info.is_initiator,
                            topics: self
                                .peers
                                .get(public_key)
                                .map(|peer| peer.topics.clone())
                                .unwrap_or_default(),
                            control,
                        })
                    })
                    .collect();
                connections.sort_by_key(|connection| connection.public_key);
                let _ = reply_tx.send(connections);
                false
            }
            SwarmCommand::Status { topic, reply_tx } => {
                let _ = reply_tx.send(self.topic_status(topic));
                false
            }
            SwarmCommand::Topics { reply_tx } => {
                let mut keys: HashSet<[u8; 32]> = self.topics.keys().copied().collect();
                keys.extend(self.legacy_topics.keys().copied());
                keys.extend(self.topic_sessions.keys().copied());
                let mut topics: Vec<_> = keys
                    .into_iter()
                    .filter_map(|topic| self.topic_status(topic))
                    .collect();
                topics.sort_by_key(|status| status.topic);
                let _ = reply_tx.send(topics);
                false
            }
            SwarmCommand::Stats { reply_tx } => {
                let _ = reply_tx.send(self.stats);
                false
            }
            SwarmCommand::Suspend { reply_tx } => {
                let result = self.do_suspend().await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::Resume { reply_tx } => {
                let result = self.do_resume(connect_result_tx).await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::NetworkChanged {
                generation,
                reply_tx,
            } => {
                let result = self.do_network_changed(generation, connect_result_tx).await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::Listen { reply_tx } => {
                self.listen_requested = true;
                let result = if self.suspended {
                    Ok(())
                } else {
                    self.ensure_listening().await
                };
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::JoinPeer {
                public_key,
                reply_tx,
            } => {
                let result = self.do_join_peer(public_key, Vec::new(), connect_result_tx);
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::JoinPeerAt {
                public_key,
                addresses,
                reply_tx,
            } => {
                let result = self.do_join_peer(public_key, addresses, connect_result_tx);
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::UpdateLocalPeerHint {
                public_key,
                revision,
                expires,
                endpoints,
                notice,
                reply_tx,
            } => {
                let result = self.do_update_local_hint_at(
                    notice,
                    public_key,
                    revision,
                    expires,
                    endpoints,
                    connect_result_tx,
                );
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::RemoveLocalPeerHint {
                public_key,
                revision,
                reply_tx,
            } => {
                self.do_remove_local_hint(public_key, revision);
                let _ = reply_tx.send(Ok(()));
                false
            }
            SwarmCommand::LeavePeer {
                public_key,
                reply_tx,
            } => {
                self.do_leave_peer(public_key);
                let _ = reply_tx.send(Ok(()));
                false
            }
            SwarmCommand::Clear { reply_tx } => {
                let result = self.clear_topics().await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::Flush { reply_tx } => {
                if self.is_flushed() {
                    let _ = reply_tx.send(Ok(()));
                } else {
                    self.flush_waiters.push(reply_tx);
                }
                false
            }
            SwarmCommand::Destroy { force, reply_tx } => {
                // A pending flush belongs to this actor just like every other
                // command reply.  Do not make callers infer destruction from
                // the oneshot sender disappearing after the actor exits.
                for waiter in self.flush_waiters.drain(..) {
                    let _ = waiter.send(Err(SwarmError::Destroyed));
                }
                let cleanup = self.clear_topics_for_destroy(!force).await;
                self.stop_listening().await;
                self.destroy_inflight_holepunches();
                let establishments = self.stop_server_establishments().await;
                self.destroy_connections();
                let destroy = self
                    .dht
                    .destroy_force(force)
                    .await
                    .map_err(SwarmError::from);
                self.dht_destroyed = true;
                let result = cleanup.and(establishments).and(destroy);
                let _ = reply_tx.send(result);
                true
            }
        }
    }

    fn topic_status(&self, topic: [u8; 32]) -> Option<TopicStatus> {
        if let Some(state) = self.topics.get(&topic) {
            return Some(TopicStatus {
                topic,
                server: state.is_server,
                client: state.is_client,
                limit: state.limit,
                refreshed: state.refreshed,
            });
        }
        self.aggregate_topic_sources(&topic)
            .map(|spec| TopicStatus {
                topic,
                server: spec.server,
                client: spec.client,
                limit: spec.limit,
                refreshed: false,
            })
    }

    async fn ensure_listening(&mut self) -> Result<(), SwarmError> {
        if self.suspended {
            return Ok(());
        }
        if self.listener_task.is_some() {
            return Ok(());
        }

        // `listen()` should not return before the initial public-key route can
        // actually be committed. An empty pre-bootstrap query would otherwise
        // make an immediate JavaScript `joinPeer(publicKey)` miss this server.
        self.dht.bootstrapped().await?;

        let target = hash(&self.key_pair.public_key);
        if !self.server_registered {
            self.dht.try_register_server(&target)?;
            self.server_registered = true;
        }

        if let Err(err) = self.dht.announce_self(&self.key_pair).await {
            self.dht.unregister_server(&target);
            self.server_registered = false;
            return Err(err.into());
        }

        let dht = self.dht.clone();
        let key_pair = self.key_pair.clone();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (refresh_tx, refresh_rx) = mpsc::channel(1);
        self.listener_cancel_tx = Some(cancel_tx);
        self.listener_refresh_tx = Some(refresh_tx);
        self.listener_task = Some(tokio::spawn(async move {
            let announce_dht=dht.clone();
            let announce_key=key_pair.clone();
            let health_dht=dht.clone();
            run_listener_announcer(cancel_rx,refresh_rx,
                move || {let dht=announce_dht.clone();let key=announce_key.clone();
                    async move {dht.announce_self(&key).await.is_ok()}},
                move || {let dht=health_dht.clone();async move {count_live_relays(&dht).await}},
            ).await;
            let _ = dht.unannounce(target, &key_pair).await;
        }));
        Ok(())
    }

    async fn stop_listening(&mut self) {
        self.listener_refresh_tx.take();
        if let Some(cancel) = self.listener_cancel_tx.take() {
            let _ = cancel.send(());
        }
        if let Some(task) = self.listener_task.take() {
            join_owned_task(task).await;
        }
        if self.server_registered {
            let target = hash(&self.key_pair.public_key);
            self.dht.unregister_server(&target);
            self.server_registered = false;
        }
    }

    async fn do_suspend(&mut self) -> Result<(), SwarmError> {
        if self.suspended {
            self.dht.clear_reusable_routes();
            return Ok(());
        }
        self.suspended = true;
        self.clear_local_hints();
        self.network_generation = self.network_generation.wrapping_add(1).max(1);

        let topics: Vec<_> = self.topics.keys().copied().collect();
        for topic in topics {
            self.stop_topic(topic, true).await?;
        }
        self.stop_listening().await;
        self.destroy_inflight_holepunches();
        self.dht.clear_reusable_routes();

        let old_client_connections = self.client_connections;
        let old_server_connections = self.server_connections;
        self.destroy_connections();
        self.connections = ConnectionSet::new();
        self.client_connections = 0;
        self.server_connections = 0;
        self.active_connects = 0;
        self.pending_connects.clear();
        self.stats.connects.client.closed = self
            .stats
            .connects
            .client
            .closed
            .saturating_add(old_client_connections as u64);
        self.stats.connects.server.closed = self
            .stats
            .connects
            .server
            .closed
            .saturating_add(old_server_connections as u64);

        self.queue.clear();
        for info in self.peers.values_mut() {
            info.connecting = false;
            info.queued = false;
            info.set_waiting(false);
        }
        self.dht.suspend().await?;
        self.check_flush_waiters();
        Ok(())
    }

    async fn do_resume(
        &mut self,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> Result<(), SwarmError> {
        if !self.suspended {
            return Ok(());
        }
        self.dht.resume().await?;
        self.suspended = false;

        if self.listen_requested {
            self.ensure_listening().await?;
        }
        let mut topic_keys: HashSet<[u8; 32]> = self.legacy_topics.keys().copied().collect();
        topic_keys.extend(self.topic_sessions.keys().copied());
        for topic in topic_keys {
            self.apply_topic_sources(topic).await?;
        }

        for (pk, info) in self.peers.iter_mut() {
            let discovered = info
                .topics
                .iter()
                .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
            let wanted = info.explicit || discovered || info.local_hint().is_some();
            if discovered {
                // Suspending is an intentional local lifecycle transition, not
                // a failed peer attempt. A rapid resume can race the remote
                // peer's fresh announcement; stale attempt accounting must not
                // exhaust the discovered peer before the next refresh.
                info.reset();
                info.set_waiting(false);
            }
            if wanted && !info.banned && info.update_priority() {
                info.queued = true;
                info.queued_from_local_only = !info.explicit && !discovered;
                if !self.queue.contains(pk) {
                    self.queue.push(*pk);
                }
            }
        }
        self.attempt_connections(connect_result_tx);
        Ok(())
    }

    fn poll_network_probes(
        network_probes: &mut HashMap<u64, NetworkProbe>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        let mut completed = false;
        network_probes.retain(|_, probe| {
            if probe.as_mut().poll(cx).is_ready() {
                completed = true;
                false
            } else {
                true
            }
        });
        if completed {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }

    async fn do_network_changed(
        &mut self,
        generation: u64,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> Result<(), SwarmError> {
        // Interface notifications and local suspend cycles have independent
        // counters. A previous suspend must not hide the next real handover.
        if !accept_network_notification(
            generation,
            &mut self.last_network_notification,
            &mut self.network_generation,
        ) || self.suspended
        {
            return Ok(());
        }

        // A network-change notification is a refresh, not a full suspend.
        // Existing encrypted connections remain alive while network-dependent
        // dial/cache state is invalidated and discovery gets a fresh pass.
        self.clear_local_hints();
        self.dht.clear_reusable_routes();
        self.destroy_inflight_holepunches();

        // Hyperswarm immediately writes an encrypted empty frame on every
        // live connection before refreshing discovery. This starts UDX's
        // reliable liveness detection now instead of waiting for the next
        // periodic keepalive tick on a stale route.
        for (id, keep_alive) in self.connections.keep_alive_handles() {
            self.network_probes.entry(id).or_insert_with(|| {
                Box::pin(async move {
                    let _ = keep_alive.send().await;
                })
            });
        }
        // Admit unblocked probes immediately, but retain backpressured frames
        // without blocking discovery, close events, or actor commands. A pending
        // encrypted frame is never cancelled just because the peer reads slowly.
        std::future::poll_fn(|cx| {
            let _ = Self::poll_network_probes(&mut self.network_probes, cx);
            std::task::Poll::Ready(())
        })
        .await;

        // HyperDHT refreshes every listening server when the local network
        // changes. Topic discovery alone is insufficient: PEER_HANDSHAKE
        // forwarders also cache this transport identity's public endpoint.
        if self.listen_requested
            && let Some(refresh) = self.listener_refresh_tx.as_ref()
        {
            // One queued latest-generation refresh is sufficient: the worker
            // reads the current DHT route when it starts the next announce.
            let _ = refresh.try_send(());
        }

        let topics: Vec<[u8; 32]> = self.topics.keys().copied().collect();
        for topic in topics {
            self.stop_topic(topic, false).await?;
            self.apply_topic_sources(topic).await?;
        }

        for (pk, info) in self.peers.iter_mut() {
            if self.connections.has(pk) || info.connecting || info.banned {
                continue;
            }
            let wanted = info.explicit
                || info.local_hint().is_some()
                || info
                    .topics
                    .iter()
                    .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
            if wanted && info.update_priority() {
                info.queued = true;
                info.queued_from_local_only = false;
                if !self.queue.contains(pk) {
                    self.queue.push(*pk);
                }
            }
        }
        self.attempt_connections(connect_result_tx);
        Ok(())
    }

    async fn do_join(
        &mut self,
        topic: [u8; 32],
        server: bool,
        client: bool,
        limit: Option<usize>,
    ) -> Result<(), SwarmError> {
        if !server && !client {
            return Err(SwarmError::InvalidJoinOptions);
        }
        let incoming = JoinSpec {
            server,
            client,
            limit,
        };
        self.legacy_topics
            .entry(topic)
            .and_modify(|current| {
                current.server |= incoming.server;
                current.client |= incoming.client;
                current.limit = incoming.limit;
            })
            .or_insert(incoming);
        self.topic_limits.insert(topic, limit);
        self.apply_topic_sources(topic).await
    }

    async fn do_join_session(
        &mut self,
        topic: [u8; 32],
        server: bool,
        client: bool,
        limit: Option<usize>,
    ) -> Result<u64, SwarmError> {
        if !server && !client {
            return Err(SwarmError::InvalidJoinOptions);
        }
        let id = self.next_discovery_session_id;
        self.next_discovery_session_id = self.next_discovery_session_id.wrapping_add(1).max(1);
        self.topic_sessions.entry(topic).or_default().insert(
            id,
            JoinSpec {
                server,
                client,
                limit,
            },
        );
        self.topic_limits.insert(topic, limit);
        if let Err(err) = self.apply_topic_sources(topic).await {
            if let Some(sessions) = self.topic_sessions.get_mut(&topic) {
                sessions.remove(&id);
                if sessions.is_empty() {
                    self.topic_sessions.remove(&topic);
                }
            }
            if !self.legacy_topics.contains_key(&topic) && !self.topic_sessions.contains_key(&topic)
            {
                self.topic_limits.remove(&topic);
            }
            return Err(err);
        }
        Ok(id)
    }

    async fn do_close_session(&mut self, topic: [u8; 32], id: u64) -> Result<(), SwarmError> {
        if let Some(sessions) = self.topic_sessions.get_mut(&topic) {
            sessions.remove(&id);
            if sessions.is_empty() {
                self.topic_sessions.remove(&topic);
            }
        }
        if let Some(waiters) = self.session_flush_waiters.get_mut(&topic) {
            let mut index = 0;
            while index < waiters.len() {
                if waiters[index].0 == id {
                    let (_, waiter) = waiters.swap_remove(index);
                    let _ = waiter.send(Err(SwarmError::DiscoverySessionClosed));
                } else {
                    index += 1;
                }
            }
            if waiters.is_empty() {
                self.session_flush_waiters.remove(&topic);
            }
        }
        let result = self.apply_topic_sources(topic).await;
        if !self.legacy_topics.contains_key(&topic) && !self.topic_sessions.contains_key(&topic) {
            self.topic_limits.remove(&topic);
        }
        result
    }

    async fn do_refresh_session(
        &mut self,
        topic: [u8; 32],
        id: u64,
        server: bool,
        client: bool,
        limit: Option<usize>,
    ) -> Result<(), SwarmError> {
        if !server && !client {
            return Err(SwarmError::InvalidJoinOptions);
        }
        let Some(session) = self
            .topic_sessions
            .get_mut(&topic)
            .and_then(|sessions| sessions.get_mut(&id))
        else {
            return Err(SwarmError::DiscoverySessionClosed);
        };
        *session = JoinSpec {
            server,
            client,
            limit,
        };
        self.topic_limits.insert(topic, limit);
        self.restart_topic(topic).await
    }

    fn aggregate_topic_sources(&self, topic: &[u8; 32]) -> Option<JoinSpec> {
        let legacy = self.legacy_topics.get(topic).copied();
        let mut aggregate = self
            .topic_sessions
            .get(topic)
            .into_iter()
            .flat_map(|sessions| sessions.values().copied())
            .fold(legacy, |aggregate, session| {
                Some(match aggregate {
                    Some(current) => current.merge(session),
                    None => session,
                })
            });
        if let (Some(spec), Some(limit)) = (aggregate.as_mut(), self.topic_limits.get(topic)) {
            spec.limit = *limit;
        }
        aggregate
    }

    async fn apply_topic_sources(&mut self, topic: [u8; 32]) -> Result<(), SwarmError> {
        let Some(desired) = self.aggregate_topic_sources(&topic) else {
            return self.stop_topic(topic, true).await;
        };
        if self.suspended {
            return Ok(());
        }
        if desired.server {
            self.ensure_listening().await?;
        }

        let mut first_announce_done = false;
        if let Some(existing) = self.topics.get(&topic) {
            first_announce_done = existing.first_announce_done || existing.is_server;
            if desired.server == existing.is_server
                && desired.client == existing.is_client
                && desired.limit == existing.limit
            {
                return Ok(());
            }
        }

        if let Some(mut old) = self.topics.remove(&topic) {
            let unannounce = old.is_server && !desired.server;
            if let Some(cancel) = old.cancel_tx.take() {
                let _ = cancel.send(unannounce);
            }
            join_owned_task(old.task).await;
        }

        let generation = self.next_topic_generation;
        self.next_topic_generation = self.next_topic_generation.wrapping_add(1).max(1);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let task = tokio::spawn(run_discovery(
            PeerDiscoveryConfig {
                topic,
                generation,
                is_server: desired.server,
                is_client: desired.client,
                first_announce: desired.server && !first_announce_done,
            },
            self.dht.clone(),
            self.key_pair.clone(),
            self.discovery_event_tx.clone(),
            cancel_rx,
        ));

        self.topics.insert(
            topic,
            TopicState {
                is_server: desired.server,
                is_client: desired.client,
                limit: desired.limit,
                generation,
                first_announce_done: first_announce_done || desired.server,
                cancel_tx: Some(cancel_tx),
                task,
                refreshed: false,
                discovered: HashSet::new(),
                remaining: desired.limit,
            },
        );
        Ok(())
    }

    async fn restart_topic(&mut self, topic: [u8; 32]) -> Result<(), SwarmError> {
        let Some(desired) = self.aggregate_topic_sources(&topic) else {
            return self.stop_topic(topic, true).await;
        };
        if self.suspended {
            return Ok(());
        }
        if desired.server {
            self.ensure_listening().await?;
        }

        let first_announce_done = self
            .topics
            .get(&topic)
            .is_some_and(|existing| existing.first_announce_done || existing.is_server);
        if let Some(mut old) = self.topics.remove(&topic) {
            let unannounce = old.is_server && !desired.server;
            if let Some(cancel) = old.cancel_tx.take() {
                let _ = cancel.send(unannounce);
            }
            join_owned_task(old.task).await;
        }

        let generation = self.next_topic_generation;
        self.next_topic_generation = self.next_topic_generation.wrapping_add(1).max(1);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let task = tokio::spawn(run_discovery(
            PeerDiscoveryConfig {
                topic,
                generation,
                is_server: desired.server,
                is_client: desired.client,
                first_announce: desired.server && !first_announce_done,
            },
            self.dht.clone(),
            self.key_pair.clone(),
            self.discovery_event_tx.clone(),
            cancel_rx,
        ));
        self.topics.insert(
            topic,
            TopicState {
                is_server: desired.server,
                is_client: desired.client,
                limit: desired.limit,
                generation,
                first_announce_done: first_announce_done || desired.server,
                cancel_tx: Some(cancel_tx),
                task,
                refreshed: false,
                discovered: HashSet::new(),
                remaining: desired.limit,
            },
        );
        Ok(())
    }

    async fn do_leave(&mut self, topic: [u8; 32]) -> Result<(), SwarmError> {
        self.legacy_topics.remove(&topic);
        self.topic_sessions.remove(&topic);
        self.topic_limits.remove(&topic);
        self.stop_topic(topic, true).await
    }

    async fn stop_topic(&mut self, topic: [u8; 32], unannounce: bool) -> Result<(), SwarmError> {
        if let Some(mut state) = self.topics.remove(&topic) {
            if let Some(cancel) = state.cancel_tx.take() {
                let _ = cancel.send(unannounce);
            }
            join_owned_task(state.task).await;
            // Hyperswarm keeps PeerInfo.topics as historical metadata. A
            // left topic remains in that list, while retry/queue decisions
            // consult the currently active discovery map.
            let topics = &self.topics;
            let peers = &self.peers;
            self.queue.retain(|pk| {
                peers.get(pk).is_some_and(|info| {
                    info.explicit
                        || info
                            .topics
                            .iter()
                            .any(|t| topics.get(t).is_some_and(|state| state.is_client))
                })
            });
            for info in self.peers.values_mut() {
                if !self.queue.contains(&info.public_key) {
                    info.queued = false;
                }
            }
        }
        self.gc_peers();
        Ok(())
    }

    async fn clear_topics(&mut self) -> Result<(), SwarmError> {
        self.clear_topics_for_destroy(true).await
    }

    async fn clear_topics_for_destroy(&mut self, unannounce: bool) -> Result<(), SwarmError> {
        let topics: Vec<_> = self.topics.keys().copied().collect();
        for topic in topics {
            self.legacy_topics.remove(&topic);
            self.topic_sessions.remove(&topic);
            self.topic_limits.remove(&topic);
            self.stop_topic(topic, unannounce).await?;
        }
        Ok(())
    }

    fn do_join_peer(
        &mut self,
        public_key: [u8; 32],
        addresses: Vec<peeroxide_dht::messages::Ipv4Peer>,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> Result<(), SwarmError> {
        if public_key == self.key_pair.public_key {
            return Ok(());
        }
        let info = self
            .peers
            .entry(public_key)
            .or_insert_with(|| PeerInfo::new(public_key, addresses.clone()));
        if !addresses.is_empty() {
            info.relay_addresses = addresses;
        }
        info.explicit = true;
        info.queued_from_local_only = false;
        info.reconnecting = true;
        if !self.connections.has(&public_key)
            && !info.connecting
            && !info.is_waiting()
            && info.update_priority()
        {
            info.queued = true;
            if !self.queue.contains(&public_key) {
                self.queue.push(public_key);
            }
        }
        self.attempt_connections(connect_result_tx);
        Ok(())
    }

    fn refresh_local_hint_expiry(&mut self) {
        self.next_local_hint_expiry = self
            .peers
            .values()
            .filter_map(|info| info.local_hint.as_ref().map(|hint| hint.expires))
            .min();
    }

    fn do_update_local_hint_at(
        &mut self,
        notice: Option<u64>,
        pk: [u8; 32],
        revision: [u8; 24],
        expires: Instant,
        endpoints: Vec<SocketAddrV4>,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> Result<(), SwarmError> {
        if notice.is_some_and(|notice| notice != self.last_network_notification) {
            return Err(SwarmError::LocalHintNetworkMismatch {
                observed: self.last_network_notification,
            });
        }
        self.do_update_local_hint(pk, revision, expires, endpoints, connect_result_tx)
    }

    fn do_update_local_hint(
        &mut self,
        pk: [u8; 32],
        revision: [u8; 24],
        expires: Instant,
        endpoints: Vec<SocketAddrV4>,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> Result<(), SwarmError> {
        let hint = LocalPeerHint::new(revision, expires, endpoints, Instant::now())
            .ok_or(SwarmError::InvalidLocalPeerHint)?;
        if self.suspended || pk == self.key_pair.public_key {
            return Err(SwarmError::InvalidLocalPeerHint);
        }
        let info = self
            .peers
            .entry(pk)
            .or_insert_with(|| PeerInfo::new(pk, Vec::new()));
        if info.local_cleanup_blocked {
            return Err(SwarmError::LocalPeerCleanupUnresolved);
        }
        if info
            .local_hint
            .as_ref()
            .is_some_and(|old| old.revision == hint.revision)
        {
            return Ok(());
        }
        let different = info
            .local_hint()
            .is_none_or(|old| old.endpoints != hint.endpoints);
        if let Some(old) = info.local_hint.replace(hint) {
            old.invalidate();
        }
        let fresh_after_exhaustion = info.attempts > 3 && !info.is_waiting() && !info.queued;
        if !self.connections.has(&pk) && !info.connecting && (different || fresh_after_exhaustion) {
            info.reset();
            info.set_waiting(false);
            if info.update_priority() {
                info.queued = true;
                info.queued_from_local_only = !(info.explicit
                    || info
                        .topics
                        .iter()
                        .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client)));
                if !self.queue.contains(&pk) {
                    self.queue.push(pk);
                }
            }
        }
        self.refresh_local_hint_expiry();
        self.attempt_connections(connect_result_tx);
        Ok(())
    }

    fn do_remove_local_hint(&mut self, pk: [u8; 32], revision: [u8; 24]) {
        if let Some(info) = self.peers.get_mut(&pk) {
            if info
                .local_hint
                .as_ref()
                .is_none_or(|hint| hint.revision != revision)
            {
                return;
            }
            if let Some(old) = info.local_hint.take() {
                old.invalidate();
            }
            let ordinary_wanted = info.explicit
                || info
                    .topics
                    .iter()
                    .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
            if ordinary_wanted {
                info.queued_from_local_only = false;
            } else {
                info.queued = false;
                info.set_waiting(false);
                self.queue.retain(|key| *key != pk);
            }
        }
        self.refresh_local_hint_expiry();
        self.gc_peers();
    }

    fn expire_local_hints(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(peer, info)| {
                info.local_hint
                    .as_ref()
                    .filter(|hint| hint.expires <= now)
                    .map(|hint| (*peer, hint.revision))
            })
            .collect();
        for (peer, revision) in expired {
            self.do_remove_local_hint(peer, revision);
        }
        self.refresh_local_hint_expiry();
    }

    fn clear_local_hints(&mut self) {
        let entries: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(peer, info)| info.local_hint.as_ref().map(|hint| (*peer, hint.revision)))
            .collect();
        for (peer, revision) in entries {
            self.do_remove_local_hint(peer, revision);
        }
        self.refresh_local_hint_expiry();
    }

    fn do_leave_peer(&mut self, public_key: [u8; 32]) {
        if let Some(info) = self.peers.get_mut(&public_key) {
            info.explicit = false;
            let has_active_client_topic = info
                .topics
                .iter()
                .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
            if !has_active_client_topic && info.local_hint().is_none() && info.queued {
                self.queue.retain(|pk| *pk != public_key);
                info.queued = false;
            }
        }
        self.gc_peers();
    }

    fn handle_discovery_event(
        &mut self,
        event: DiscoveryEvent,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) {
        match event {
            DiscoveryEvent::RefreshStarted { topic, generation } => {
                let Some(state) = self.topics.get_mut(&topic) else {
                    return;
                };
                if state.generation != generation || !state.is_client {
                    return;
                }

                if let Some(limit) = state.limit {
                    let connected = state
                        .discovered
                        .iter()
                        .filter(|pk| self.connections.has(pk))
                        .count();
                    state.remaining = discovery_limit_remaining(Some(limit), connected);
                } else {
                    state.remaining = discovery_limit_remaining(None, 0);
                }
                state.discovered.clear();
            }
            DiscoveryEvent::PeerFound {
                public_key,
                relay_addresses,
                topic,
                generation,
            } => {
                let Some(topic_state) = self.topics.get_mut(&topic) else {
                    return;
                };
                if topic_state.generation != generation || !topic_state.is_client {
                    return;
                }
                if public_key == self.key_pair.public_key {
                    return;
                }

                // PeerDiscovery's finite limit counts only newly discovered
                // peers, while connections rediscovered from the previous
                // refresh consume the budget up front. Keep the same small
                // discovery cache as Hyperswarm so a finite limit does not get
                // spent on peers that are already connected.
                if topic_state.discovered.len() < 64 {
                    topic_state.discovered.insert(public_key);
                }
                let already_connected = self.connections.has(&public_key);
                if !consume_discovery_limit(&mut topic_state.remaining, already_connected) {
                    return;
                }

                let info = self
                    .peers
                    .entry(public_key)
                    .or_insert_with(|| PeerInfo::new(public_key, relay_addresses.clone()));

                apply_discovery_peer_update(info, relay_addresses, topic);
                info.queued_from_local_only = false;

                // Hyperswarm records topic membership even for an already-open
                // connection, but does not enqueue a duplicate connection.
                if already_connected {
                    return;
                }

                if info.priority < Priority::Normal || !info.client {
                    info.reset();
                }
                if !info.connecting && !info.is_waiting() && info.update_priority() {
                    info.queued = true;
                    if !self.queue.contains(&public_key) {
                        self.queue.push(public_key);
                    }
                }
            }
            DiscoveryEvent::RefreshComplete { topic, generation } => {
                if let Some(state) = self.topics.get_mut(&topic) {
                    if state.generation != generation {
                        return;
                    }
                    state.refreshed = true;
                } else {
                    return;
                }
                if let Some(waiters) = self.session_flush_waiters.remove(&topic) {
                    for (id, waiter) in waiters {
                        let still_open = self
                            .topic_sessions
                            .get(&topic)
                            .is_some_and(|sessions| sessions.contains_key(&id));
                        let _ = waiter.send(if still_open {
                            Ok(())
                        } else {
                            Err(SwarmError::DiscoverySessionClosed)
                        });
                    }
                }
                self.attempt_connections(connect_result_tx);
                self.check_flush_waiters();
            }
            DiscoveryEvent::RetryReady { public_key, token } => {
                let Some(info) = self.peers.get_mut(&public_key) else {
                    return;
                };
                if !info.accept_retry(token) {
                    return;
                }
                if self.connections.has(&public_key) || info.connecting {
                    return;
                }
                let wanted = info.explicit
                    || info.local_hint().is_some()
                    || info
                        .topics
                        .iter()
                        .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
                if !wanted {
                    self.gc_peers();
                    return;
                }
                if info.update_priority() {
                    info.queued = true;
                    info.queued_from_local_only = !(info.explicit
                        || info.topics.iter().any(|topic| {
                            self.topics.get(topic).is_some_and(|state| state.is_client)
                        }));
                    if !self.queue.contains(&public_key) {
                        self.queue.push(public_key);
                    }
                }
                self.attempt_connections(connect_result_tx);
                self.check_flush_waiters();
            }
        }
    }

    fn record_server_establishment_join(
        &mut self,
        outcome: Option<Result<(), tokio::task::JoinError>>,
    ) {
        if let Some(Err(error)) = outcome
            && !error.is_cancelled()
        {
            tracing::warn!(%error, "owned responder materializer failed");
            self.server_establishment_error
                .get_or_insert_with(|| error.to_string());
        }
    }

    async fn stop_server_establishments(&mut self) -> Result<(), SwarmError> {
        // Do not await natural completion: a task can be waiting for the actor's
        // ServerOpened reply or an absent peer. Drop requests setup destruction;
        // the DHT registry retains and joins the exact raw processor afterward.
        self.server_establishments.abort_all();
        while let Some(outcome) = self.server_establishments.join_next().await {
            self.record_server_establishment_join(Some(outcome));
        }
        match &self.server_establishment_error {
            Some(error) => Err(hyperdht::HyperDhtError::StreamEstablishment(format!(
                "responder materializer failed: {error}"
            ))
            .into()),
            None => Ok(()),
        }
    }

    fn destroy_inflight_holepunches(&mut self) {
        self.server_engine.clear_passive_holepunches();
    }

    fn destroy_connections(&mut self) {
        for control in self.connections.controls() {
            control.destroy();
        }
        // Only terminal transports may cancel an incomplete encrypted probe.
        self.network_probes.clear();
    }

    fn gc_peers(&mut self) {
        let connections = &self.connections;
        self.peers
            .retain(|pk, info| connections.has(pk) || info.connecting || !info.should_gc());
    }

    fn cache_firewall_ban(&mut self, public_key: [u8; 32]) {
        self.firewall_bans.push_back(public_key);
        while self.firewall_bans.len() > MAX_CACHED_FIREWALL_BANS {
            let Some(expired) = self.firewall_bans.pop_front() else {
                break;
            };
            let removable = self.peers.get(&expired).is_some_and(|info| {
                info.banned
                    && !info.explicit
                    && !info.queued
                    && !info.connecting
                    && !info.is_waiting()
                    && !self.connections.has(&expired)
            });
            if removable {
                self.peers.remove(&expired);
            }
        }
    }

    fn reserve_connection_slot(
        &mut self,
        public_key: [u8; 32],
        is_initiator: bool,
        opened: bool,
        control: Option<libudx::UdxStreamControl>,
        keep_alive: Option<SecretStreamKeepAlive>,
    ) -> Option<u64> {
        // Materialization and actor admission are separate events. A candidate
        // may close while queued; never let it evict the current live mapping.
        if control
            .as_ref()
            .is_some_and(libudx::UdxStreamControl::is_closed)
        {
            return None;
        }
        let mut replaced_open_client = false;
        if let Some((
            existing_is_initiator,
            existing_opened,
            existing_control,
            existing_is_closed,
            existing_id,
        )) = self.connections.get(&public_key).map(|existing| {
            (
                existing.is_initiator,
                existing.opened,
                existing.control.clone(),
                existing
                    .control
                    .as_ref()
                    .is_some_and(libudx::UdxStreamControl::is_closed),
                existing.id,
            )
        }) {
            // Exchanged traffic proves use, not that the old transport died.
            // Both ends must apply the same tie-break while it is live: an
            // incoming loser can complete after Hello while its outgoing end
            // is rejected by the remote actor. Only observed transport closure
            // permits replacing the old mapping regardless of initiator role;
            // its identity-stale Closed event may still be queued.
            if !should_replace_duplicate(
                &self.key_pair.public_key,
                &public_key,
                existing_is_initiator,
                existing_is_closed,
                is_initiator,
            ) {
                return None;
            }

            if existing_opened {
                if existing_is_initiator {
                    self.client_connections = self.client_connections.saturating_sub(1);
                    self.stats.connects.client.closed =
                        self.stats.connects.client.closed.saturating_add(1);
                    if let Some(info) = self.peers.get_mut(&public_key) {
                        info.disconnected();
                        replaced_open_client = true;
                    }
                } else {
                    self.server_connections = self.server_connections.saturating_sub(1);
                    self.stats.connects.server.closed =
                        self.stats.connects.server.closed.saturating_add(1);
                }
                // Replacing an open duplicate is a logical close. The old
                // transport's later close event is identity-stale and will be
                // ignored, so account for the close here exactly once.
                self.stats.updates = self.stats.updates.saturating_add(1);
            }
            if let Some(control) = existing_control {
                control.destroy();
            }
            self.connections.remove(&public_key);
            self.network_probes.remove(&existing_id);
        }

        // In Hyperswarm, replacing an opened outgoing stream runs that
        // stream's ordinary close handler. Preserve its retry bookkeeping so
        // a short-lived incoming winner cannot strand the peer until the next
        // discovery refresh.
        if replaced_open_client {
            self.schedule_retry(public_key);
        }

        let connection_id = self.next_connection_id;
        self.next_connection_id = self.next_connection_id.wrapping_add(1).max(1);
        self.connections.add(
            public_key,
            ConnectionInfo {
                is_initiator,
                id: connection_id,
                opened,
                control,
                keep_alive,
            },
        );
        Some(connection_id)
    }

    fn can_accept_server_connection(&self, public_key: &[u8; 32]) -> bool {
        let replacing_existing_server = self
            .connections
            .get(public_key)
            .is_some_and(|existing| existing.opened && !existing.is_initiator);
        server_connection_capacity_available(
            self.server_connections,
            self.config.max_server_connections,
            self.within_max_peers(),
            replacing_existing_server,
        )
    }

    fn explicit_peer_count(&self) -> usize {
        self.peers.values().filter(|info| info.explicit).count()
    }

    fn within_max_peers(&self) -> bool {
        let explicit = self.explicit_peer_count();
        let factor: usize = match explicit {
            0 => 1,
            1 => 2,
            2..=3 => 3,
            _ => 4,
        };
        // Hyperswarm's `_allConnections` contains pending dials as soon as
        // `_connect()` creates them, so pending client attempts consume the
        // maxPeers budget too.
        factor.saturating_mul(self.connections.len() + self.active_connects) < self.config.max_peers
    }

    fn can_start_normal_connect(&self) -> bool {
        self.active_connects < self.config.max_parallel
            && self.within_max_peers()
            // Node increments `_clientConnections` when a dial starts, before
            // its `open` event, so active dials count against this cap.
            && self.client_connections + self.active_connects < self.config.max_client_connections
    }

    fn attempt_connections(
        &mut self,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) {
        if self.suspended {
            return;
        }
        loop {
            if self.active_connects >= self.config.max_parallel || self.queue.is_empty() {
                break;
            }

            self.queue.sort_by(|a, b| {
                let ia = self.peers.get(a);
                let ib = self.peers.get(b);
                let explicit_cmp = ib
                    .is_some_and(|i| i.explicit)
                    .cmp(&ia.is_some_and(|i| i.explicit));
                if explicit_cmp != std::cmp::Ordering::Equal {
                    return explicit_cmp;
                }
                let pa = ia.map_or(Priority::VeryLow, |i| i.priority);
                let pb = ib.map_or(Priority::VeryLow, |i| i.priority);
                pb.cmp(&pa)
            });

            let candidate = self.queue.iter().position(|pk| {
                self.peers.get(pk).is_some_and(|info| {
                    if info.explicit {
                        true
                    } else {
                        self.can_start_normal_connect()
                    }
                })
            });
            let Some(index) = candidate else { break };
            let pk = self.queue.remove(index);
            let expired_local_only = self.peers.get(&pk).is_some_and(|info| {
                info.queued_from_local_only
                    && info.local_hint().is_none()
                    && !info.explicit
                    && !info
                        .topics
                        .iter()
                        .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client))
            });
            if expired_local_only {
                if let Some(info) = self.peers.get_mut(&pk) {
                    info.queued = false;
                    info.queued_from_local_only = false;
                    if let Some(hint) = info.local_hint.take() {
                        hint.invalidate();
                    }
                }
                self.refresh_local_hint_expiry();
                self.gc_peers();
                continue;
            }

            if self.connections.has(&pk) {
                if let Some(info) = self.peers.get_mut(&pk) {
                    info.queued = false;
                }
                continue;
            }

            if let Some(firewall) = &self.config.peer_firewall
                && firewall(&pk, None)
            {
                let mut newly_banned = false;
                if let Some(info) = self.peers.get_mut(&pk) {
                    info.queued = false;
                    if !info.banned {
                        info.banned = true;
                        newly_banned = true;
                        self.stats.banned_peers = self.stats.banned_peers.saturating_add(1);
                    }
                }
                if newly_banned {
                    self.cache_firewall_ban(pk);
                }
                continue;
            }

            let (relay_addrs, force_relaying, local_hint, ordinary_wanted) =
                if let Some(info) = self.peers.get_mut(&pk) {
                    info.queued = false;
                    info.connecting = true;
                    (
                        info.relay_addresses.clone(),
                        info.force_relaying,
                        info.local_hint().cloned(),
                        !info.queued_from_local_only
                            || info.explicit
                            || info.topics.iter().any(|topic| {
                                self.topics.get(topic).is_some_and(|state| state.is_client)
                            }),
                    )
                } else {
                    continue;
                };

            // Expiry can race the earlier selection check. The exact
            // snapshot must still have a live local hint or ordinary origin.
            if !ordinary_wanted && local_hint.is_none() {
                if let Some(info) = self.peers.get_mut(&pk) {
                    info.connecting = false;
                    info.queued_from_local_only = false;
                    if let Some(hint) = info.local_hint.take() {
                        hint.invalidate();
                    }
                }
                self.refresh_local_hint_expiry();
                self.gc_peers();
                continue;
            }

            self.active_connects += 1;
            let dial_id = self.next_dial_id;
            self.next_dial_id = self.next_dial_id.wrapping_add(1).max(1);
            self.pending_connects
                .insert(pk, (self.network_generation, dial_id));
            self.stats.connects.client.attempted =
                self.stats.connects.client.attempted.saturating_add(1);
            self.stats.updates = self.stats.updates.saturating_add(1);
            let dht = self.dht.clone();
            let key_pair = self.key_pair.clone();
            let result_tx = connect_result_tx.clone();
            let rh = self.runtime_handle.clone();
            let mut connect_opts = peeroxide_dht::hyperdht::ConnectOpts::default();
            connect_opts.local_connection = self.config.local_connection;
            connect_opts.reusable_socket = self.config.reusable_socket;
            let configured_relay = self.config.relay_through;
            let configured_relay_candidates = self.config.relay_through_candidates.clone();
            let configured_relay_policy = self.config.relay_through_policy.clone();
            let network_generation = self.network_generation;

            tokio::spawn(async move {
                let conn_runtime = UdxRuntime::shared(rh);
                let mut local_revision = None;
                let mut local_cleanup_failed = false;
                let local = match local_hint.as_ref().filter(|hint| hint.is_live()) {
                    Some(hint) => {
                        dht.connect_local_candidates(
                            &key_pair,
                            pk,
                            &hint.endpoints,
                            &conn_runtime,
                            || hint.is_live(),
                        )
                        .await
                    }
                    None => Ok(None),
                };
                let result = match local {
                    Ok(Some(conn)) => {
                        local_revision = local_hint.as_ref().map(|hint| hint.revision);
                        Ok(conn)
                    }
                    Ok(None) if ordinary_wanted => {
                        let firewall = dht.firewalled().await.unwrap_or(FIREWALL_UNKNOWN);
                        connect_opts.relay_through = select_relay_from_parts(
                            configured_relay,
                            &configured_relay_candidates,
                            configured_relay_policy.as_ref(),
                            force_relaying,
                            firewall,
                            &dht,
                        );
                        dht.connect_with_options(
                            &key_pair,
                            pk,
                            &relay_addrs,
                            &conn_runtime,
                            connect_opts,
                        )
                        .await
                    }
                    Ok(None) => {
                        if let Some(hint) = local_hint.as_ref().filter(|hint| !hint.is_live()) {
                            local_revision = Some(hint.revision);
                        }
                        Err(hyperdht::HyperDhtError::PeerNotFound)
                    }
                    Err(error) => {
                        local_cleanup_failed = matches!(
                            &error,
                            hyperdht::HyperDhtError::LocalCandidateCleanupUnresolved(_)
                        );
                        Err(error)
                    }
                }
                .map(|conn| (conn, conn_runtime))
                .map_err(SwarmError::Dht);
                let _ = result_tx.send(ConnectAttemptResult {
                    public_key: pk,
                    network_generation,
                    dial_id,
                    local_revision,
                    local_cleanup_failed,
                    result,
                });
            });
        }
    }

    fn handle_connect_result(
        &mut self,
        result: ConnectAttemptResult,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) {
        // Suspend clears reservations before a later resume can dial the same
        // peer. A late result must never release that replacement's budget or
        // clear its connecting flag.
        if self.pending_connects.get(&result.public_key)
            != Some(&(result.network_generation, result.dial_id))
        {
            if let Ok((conn, _runtime)) = result.result {
                conn.transport_control().destroy();
            }
            return;
        }
        self.pending_connects.remove(&result.public_key);
        self.active_connects = self.active_connects.saturating_sub(1);

        if let Some(info) = self.peers.get_mut(&result.public_key) {
            info.connecting = false;
        }

        if result.local_cleanup_failed {
            if let Some(info) = self.peers.get_mut(&result.public_key) {
                // Retain only this peer's unresolved LOCAL setup state.
                // Ordinary DHT discovery remains independent and may later
                // schedule its own ordinary attempt; this episode never
                // starts a second route or publishes the old result.
                info.local_cleanup_blocked = true;
                if let Some(hint) = info.local_hint.take() {
                    hint.invalidate();
                }
                info.queued = false;
                info.set_waiting(false);
                info.disconnected();
            }
            self.queue.retain(|peer| *peer != result.public_key);
            self.refresh_local_hint_expiry();
            tracing::warn!(
                "original local candidate cleanup unresolved; local hint admission retained"
            );
            self.schedule_retry(result.public_key);
            self.attempt_connections(connect_result_tx);
            self.check_flush_waiters();
            return;
        }
        let stale_local = result.local_revision.is_some_and(|revision| {
            self.peers
                .get(&result.public_key)
                .and_then(PeerInfo::local_hint)
                .is_none_or(|hint| hint.revision != revision)
        });
        if result.network_generation != self.network_generation || self.suspended || stale_local {
            if let Ok((conn, _runtime)) = result.result {
                conn.transport_control().destroy();
            }
            // A handover invalidates the route, not the peer. Release the old
            // reservation and retry wanted peers without charging a failure.
            let pk = result.public_key;
            if !self.suspended
                && !self.connections.has(&pk)
                && let Some(info) = self.peers.get_mut(&pk)
            {
                if stale_local && info.local_hint().is_some() {
                    info.reset();
                    info.set_waiting(false);
                }
                let wanted = info.explicit
                    || info.local_hint().is_some()
                    || info
                        .topics
                        .iter()
                        .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
                if wanted && info.update_priority() {
                    info.queued = true;
                    info.queued_from_local_only = !(info.explicit
                        || info.topics.iter().any(|topic| {
                            self.topics.get(topic).is_some_and(|state| state.is_client)
                        }));
                    if !self.queue.contains(&pk) {
                        self.queue.push(pk);
                    }
                }
            }
            self.gc_peers();
            self.attempt_connections(connect_result_tx);
            self.check_flush_waiters();
            return;
        }

        match result.result {
            Ok((mut conn, runtime)) => {
                let pk = result.public_key;

                // Hyperswarm's deterministic tie-break prefers the connection
                // whose initiator is the lexicographically larger public key.
                let control = conn.transport_control();
                let keep_alive = conn.keep_alive_handle();
                let Some(connection_id) =
                    self.reserve_connection_slot(pk, true, true, Some(control), Some(keep_alive))
                else {
                    tracing::debug!(pk = %short_hex(&pk), "dedup: keeping existing");
                    conn.transport_control().destroy();
                    self.attempt_connections(connect_result_tx);
                    self.check_flush_waiters();
                    return;
                };
                self.client_connections += 1;
                self.stats.connects.client.opened =
                    self.stats.connects.client.opened.saturating_add(1);
                self.stats.updates = self.stats.updates.saturating_add(1);

                let topics = if let Some(info) = self.peers.get_mut(&pk) {
                    info.client = true;
                    info.connected();
                    info.topics.clone()
                } else {
                    vec![]
                };

                self.watch_connection_close(&mut conn, pk, connection_id, true);
                let delivery_control = conn.transport_control();
                let swarm_conn = SwarmConnection {
                    peer: conn,
                    is_initiator: true,
                    topics,
                    _runtime: runtime,
                };
                if self.conn_tx.try_send(swarm_conn).is_err() {
                    delivery_control.destroy();
                    tracing::warn!("connection channel unavailable; dropping connection");
                }
            }
            Err(e) => {
                self.stats.connects.client.closed =
                    self.stats.connects.client.closed.saturating_add(1);
                self.stats.updates = self.stats.updates.saturating_add(1);
                tracing::debug!(pk = %short_hex(&result.public_key), err = %e, "connect failed");
                let force_relaying = has_relay_config(&self.config) && should_force_relaying(&e);
                if let Some(info) = self.peers.get_mut(&result.public_key) {
                    if force_relaying {
                        info.force_relaying = true;
                        // Hyperswarm resets attempts before the close path so
                        // the forced-relay retry starts from the fast tiers.
                        info.attempts = 0;
                    }
                    info.disconnected();
                }
                self.schedule_retry(result.public_key);
                self.gc_peers();
            }
        }

        self.attempt_connections(connect_result_tx);
        self.check_flush_waiters();
    }

    fn watch_connection_close(
        &self,
        conn: &mut PeerConnection,
        public_key: [u8; 32],
        connection_id: u64,
        is_initiator: bool,
    ) {
        let Some(close_rx) = conn.take_close_signal() else {
            return;
        };
        let event_tx = self.connection_event_tx.clone();
        tokio::spawn(async move {
            let _ = close_rx.await;
            let _ = event_tx
                .send(ConnectionEvent::Closed {
                    public_key,
                    connection_id,
                    is_initiator,
                })
                .await;
        });
    }

    fn handle_connection_event(
        &mut self,
        event: ConnectionEvent,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) {
        match event {
            ConnectionEvent::ServerOpened {
                public_key,
                control,
                keep_alive,
                accepted_tx,
            } => {
                if !self.can_accept_server_connection(&public_key) {
                    control.destroy();
                    let _ = accepted_tx.send(None);
                    return;
                }
                // The candidate transport is fully materialized at this point.
                // Only now arbitrate duplicates and, if it wins, replace the
                // active connection. This avoids destroying a healthy stream
                // because a preferred candidate later fails during UDX,
                // relay, or SecretStream establishment.
                let cleanup_control = control.clone();
                let Some(connection_id) = self.reserve_connection_slot(
                    public_key,
                    false,
                    true,
                    Some(control),
                    Some(keep_alive),
                ) else {
                    cleanup_control.destroy();
                    let _ = accepted_tx.send(None);
                    return;
                };
                let topics = if let Some(info) = self.peers.get_mut(&public_key) {
                    // Hyperswarm only marks client-opened connections as
                    // `proven`. A server-side accept merely changes the role
                    // and clears stale relay hints; rediscovery can populate
                    // fresh hints later.
                    info.client = false;
                    info.relay_addresses.clear();
                    info.topics.clone()
                } else {
                    let mut info = PeerInfo::new(public_key, Vec::new());
                    info.client = false;
                    self.peers.insert(public_key, info);
                    Vec::new()
                };
                if accepted_tx.send(Some((connection_id, topics))).is_err() {
                    self.connections.remove_if_id(&public_key, connection_id);
                    cleanup_control.destroy();
                    self.gc_peers();
                    return;
                }
                self.server_connections += 1;
                self.stats.connects.server.opened =
                    self.stats.connects.server.opened.saturating_add(1);
                self.stats.updates = self.stats.updates.saturating_add(1);
            }
            ConnectionEvent::Closed {
                public_key,
                connection_id,
                is_initiator,
            } => {
                if !self.connections.remove_if_id(&public_key, connection_id) {
                    return;
                }
                self.network_probes.remove(&connection_id);
                if is_initiator {
                    self.client_connections = self.client_connections.saturating_sub(1);
                    self.stats.connects.client.closed =
                        self.stats.connects.client.closed.saturating_add(1);
                    self.stats.updates = self.stats.updates.saturating_add(1);
                    if let Some(info) = self.peers.get_mut(&public_key) {
                        info.disconnected();
                    }
                    self.schedule_retry(public_key);
                } else {
                    self.server_connections = self.server_connections.saturating_sub(1);
                    self.stats.connects.server.closed =
                        self.stats.connects.server.closed.saturating_add(1);
                    self.stats.updates = self.stats.updates.saturating_add(1);
                    if self
                        .peers
                        .get(&public_key)
                        .is_some_and(|info| info.local_hint().is_some())
                    {
                        self.schedule_retry(public_key);
                    }
                }
                self.gc_peers();
                self.attempt_connections(connect_result_tx);
                self.check_flush_waiters();
            }
        }
    }

    fn schedule_retry(&mut self, pk: [u8; 32]) {
        let Some(info) = self.peers.get_mut(&pk) else {
            return;
        };
        let wanted = info.explicit
            || info.local_hint().is_some()
            || info
                .topics
                .iter()
                .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
        if !wanted {
            info.set_waiting(false);
            return;
        }

        let Some(delay) = retry_delay(info, &self.config.retry_delays) else {
            info.set_waiting(false);
            return;
        };
        let token = info.begin_retry();
        let event_tx = self.discovery_event_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx
                .send(DiscoveryEvent::RetryReady {
                    public_key: pk,
                    token,
                })
                .await;
        });
    }

    async fn nat_firewall(&mut self) -> u64 {
        if self.config.legacy_firewall != FIREWALL_UNKNOWN {
            self.config.legacy_firewall
        } else {
            self.dht.firewalled().await.unwrap_or(FIREWALL_UNKNOWN)
        }
    }

    async fn handshake_firewall(&mut self) -> u64 {
        let has_remote_address = self.dht.remote_address().await.ok().flatten().is_some();
        server_advertised_firewall(self.config.legacy_firewall, has_remote_address)
    }

    async fn handle_server_event(&mut self, event: ServerEvent) {
        match event {
            ServerEvent::PeerHandshake {
                msg,
                from,
                peer_address,
                target: _,
                reply_tx,
            } => {
                self.handle_server_handshake(msg, from, peer_address, None, reply_tx)
                    .await;
            }
            ServerEvent::PeerHandshakeOnSocket {
                msg,
                from,
                peer_address,
                target: _,
                socket,
                reply_tx,
            } => {
                self.handle_server_handshake(msg, from, peer_address, Some(socket), reply_tx)
                    .await;
            }
            ServerEvent::PeerHolepunch {
                msg,
                from,
                peer_address,
                target: _,
                reply_tx,
            } => {
                let is_server_relay = self
                    .dht
                    .current_relays()
                    .iter()
                    .any(|relay| relay.relay_address == from);
                self.handle_peer_holepunch(msg, peer_address, is_server_relay, reply_tx)
                    .await;
            }
            ServerEvent::PeerHolepunchOnSocket {
                msg,
                from,
                peer_address,
                target: _,
                socket: _,
                reply_tx,
            } => {
                let is_server_relay = self
                    .dht
                    .current_relays()
                    .iter()
                    .any(|relay| relay.relay_address == from);
                self.handle_peer_holepunch(msg, peer_address, is_server_relay, reply_tx)
                    .await;
            }
            _ => {}
        }
    }

    async fn handle_server_handshake(
        &mut self,
        msg: HandshakeMessage,
        from: Ipv4Peer,
        peer_address: Option<Ipv4Peer>,
        request_socket: Option<UdxSocket>,
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    ) {
        let is_forwarded = peer_address.is_some();

        let handshake = match self
            .server_engine
            .begin_handshake(&msg, &from, peer_address.as_ref())
        {
            Ok(handshake) => handshake,
            Err(e) => {
                tracing::debug!(err = %e, "server handshake: noise recv failed");
                let _ = reply_tx.send(None);
                return;
            }
        };
        let initial_client_address = handshake.client_address().clone();
        let remote_payload = handshake.remote_payload().clone();
        let remote_noise_pk = handshake.remote_public_key();
        let reply_error = handshake.protocol_error();
        let local_stream_id = handshake.local_stream_id();

        if is_forwarded {
            tracing::debug!(
                relay = %format!("{}:{}", from.host, from.port),
                peer = %format!("{}:{}", initial_client_address.host, initial_client_address.port),
                "server handshake: forwarded — dialing peer_address"
            );
        }

        let remote_pk = remote_noise_pk;
        let already_banned = self.peers.get(&remote_pk).is_some_and(|info| info.banned);
        let firewalled = remote_pk == self.key_pair.public_key
            || already_banned
            || self
                .config
                .peer_firewall
                .as_ref()
                .is_some_and(|firewall| firewall(&remote_pk, Some(&remote_payload)));
        if firewalled {
            if remote_pk != self.key_pair.public_key && !already_banned {
                if let Some(info) = self.peers.get_mut(&remote_pk) {
                    info.banned = true;
                } else {
                    let mut info = PeerInfo::new(remote_pk, Vec::new());
                    info.banned = true;
                    self.peers.insert(remote_pk, info);
                }
                self.stats.banned_peers = self.stats.banned_peers.saturating_add(1);
                self.cache_firewall_ban(remote_pk);
            }
            let _ = reply_tx.send(None);
            return;
        }

        let client_address = initial_client_address;
        let nat_firewall = self.nat_firewall().await;
        let reply_firewall = self.handshake_firewall().await;

        // Hyperswarm's static `relayThrough` selector returns the configured
        // relay on the server side only when the DHT is randomized. A remote
        // peer's explicit relayThrough request is handled separately below.
        let selected_local_relay =
            select_configured_relay(&self.config, false, nat_firewall, &self.dht);
        let (relay_token, relay_through_info) = if let Some(relay_pk) = selected_local_relay {
            let token: [u8; 32] = rand::random();
            let info = RelayThroughInfo {
                version: 1,
                public_key: relay_pk,
                token,
            };
            (Some(token), Some(info))
        } else {
            (None, None)
        };

        // HyperDHT stages a punch-capable raw stream whenever the server
        // lacks a public remote address, even while NAT analysis is still
        // UNKNOWN. Relay-through remains concurrent with this listener so a
        // live relayed connection can migrate onto the direct punched route.
        let attempt_holepunch = reply_error == ERROR_NONE
            && is_forwarded
            && should_attempt_passive_holepunch(
                reply_firewall,
                relay_through_info.is_some(),
                remote_payload.relay_through.is_some(),
            );

        // Try to stage the passive Holepuncher up front so the reply we
        // send in this handshake can advertise the puncher's bound port
        // and the holepunch session id. If staging fails, fall back to a
        // reply with `holepunch: None` (the existing direct path); a
        // genuinely firewalled receiver will then time out and retry via
        // discovery rather than getting stuck on a broken half-state.
        let holepunch_setup = if attempt_holepunch {
            let Some(remote_udx) = remote_payload.udx.as_ref() else {
                tracing::debug!(peer = ?remote_pk, "server handshake passed protocol validation without UDX metadata");
                let _ = reply_tx.send(None);
                return;
            };
            match self
                .server_engine
                .stage_passive_holepunch_with_relay_fallback(
                    remote_pk,
                    remote_payload.firewall,
                    local_stream_id,
                    remote_udx,
                    relay_through_info.is_some() || remote_payload.relay_through.is_some(),
                    self.passive_hp_event_tx.clone(),
                )
                .await
            {
                Ok(id) => Some(id),
                Err(e) => {
                    tracing::debug!(err = %e, "passive holepunch setup failed; sending direct-path reply");
                    None
                }
            }
        } else {
            None
        };

        // Direct/relay establishment continues after the handshake reply and
        // can block on transport setup. Keep that post-handshake task fan-out
        // finite. A failed passive-holepunch setup falls back to this lane, so
        // admission is based on the actual staged result rather than intent.
        let mut server_establishment_permit =
            if reply_error == ERROR_NONE && holepunch_setup.is_none() {
                match Arc::clone(&self.server_establishment_slots).try_acquire_owned() {
                    Ok(permit) => Some(permit),
                    Err(_) => {
                        let _ = reply_tx.send(None);
                        return;
                    }
                }
            } else {
                None
            };

        // `addresses4` is the LAN shortcut advertised by HyperDHT's server,
        // not the holepunch socket. Node derives these addresses from
        // `dht.io.serverSocket`, and the client probes them with a DHT ping.
        // Advertising the puncher's port makes that ping target a socket
        // that does not speak DHT and breaks same-LAN connection upgrades.
        let share_local_address = true;
        let addresses4 = self
            .server_engine
            .server_noise_addresses4(self.local_port, share_local_address)
            .await;

        let holepunch_info = holepunch_setup.map(|id| {
            let relays = self.dht.current_relays();
            HolepunchInfo { id, relays }
        });

        let server_relay_addresses = self.dht.current_relay_addresses();

        let reply_payload = NoisePayload {
            version: 1,
            error: reply_error,
            firewall: reply_firewall,
            holepunch: holepunch_info,
            addresses4,
            addresses6: vec![],
            udx: Some(UdxInfo {
                version: 1,
                reusable_socket: self.config.reusable_socket,
                id: if reply_error == ERROR_NONE {
                    u64::from(local_stream_id)
                } else {
                    0
                },
                seq: 0,
            }),
            secret_stream: Some(SecretStreamInfo { version: 1 }),
            relay_through: relay_through_info,
            relay_addresses: (!server_relay_addresses.is_empty()).then_some(server_relay_addresses),
        };

        let (reply_bytes, nw_result) =
            match handshake.finish_with_local_policy(&reply_payload, share_local_address) {
                Ok(result) => result,
                Err(e) => {
                    tracing::debug!(err = %e, "server handshake: noise reply failed");
                    if let Some(id) = holepunch_setup {
                        self.server_engine.remove_passive_holepunch(id);
                    }
                    let _ = reply_tx.send(None);
                    return;
                }
            };

        if let Some(id) = holepunch_setup {
            // HyperDHT's server sets `replyFromPuncher` when the reply
            // stages a passive puncher. For routed handshakes this makes
            // the FROM_SERVER leg originate from the punch socket, so the
            // FE-holder reports the server's actual punch address back to
            // the client. Direct replies use the same socket override.
            self.server_engine
                .set_passive_handshake_reply_socket(id, &reply_bytes);
        }
        if let Err(unsent) = reply_tx.send(Some(reply_bytes))
            && let Some(reply_value) = unsent.as_ref()
        {
            self.server_engine.clear_reply_socket(reply_value);
        }

        if reply_error != ERROR_NONE {
            return;
        }

        let relay_request = select_server_relay_request(
            self.config.relay_through,
            relay_token,
            self.config.relay_address,
            remote_payload.relay_through.as_ref(),
            remote_payload.relay_addresses.as_deref(),
        );

        // A firewalled server keeps the punch listener alive even when a relay
        // was selected. If the relay wins first, RelayReady delivers that
        // connection while the listener continues waiting for a direct route.
        // If the direct punch wins first, the later relay candidate is simply
        // discarded. Both paths use the stream ID advertised above.
        if let Some(holepunch_id) = holepunch_setup {
            let relay_stream_id = local_stream_id;
            let relay_noise = nw_result.clone();
            if let Err(err) = self
                .server_engine
                .commit_passive_holepunch(holepunch_id, &nw_result)
            {
                tracing::debug!(%err, id = holepunch_id, "passive holepunch commit failed");
                self.server_engine.remove_passive_holepunch(holepunch_id);
                return;
            }

            if let Some(relay_request) = relay_request.clone() {
                let relay_fut = self.server_engine.establish_relay_connection(
                    relay_request.public_key,
                    relay_request.direct_address,
                    relay_request.address_hints,
                    relay_request.token,
                    relay_request.is_initiator,
                    relay_noise,
                    relay_stream_id,
                );
                let event_tx = self.passive_hp_event_tx.clone();
                self.server_establishments.spawn(async move {
                    match relay_fut.await {
                        Ok((conn, runtime)) => {
                            if let Err(err) = event_tx.send(ServerRouteEvent::RelayReady {
                                id: holepunch_id,
                                conn,
                                runtime,
                            }) && let ServerRouteEvent::RelayReady { conn, .. } = err.0
                            {
                                conn.transport_control().destroy();
                            }
                        }
                        Err(err) => {
                            tracing::debug!(%err, id = holepunch_id, "server relay candidate failed; direct punch remains active");
                        }
                    }
                });
            }
            return;
        }

        let remote_udx = match remote_payload.udx {
            Some(u) => u,
            None => {
                tracing::debug!("server: no UDX info in handshake");
                return;
            }
        };

        // Do not reserve/replace the active slot yet. The server candidate
        // must first finish transport and SecretStream establishment. The
        // actor arbitrates it in `ConnectionEvent::ServerOpened` once the
        // candidate is actually usable.
        let conn_tx = self.conn_tx.clone();
        let connection_event_tx = self.connection_event_tx.clone();

        if let Some(relay_request) = relay_request {
            let Some(establishment_permit) = server_establishment_permit.take() else {
                tracing::warn!(
                    peer = ?remote_pk,
                    "server handshake reached relay establishment without reserved capacity"
                );
                return;
            };
            let relay_fut = self.server_engine.establish_relay_connection(
                relay_request.public_key,
                relay_request.direct_address,
                relay_request.address_hints,
                relay_request.token,
                relay_request.is_initiator,
                nw_result,
                local_stream_id,
            );
            self.server_establishments.spawn(async move {
                let _establishment_permit = establishment_permit;
                match relay_fut.await {
                    Ok((mut conn, runtime)) => {
                        let (accepted_tx, accepted_rx) = oneshot::channel();
                        if connection_event_tx
                            .send(ConnectionEvent::ServerOpened {
                                public_key: remote_pk,
                                control: conn.transport_control(),
                                keep_alive: conn.keep_alive_handle(),
                                accepted_tx,
                            })
                            .await
                            .is_err()
                        {
                            conn.transport_control().destroy();
                            return;
                        }
                        let (connection_id, topics) = match accepted_rx.await {
                            Ok(Some(accepted)) => accepted,
                            _ => {
                                conn.transport_control().destroy();
                                return;
                            }
                        };
                        if let Some(close_rx) = conn.take_close_signal() {
                            let event_tx = connection_event_tx.clone();
                            tokio::spawn(async move {
                                let _ = close_rx.await;
                                let _ = event_tx
                                    .send(ConnectionEvent::Closed {
                                        public_key: remote_pk,
                                        connection_id,
                                        is_initiator: false,
                                    })
                                    .await;
                            });
                        }
                        let delivery_control = conn.transport_control();
                        let swarm_conn = SwarmConnection {
                            peer: conn,
                            is_initiator: false,
                            topics,
                            _runtime: runtime,
                        };
                        if conn_tx.try_send(swarm_conn).is_err() {
                            delivery_control.destroy();
                            tracing::warn!("connection channel unavailable; dropping connection");
                        }
                    }
                    Err(e) => {
                        tracing::debug!(err = %e, "server: relay connection failed");
                    }
                }
            });
        } else {
            let Some(establishment_permit) = server_establishment_permit.take() else {
                tracing::warn!(
                    peer = ?remote_pk,
                    "server handshake reached relay establishment without reserved capacity"
                );
                return;
            };
            let connection_event_tx = self.connection_event_tx.clone();
            let reusable_socket = self.config.reusable_socket && remote_udx.reusable_socket;
            let direct_fut: DirectConnectionFuture<'_> = match request_socket {
                Some(socket) => Box::pin(self.server_engine.establish_direct_connection_on_socket(
                    socket,
                    local_stream_id,
                    remote_udx,
                    client_address,
                    nw_result,
                    reusable_socket,
                )),
                None => Box::pin(self.server_engine.establish_direct_connection(
                    local_stream_id,
                    remote_udx,
                    client_address,
                    nw_result,
                    reusable_socket,
                )),
            };
            self.server_establishments.spawn(async move {
                let _establishment_permit = establishment_permit;
                match direct_fut.await {
                    Ok((mut conn, runtime)) => {
                        let (accepted_tx, accepted_rx) = oneshot::channel();
                        if connection_event_tx
                            .send(ConnectionEvent::ServerOpened {
                                public_key: remote_pk,
                                control: conn.transport_control(),
                                keep_alive: conn.keep_alive_handle(),
                                accepted_tx,
                            })
                            .await
                            .is_err()
                        {
                            conn.transport_control().destroy();
                            return;
                        }
                        let (connection_id, topics) = match accepted_rx.await {
                            Ok(Some(accepted)) => accepted,
                            _ => {
                                conn.transport_control().destroy();
                                return;
                            }
                        };
                        if let Some(close_rx) = conn.take_close_signal() {
                            let event_tx = connection_event_tx.clone();
                            tokio::spawn(async move {
                                let _ = close_rx.await;
                                let _ = event_tx
                                    .send(ConnectionEvent::Closed {
                                        public_key: remote_pk,
                                        connection_id,
                                        is_initiator: false,
                                    })
                                    .await;
                            });
                        }
                        let delivery_control = conn.transport_control();
                        let swarm_conn = SwarmConnection {
                            peer: conn,
                            is_initiator: false,
                            topics,
                            _runtime: runtime,
                        };
                        if conn_tx.try_send(swarm_conn).is_err() {
                            delivery_control.destroy();
                            tracing::warn!("connection channel unavailable; dropping connection");
                        }
                    }
                    Err(e) => {
                        tracing::debug!(err = %e, "server: stream establishment failed");
                    }
                }
            });
        }
    }

    fn all_topics_refreshed(&self) -> bool {
        self.topics.values().all(|t| t.refreshed)
    }

    fn is_flushed(&self) -> bool {
        hyperswarm_flush_ready(
            self.all_topics_refreshed(),
            self.active_connects,
            self.within_max_peers(),
            self.client_connections,
            self.config.max_client_connections,
            self.queue.is_empty(),
        )
    }

    fn check_flush_waiters(&mut self) {
        if self.is_flushed() {
            for waiter in self.flush_waiters.drain(..) {
                let _ = waiter.send(Ok(()));
            }
        }
    }

    async fn handle_peer_holepunch(
        &mut self,
        msg: HolepunchMessage,
        peer_address: Ipv4Peer,
        is_server_relay: bool,
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    ) {
        let reply = match self
            .server_engine
            .handle_passive_holepunch(
                &msg,
                &peer_address,
                is_server_relay,
                self.passive_hp_event_tx.clone(),
            )
            .await
        {
            Ok(reply) => reply,
            Err(err) => {
                tracing::debug!(id = msg.id, %err, "peer holepunch handling failed");
                None
            }
        };

        if let Err(unsent) = reply_tx.send(reply)
            && let Some(reply_value) = unsent.as_ref()
        {
            self.server_engine.clear_reply_socket(reply_value);
        }
    }

    fn prepare_server_connection(
        &mut self,
        remote_pk: [u8; 32],
        control: libudx::UdxStreamControl,
        keep_alive: SecretStreamKeepAlive,
    ) -> Option<(u64, Vec<[u8; 32]>)> {
        if !self.can_accept_server_connection(&remote_pk) {
            control.destroy();
            return None;
        }

        let cleanup_control = control.clone();
        let Some(connection_id) =
            self.reserve_connection_slot(remote_pk, false, true, Some(control), Some(keep_alive))
        else {
            cleanup_control.destroy();
            return None;
        };

        let topics = if let Some(info) = self.peers.get_mut(&remote_pk) {
            info.client = false;
            info.relay_addresses.clear();
            info.topics.clone()
        } else {
            let mut info = PeerInfo::new(remote_pk, Vec::new());
            info.client = false;
            self.peers.insert(remote_pk, info);
            Vec::new()
        };

        self.server_connections += 1;
        self.stats.connects.server.opened = self.stats.connects.server.opened.saturating_add(1);
        self.stats.updates = self.stats.updates.saturating_add(1);
        Some((connection_id, topics))
    }

    async fn handle_passive_holepunch_event(&mut self, event: ServerRouteEvent) {
        match event {
            ServerRouteEvent::RelayReady {
                id,
                mut conn,
                runtime,
            } => {
                let Some(remote_pk) = self.server_engine.passive_holepunch_peer(id) else {
                    conn.transport_control().destroy();
                    return;
                };
                if conn.relay_handle().is_none() {
                    conn.transport_control().destroy();
                    self.server_engine.remove_passive_holepunch(id);
                    return;
                }

                let control = conn.transport_control();
                let keep_alive = conn.keep_alive_handle();
                let Some((connection_id, topics)) =
                    self.prepare_server_connection(remote_pk, control.clone(), keep_alive)
                else {
                    self.server_engine.remove_passive_holepunch(id);
                    return;
                };

                let accepted = self.server_engine.accept_relay_candidate(
                    id,
                    &conn,
                    self.passive_hp_event_tx.clone(),
                );
                if !matches!(accepted, Ok(true)) {
                    if let Err(err) = accepted {
                        tracing::debug!(id, %err, "failed to install relay candidate");
                    }
                    self.connections.remove_if_id(&remote_pk, connection_id);
                    self.server_connections = self.server_connections.saturating_sub(1);
                    self.stats.connects.server.opened =
                        self.stats.connects.server.opened.saturating_sub(1);
                    self.stats.updates = self.stats.updates.saturating_add(1);
                    control.destroy();
                    self.server_engine.remove_passive_holepunch(id);
                    self.gc_peers();
                    return;
                }

                self.watch_connection_close(&mut conn, remote_pk, connection_id, false);
                let delivery_control = conn.transport_control();
                let swarm_conn = SwarmConnection {
                    peer: conn,
                    is_initiator: false,
                    topics,
                    _runtime: runtime,
                };
                if self.conn_tx.try_send(swarm_conn).is_err() {
                    delivery_control.destroy();
                    self.server_engine.remove_passive_holepunch(id);
                    tracing::warn!("connection channel unavailable; dropping connection");
                }
            }
            ServerRouteEvent::Upgraded { id } => {
                if let Some(remote_pk) = self.server_engine.remove_passive_holepunch(id) {
                    tracing::debug!(
                        id,
                        pk = %short_hex(&remote_pk),
                        "server relay connection upgraded to direct UDX"
                    );
                }
            }
            ServerRouteEvent::DirectReady { id, addr, path } => {
                let resolved = self
                    .server_engine
                    .resolve_direct_candidate(
                        id,
                        addr,
                        path,
                        self.config.reusable_socket,
                        self.passive_hp_event_tx.clone(),
                    )
                    .await;
                let Some((remote_pk, mut conn, runtime)) = (match resolved {
                    Ok(result) => result,
                    Err(err) => {
                        tracing::debug!(id, ?path, %err, "passive direct route failed");
                        self.server_engine.remove_passive_holepunch(id);
                        return;
                    }
                }) else {
                    return;
                };

                tracing::debug!(
                    id,
                    pk = %short_hex(&remote_pk),
                    ?addr,
                    ?path,
                    "passive direct route landed"
                );
                let control = conn.transport_control();
                let keep_alive = conn.keep_alive_handle();
                let Some((connection_id, topics)) =
                    self.prepare_server_connection(remote_pk, control, keep_alive)
                else {
                    return;
                };

                self.watch_connection_close(&mut conn, remote_pk, connection_id, false);
                let delivery_control = conn.transport_control();
                let swarm_conn = SwarmConnection {
                    peer: conn,
                    is_initiator: false,
                    topics,
                    _runtime: runtime,
                };
                if self.conn_tx.try_send(swarm_conn).is_err() {
                    delivery_control.destroy();
                    tracing::warn!("connection channel unavailable; dropping connection");
                }
            }
            ServerRouteEvent::Abort { id } => {
                if let Some(remote_pk) = self.server_engine.remove_passive_holepunch(id) {
                    tracing::warn!(
                        id,
                        pk = %short_hex(&remote_pk),
                        "passive holepunch stopped"
                    );
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peeroxide_dht::hyperdht_messages::FIREWALL_CONSISTENT;
    use peeroxide_dht::rpc::DhtConfig;

    #[test]
    fn network_notifications_remain_fresh_after_suspend_epochs() {
        let mut observed = 1;
        let mut dial_epoch = 7; // Initial epoch plus six suspension cycles.
        assert!(accept_network_notification(
            2,
            &mut observed,
            &mut dial_epoch
        ));
        assert_eq!((observed, dial_epoch), (2, 8));
        assert!(!accept_network_notification(
            2,
            &mut observed,
            &mut dial_epoch
        ));
        assert!(!accept_network_notification(
            1,
            &mut observed,
            &mut dial_epoch
        ));
        assert!(accept_network_notification(
            3,
            &mut observed,
            &mut dial_epoch
        ));
        assert_eq!((observed, dial_epoch), (3, 9));
    }

    fn offline_swarm_config() -> SwarmConfig {
        let mut config = SwarmConfig::default();
        config.dht.dht = DhtConfig::default();
        config.dht.network_watch_interval = None;
        config
    }

    // No public bootstrap, interface watcher, public routing, or actor loop:
    // tests deliberately control delivery of real local DHT dial completions.
    async fn lifecycle_test_actor() -> (
        SwarmActor,
        UdxRuntime,
        JoinHandle<Result<(), peeroxide_dht::hyperdht::HyperDhtError>>,
        AbortOwnedTaskOnDrop,
    ) {
        let mut config = offline_swarm_config();
        config.dht = HyperDhtConfig::isolated();
        config.dht.dht.host = "127.0.0.1".into();
        config.dht.dht.ephemeral = Some(true);
        config.dht.network_watch_interval = None;
        config.backoffs = Some([Duration::from_secs(3600); 4]);
        config.jitter = Duration::ZERO;
        let key_pair = KeyPair::generate();
        let runtime = UdxRuntime::new().unwrap();
        let (dht_join, dht, _server_events) =
            hyperdht::spawn(&runtime, config.dht.clone()).await.unwrap();
        let owner = AbortOwnedTaskOnDrop(Some(dht_join.abort_handle()));
        dht.bootstrapped().await.unwrap();
        let local_port = dht.local_port().await.unwrap();
        let server_event_target = hash(&key_pair.public_key);
        let server_engine = HyperDhtServerEngine::new_with_handshake_clear_wait(
            key_pair.clone(),
            &dht,
            &runtime,
            config.handshake_clear_wait,
        );
        let (conn_tx, _conn_rx) = mpsc::channel(config.max_peers.max(1));
        let (discovery_event_tx, _discovery_rx) = mpsc::channel(MAX_DISCOVERY_EVENT_BACKLOG);
        let (connection_event_tx, _connection_rx) = mpsc::channel(MAX_CONNECTION_EVENT_BACKLOG);
        let (passive_hp_event_tx, _passive_rx) = mpsc::unbounded_channel();
        let retry_delays = build_retry_delays(config.backoffs, config.jitter);
        let actor = SwarmActor {
            key_pair,
            dht,
            server_event_target,
            config: ActorConfig {
                max_peers: config.max_peers,
                max_parallel: config.max_parallel,
                max_client_connections: config.max_client_connections,
                max_server_connections: config.max_server_connections,
                retry_delays,
                peer_firewall: config.peer_firewall.clone(),
                legacy_firewall: config.firewall,
                relay_through: config.relay_through,
                relay_through_candidates: config.relay_through_candidates,
                relay_through_policy: config.relay_through_policy,
                relay_address: config.relay_address,
                local_connection: config.local_connection,
                reusable_socket: config.reusable_socket,
            },
            runtime_handle: runtime.handle(),
            // HyperDHT advertises LAN addresses on dht.io.serverSocket, whose
            // port is the DHT listen port even while outgoing traffic uses the
            // separate firewalled client socket.
            local_port,
            topics: HashMap::new(),
            legacy_topics: HashMap::new(),
            topic_sessions: HashMap::new(),
            topic_limits: HashMap::new(),
            discovery_event_tx,
            peers: HashMap::new(),
            firewall_bans: VecDeque::new(),
            connections: ConnectionSet::new(),
            network_probes: HashMap::new(),
            queue: Vec::new(),
            conn_tx,
            server_registered: false,
            listen_requested: false,
            listener_cancel_tx: None,
            listener_refresh_tx: None,
            listener_task: None,
            active_connects: 0,
            pending_connects: HashMap::new(),
            next_dial_id: 1,
            next_local_hint_expiry: None,
            client_connections: 0,
            server_connections: 0,
            stats: SwarmStats::default(),
            dht_destroyed: false,
            suspended: false,
            network_generation: 1,
            last_network_notification: 1,
            next_topic_generation: 1,
            next_discovery_session_id: 1,
            next_connection_id: 1,
            flush_waiters: Vec::new(),
            session_flush_waiters: HashMap::new(),
            connection_event_tx,
            server_engine,
            passive_hp_event_tx,
            server_establishment_slots: Arc::new(Semaphore::new(
                MAX_INFLIGHT_SERVER_ESTABLISHMENTS,
            )),
            server_establishments: tokio::task::JoinSet::new(),
            server_establishment_error: None,
        };
        (actor, runtime, dht_join, owner)
    }

    async fn stop_lifecycle_test_actor(
        actor: SwarmActor,
        runtime: UdxRuntime,
        dht_join: JoinHandle<Result<(), peeroxide_dht::hyperdht::HyperDhtError>>,
        _owner: AbortOwnedTaskOnDrop,
    ) {
        let dht = actor.dht.clone();
        drop(actor);
        dht.destroy().await.unwrap();
        dht_join.await.unwrap().unwrap();
        drop(runtime);
    }

    #[tokio::test]
    async fn local_hint_lane_preserves_dht_intent_and_stale_remove_cannot_cancel_newer() {
        let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
        let (tx, _rx) = mpsc::unbounded_channel();
        actor.config.max_parallel = 0;
        let peer = [45; 32];
        let ordinary = Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 20001,
        };
        let old = "127.0.0.1:30001".parse().unwrap();
        let new = "127.0.0.1:30002".parse().unwrap();
        let now = Instant::now();
        actor
            .do_join_peer(peer, vec![ordinary.clone()], &tx)
            .unwrap();
        actor
            .do_update_local_hint(peer, [1; 24], now + Duration::from_secs(40), vec![old], &tx)
            .unwrap();
        let previous = actor.peers[&peer].local_hint().unwrap().clone();
        actor
            .do_update_local_hint(peer, [2; 24], now + Duration::from_secs(60), vec![new], &tx)
            .unwrap();
        assert!(!previous.is_live());
        actor.do_remove_local_hint(peer, [1; 24]);
        assert_eq!(
            actor.peers[&peer].local_hint().unwrap().endpoints,
            vec![new]
        );
        assert_eq!(actor.peers[&peer].relay_addresses, vec![ordinary.clone()]);
        assert!(actor.peers[&peer].explicit);
        assert_eq!(actor.queue.iter().filter(|pk| **pk == peer).count(), 1);
        actor.expire_local_hints(now + Duration::from_secs(61));
        assert!(actor.peers[&peer].local_hint().is_none());
        assert_eq!(actor.peers[&peer].relay_addresses, vec![ordinary]);
        assert!(actor.peers[&peer].explicit);
        assert!(actor.next_local_hint_expiry.is_none());
        stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
    }

    #[tokio::test]
    async fn exact_network_notice_mismatch_cannot_install_hint_or_release_newer_dial() {
        let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
        let (tx, _rx) = mpsc::unbounded_channel();
        actor.config.max_parallel = 0;
        let peer = [50; 32];
        let expires = Instant::now() + Duration::from_secs(60);
        let endpoint: SocketAddrV4 = "127.0.0.1:33001".parse().unwrap();
        actor.do_network_changed(2, &tx).await.unwrap();
        assert_eq!(actor.last_network_notification, 2);
        actor
            .do_update_local_hint_at(Some(2), peer, [2; 24], expires, vec![endpoint], &tx)
            .unwrap();
        let generation = actor.network_generation;
        actor.pending_connects.insert(peer, (generation, 7));
        actor.active_connects = 1;
        let info = actor.peers.get_mut(&peer).unwrap();
        info.queued = false;
        info.connecting = true;
        for notice in [1, 3] {
            let result = actor.do_update_local_hint_at(
                Some(notice),
                peer,
                [9; 24],
                expires,
                vec![endpoint],
                &tx,
            );
            assert!(matches!(
                result,
                Err(SwarmError::LocalHintNetworkMismatch { observed: 2 })
            ));
            assert_eq!(actor.peers[&peer].local_hint().unwrap().revision, [2; 24]);
            assert_eq!(actor.pending_connects.get(&peer), Some(&(generation, 7)));
            assert_eq!(actor.active_connects, 1);
            assert!(actor.peers[&peer].connecting);
        }
        // Synthetic reservation is fixture bookkeeping only, not a transport.
        actor.pending_connects.clear();
        actor.active_connects = 0;
        stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
    }

    #[tokio::test]
    async fn queued_local_only_hint_expiry_never_creates_an_ordinary_dht_dial() {
        let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        actor.config.max_parallel = 0;
        let peer = [49; 32];
        actor
            .do_update_local_hint(
                peer,
                [1; 24],
                Instant::now() + Duration::from_millis(60),
                vec!["127.0.0.1:32001".parse().unwrap()],
                &tx,
            )
            .unwrap();
        assert!(actor.peers[&peer].queued_from_local_only);
        assert!(actor.queue.contains(&peer));
        tokio::time::sleep(Duration::from_millis(80)).await;
        // The normal actor expiry select branch is intentionally not polled.
        // Selection itself must enforce the existing hint's expiration.
        actor.config.max_parallel = 1;
        actor.attempt_connections(&tx);
        assert_eq!(actor.active_connects, 0);
        assert!(actor.pending_connects.is_empty());
        assert!(!actor.queue.contains(&peer));
        assert!(rx.try_recv().is_err());
        assert!(actor.next_local_hint_expiry.is_none());
        stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
    }

    #[tokio::test]
    async fn retired_dial_revision_and_old_result_cannot_release_newer_budget() {
        let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
        let (tx, _rx) = mpsc::unbounded_channel();
        actor.config.max_parallel = 0;
        let peer = [46; 32];
        let now = Instant::now();
        actor
            .do_update_local_hint(
                peer,
                [1; 24],
                now + Duration::from_secs(60),
                vec!["127.0.0.1:31001".parse().unwrap()],
                &tx,
            )
            .unwrap();
        // Exercise exact actor reservation bookkeeping, no fabricated success.
        let generation = actor.network_generation;
        actor.pending_connects.insert(peer, (generation, 4));
        actor.active_connects = 1;
        actor.queue.clear();
        let info = actor.peers.get_mut(&peer).unwrap();
        info.queued = false;
        info.connecting = true;
        actor
            .do_update_local_hint(
                peer,
                [2; 24],
                now + Duration::from_secs(60),
                vec!["127.0.0.1:31002".parse().unwrap()],
                &tx,
            )
            .unwrap();
        actor.handle_connect_result(
            ConnectAttemptResult {
                public_key: peer,
                network_generation: generation,
                dial_id: 3,
                local_revision: Some([1; 24]),
                local_cleanup_failed: false,
                result: Err(SwarmError::Destroyed),
            },
            &tx,
        );
        assert_eq!(actor.active_connects, 1);
        assert!(actor.peers[&peer].connecting);
        actor.handle_connect_result(
            ConnectAttemptResult {
                public_key: peer,
                network_generation: generation,
                dial_id: 4,
                local_revision: Some([1; 24]),
                local_cleanup_failed: false,
                result: Err(SwarmError::Destroyed),
            },
            &tx,
        );
        assert_eq!(actor.active_connects, 0);
        assert_eq!(actor.peers[&peer].local_hint().unwrap().revision, [2; 24]);
        assert!(actor.peers[&peer].queued);
        assert_eq!(actor.peers[&peer].attempts, 0);
        stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
    }

    #[tokio::test]
    async fn network_handover_releases_old_dials_and_retries_wanted_peers() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let peers = [[11; 32], [12; 32], [13; 32]];
            for pk in peers {
                actor.do_join_peer(pk, Vec::new(), &tx).unwrap();
            }
            assert_eq!(actor.active_connects, 3);
            let old_epoch = actor.network_generation;
            actor.do_network_changed(2, &tx).await.unwrap();
            assert_ne!(actor.network_generation, old_epoch);
            // Hold automatic replacement admission until all old completions
            // have been observed, so leaked reservations cannot hide in a sum.
            actor.config.max_parallel = 0;
            for _ in peers {
                let result = rx.recv().await.unwrap();
                assert_eq!(result.network_generation, old_epoch);
                assert!(result.result.is_err());
                actor.handle_connect_result(result, &tx);
            }
            assert_eq!(
                actor.active_connects, 0,
                "handover leaked dial reservations"
            );
            for pk in peers {
                let info = &actor.peers[&pk];
                assert!(!info.connecting);
                assert!(info.queued);
                assert_eq!(info.attempts, 0, "local handover is not a peer failure");
            }
            actor.config.max_parallel = 3;
            actor.attempt_connections(&tx);
            assert_eq!(actor.active_connects, 3);
            assert_eq!(actor.stats.connects.client.attempted, 6);
            for pk in peers {
                assert!(actor.peers[&pk].connecting);
            }
            // A duplicate late result cannot retire one of those new dials.
            actor.handle_connect_result(
                ConnectAttemptResult {
                    public_key: peers[0],
                    network_generation: old_epoch,
                    dial_id: 0,
                    local_revision: None,
                    local_cleanup_failed: false,
                    result: Err(SwarmError::Destroyed),
                },
                &tx,
            );
            assert_eq!(actor.active_connects, 3);
            assert!(actor.peers[&peers[0]].connecting);
            stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
        })
        .await
        .expect("isolated handover must complete without public discovery");
    }

    #[tokio::test]
    async fn late_pre_suspend_result_cannot_retire_resumed_dial() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let pk = [21; 32];
            actor.do_join_peer(pk, Vec::new(), &tx).unwrap();
            let old_result = rx.recv().await.unwrap();
            actor.do_suspend().await.unwrap();
            actor.do_resume(&tx).await.unwrap();
            assert_eq!(actor.active_connects, 1);
            assert!(actor.peers[&pk].connecting);
            actor.handle_connect_result(old_result, &tx);
            assert_eq!(actor.active_connects, 1);
            assert!(actor.peers[&pk].connecting);
            let current_result = rx.recv().await.unwrap();
            assert_eq!(current_result.network_generation, actor.network_generation);
            actor.handle_connect_result(current_result, &tx);
            assert_eq!(actor.active_connects, 0);
            assert!(!actor.peers[&pk].connecting);
            assert!(actor.peers[&pk].is_waiting());
            stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
        })
        .await
        .expect("isolated suspend/resume must complete");
    }

    #[tokio::test]
    async fn failed_dial_does_not_collect_another_discovered_dial() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut actor, runtime, dht_join, owner) = lifecycle_test_actor().await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let topic = [31; 32];
            actor.do_join(topic, false, true, None).await.unwrap();
            let generation = actor.topics[&topic].generation;
            let peers = [[32; 32], [33; 32]];
            for pk in peers {
                actor.handle_discovery_event(
                    DiscoveryEvent::PeerFound {
                        public_key: pk,
                        relay_addresses: Vec::new(),
                        topic,
                        generation,
                    },
                    &tx,
                );
            }
            actor
                .handle_discovery_event(DiscoveryEvent::RefreshComplete { topic, generation }, &tx);
            assert_eq!(actor.active_connects, 2);
            let first = rx.recv().await.unwrap();
            assert!(first.result.is_err());
            let second_pk = *peers.iter().find(|pk| **pk != first.public_key).unwrap();
            actor.handle_connect_result(first, &tx);
            let second = actor
                .peers
                .get(&second_pk)
                .expect("another peer's failure must not collect an in-flight dial");
            assert!(second.connecting);
            assert_eq!(second.topics, vec![topic]);
            let completion = rx.recv().await.unwrap();
            assert_eq!(completion.public_key, second_pk);
            actor.handle_connect_result(completion, &tx);
            let second = &actor.peers[&second_pk];
            assert!(!second.connecting);
            assert!(
                second.is_waiting(),
                "discovered peer must retain its retry route"
            );
            assert_eq!(second.attempts, 1);
            stop_lifecycle_test_actor(actor, runtime, dht_join, owner).await;
        })
        .await
        .expect("isolated concurrent dial failures must complete");
    }

    // Insert inside swarm.rs's private test module, after lifecycle_test_actor and
    // stop_lifecycle_test_actor from peeroxide-dial-lifecycle17n-proposal.
    // These are real loopback UDX + SecretStream transports with controlled actor
    // event order, not a timing-dependent public-DHT simultaneous-connect test.
    struct DuplicateTestEndpoint {
        stream: peeroxide_dht::secret_stream::SecretStream<libudx::UdxAsyncStream>,
        control: libudx::UdxStreamControl,
        _socket: libudx::UdxSocket,
    }

    async fn materialized_duplicate_test_pair(
        runtime_a: &UdxRuntime,
        runtime_b: &UdxRuntime,
        key_a: [u8; 32],
        key_b: [u8; 32],
        stream_id: u32,
        a_is_initiator: bool,
    ) -> (DuplicateTestEndpoint, DuplicateTestEndpoint) {
        use peeroxide_dht::secret_stream::SecretStream;

        let socket_a = runtime_a.create_socket().await.unwrap();
        let socket_b = runtime_b.create_socket().await.unwrap();
        socket_a.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        socket_b.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let stream_a = runtime_a.create_stream(stream_id).await.unwrap();
        let stream_b = runtime_b.create_stream(stream_id + 1).await.unwrap();
        stream_a
            .connect(
                &socket_a,
                stream_id + 1,
                socket_b.local_addr().await.unwrap(),
            )
            .await
            .unwrap();
        stream_b
            .connect(&socket_b, stream_id, socket_a.local_addr().await.unwrap())
            .await
            .unwrap();
        let control_a = stream_a.control();
        let control_b = stream_b.control();
        let (stream_a, stream_b) = tokio::try_join!(
            SecretStream::from_session(
                a_is_initiator,
                stream_a.into_async_stream(),
                [41; 32],
                [42; 32],
                [stream_id as u8; 64],
                key_b,
            ),
            SecretStream::from_session(
                !a_is_initiator,
                stream_b.into_async_stream(),
                [42; 32],
                [41; 32],
                [stream_id as u8; 64],
                key_a,
            ),
        )
        .unwrap();
        (
            DuplicateTestEndpoint {
                stream: stream_a,
                control: control_a,
                _socket: socket_a,
            },
            DuplicateTestEndpoint {
                stream: stream_b,
                control: control_b,
                _socket: socket_b,
            },
        )
    }

    fn admit_duplicate_test_endpoint(
        actor: &mut SwarmActor,
        endpoint: &mut DuplicateTestEndpoint,
    ) -> Option<u64> {
        let public_key = *endpoint.stream.remote_public_key();
        let is_initiator = endpoint.stream.is_initiator();
        let keep_alive = endpoint.stream.keep_alive_handle();
        if !is_initiator {
            // Exercise the actual materialized-inbound actor event, including its
            // destruction of a rejected candidate and server-open accounting.
            let (accepted_tx, mut accepted_rx) = oneshot::channel();
            let (connect_tx, _connect_rx) = mpsc::unbounded_channel();
            actor.handle_connection_event(
                ConnectionEvent::ServerOpened {
                    public_key,
                    control: endpoint.control.clone(),
                    keep_alive,
                    accepted_tx,
                },
                &connect_tx,
            );
            return accepted_rx.try_recv().unwrap().map(|(id, _)| id);
        }

        // The outbound dial is already materialized. Call the same production
        // reservation operation used by handle_connect_result, without inventing
        // a PeerConnection or running an unrelated discovery/retry actor loop.
        let admitted = actor.reserve_connection_slot(
            public_key,
            true,
            true,
            Some(endpoint.control.clone()),
            Some(keep_alive),
        );
        if admitted.is_some() {
            actor.client_connections += 1;
            actor.stats.connects.client.opened += 1;
        } else {
            endpoint.control.destroy();
        }
        admitted
    }

    async fn assert_duplicate_winner_exchanges_frames(
        a: &mut DuplicateTestEndpoint,
        b: &mut DuplicateTestEndpoint,
    ) {
        a.stream.write(b"surviving A to B").await.unwrap();
        assert_eq!(b.stream.read().await.unwrap().unwrap(), b"surviving A to B");
        b.stream.write(b"surviving B to A").await.unwrap();
        assert_eq!(a.stream.read().await.unwrap().unwrap(), b"surviving B to A");
    }

    #[tokio::test]
    async fn crossed_materialized_streams_keep_one_encrypted_connection() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let (mut actor_a, runtime_a, dht_a, owner_a) = lifecycle_test_actor().await;
            let (mut actor_b, runtime_b, dht_b, owner_b) = lifecycle_test_actor().await;
            let key_a = actor_a.key_pair.public_key;
            let key_b = actor_b.key_pair.public_key;
            let a_should_initiate = key_a > key_b;
            let (mut first_a, mut first_b) =
                materialized_duplicate_test_pair(&runtime_a, &runtime_b, key_a, key_b, 51, true)
                    .await;
            let (mut second_a, mut second_b) =
                materialized_duplicate_test_pair(&runtime_a, &runtime_b, key_a, key_b, 61, false)
                    .await;
            for endpoint in [&mut first_a, &mut first_b, &mut second_a, &mut second_b] {
                assert!(endpoint.control.raw_bytes_read() > 0);
                assert!(endpoint.control.raw_bytes_written() > 0);
                assert!(!endpoint.stream.keep_alive_handle().has_exchanged_frames());
            }

            // Both sides see the remote-initiated connection first. Only the ID
            // handshake has occurred, so those slots are not established-old peers.
            let old_a = admit_duplicate_test_endpoint(&mut actor_a, &mut second_a).unwrap();
            let old_b = admit_duplicate_test_endpoint(&mut actor_b, &mut first_b).unwrap();
            let outgoing_a = admit_duplicate_test_endpoint(&mut actor_a, &mut first_a);
            let outgoing_b = admit_duplicate_test_endpoint(&mut actor_b, &mut second_b);
            assert_eq!(outgoing_a.is_some(), a_should_initiate);
            assert_eq!(outgoing_b.is_some(), !a_should_initiate);
            assert_eq!(
                actor_a.connections.get(&key_b).unwrap().id,
                outgoing_a.unwrap_or(old_a)
            );
            assert_eq!(
                actor_b.connections.get(&key_a).unwrap().id,
                outgoing_b.unwrap_or(old_b)
            );
            if a_should_initiate {
                assert_duplicate_winner_exchanges_frames(&mut first_a, &mut first_b).await;
            } else {
                assert_duplicate_winner_exchanges_frames(&mut second_a, &mut second_b).await;
            }
            drop((first_a, first_b, second_a, second_b));
            stop_lifecycle_test_actor(actor_a, runtime_a, dht_a, owner_a).await;
            stop_lifecycle_test_actor(actor_b, runtime_b, dht_b, owner_b).await;
        })
        .await
        .expect("crossed local materialized streams must retain an encrypted winner");
    }

    #[tokio::test]
    async fn established_stream_allows_reconnect_against_initiator_preference() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let first = lifecycle_test_actor().await;
            let second = lifecycle_test_actor().await;
            let ((mut actor_a, runtime_a, dht_a, owner_a), (actor_b, runtime_b, dht_b, owner_b)) =
                if first.0.key_pair.public_key > second.0.key_pair.public_key {
                    (first, second)
                } else {
                    (second, first)
                };
            let key_a = actor_a.key_pair.public_key;
            let key_b = actor_b.key_pair.public_key;
            assert!(key_a > key_b);
            let old_role = true;
            let (mut old_a, mut old_b) = materialized_duplicate_test_pair(
                &runtime_a, &runtime_b, key_a, key_b, 71, old_role,
            )
            .await;
            let old_id = admit_duplicate_test_endpoint(&mut actor_a, &mut old_a).unwrap();
            assert_duplicate_winner_exchanges_frames(&mut old_a, &mut old_b).await;
            assert!(old_a.stream.keep_alive_handle().has_exchanged_frames());

            // The old transport is closed but its actor Closed event is still
            // queued. Preserve reconnect against the ordinary role preference
            // on actual stale-transport evidence, not on prior exchanged bytes.
            old_b.control.destroy();
            old_a.control.closed().await;
            assert!(old_a.control.is_closed());
            let (mut new_a, mut new_b) = materialized_duplicate_test_pair(
                &runtime_a, &runtime_b, key_a, key_b, 81, !old_role,
            )
            .await;
            let new_id = admit_duplicate_test_endpoint(&mut actor_a, &mut new_a)
                .expect("established stale mapping must allow the remote reconnect");
            assert_ne!(new_id, old_id);
            let (connect_tx, _connect_rx) = mpsc::unbounded_channel();
            actor_a.handle_connection_event(
                ConnectionEvent::Closed {
                    public_key: key_b,
                    connection_id: old_id,
                    is_initiator: old_role,
                },
                &connect_tx,
            );
            assert_eq!(actor_a.connections.get(&key_b).unwrap().id, new_id);
            assert_duplicate_winner_exchanges_frames(&mut new_a, &mut new_b).await;
            drop((old_a, old_b, new_a, new_b));
            stop_lifecycle_test_actor(actor_a, runtime_a, dht_a, owner_a).await;
            stop_lifecycle_test_actor(actor_b, runtime_b, dht_b, owner_b).await;
        })
        .await
        .expect("reconnect must replace an established mapping without losing its new stream");
    }

    #[tokio::test]
    async fn late_incoming_loser_preserves_live_authenticated_winner_at_both_ends() {
        tokio::time::timeout(Duration::from_secs(20), async {
            for incoming_first in [true, false] {
                let first = lifecycle_test_actor().await;
                let second = lifecycle_test_actor().await;
                let (
                    (mut actor_a, runtime_a, dht_a, owner_a),
                    (mut actor_b, runtime_b, dht_b, owner_b),
                ) = if first.0.key_pair.public_key > second.0.key_pair.public_key {
                    (first, second)
                } else {
                    (second, first)
                };
                let key_a = actor_a.key_pair.public_key;
                let key_b = actor_b.key_pair.public_key;
                let (mut winner_a, mut winner_b) = materialized_duplicate_test_pair(
                    &runtime_a, &runtime_b, key_a, key_b, 111, true,
                )
                .await;
                let (mut loser_a, mut loser_b) = materialized_duplicate_test_pair(
                    &runtime_a, &runtime_b, key_a, key_b, 121, false,
                )
                .await;
                let winner_a_id =
                    admit_duplicate_test_endpoint(&mut actor_a, &mut winner_a).unwrap();
                let winner_b_id =
                    admit_duplicate_test_endpoint(&mut actor_b, &mut winner_b).unwrap();
                assert_duplicate_winner_exchanges_frames(&mut winner_a, &mut winner_b).await;
                assert!(winner_a.stream.keep_alive_handle().has_exchanged_frames());
                assert!(winner_b.stream.keep_alive_handle().has_exchanged_frames());
                assert!(!winner_a.control.is_closed() && !winner_b.control.is_closed());
                assert!(!loser_a.control.is_closed() && !loser_b.control.is_closed());

                // Both authenticated candidates are already materialized. Process
                // the competing endpoint admissions in each order, including the
                // incoming event before its remote outgoing rejection can close it.
                if incoming_first {
                    assert!(admit_duplicate_test_endpoint(&mut actor_a, &mut loser_a).is_none());
                    assert!(admit_duplicate_test_endpoint(&mut actor_b, &mut loser_b).is_none());
                } else {
                    assert!(admit_duplicate_test_endpoint(&mut actor_b, &mut loser_b).is_none());
                    assert!(admit_duplicate_test_endpoint(&mut actor_a, &mut loser_a).is_none());
                }
                assert_eq!(actor_a.connections.get(&key_b).unwrap().id, winner_a_id);
                assert_eq!(actor_b.connections.get(&key_a).unwrap().id, winner_b_id);
                assert_duplicate_winner_exchanges_frames(&mut winner_a, &mut winner_b).await;
                drop((winner_a, winner_b, loser_a, loser_b));
                stop_lifecycle_test_actor(actor_a, runtime_a, dht_a, owner_a).await;
                stop_lifecycle_test_actor(actor_b, runtime_b, dht_b, owner_b).await;
            }
        })
        .await
        .expect("late incoming loser must not destroy a live authenticated winner");
    }

    #[tokio::test]
    async fn delayed_outgoing_loser_cannot_replace_established_winner() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let first = lifecycle_test_actor().await;
            let second = lifecycle_test_actor().await;
            let (
                (mut actor_a, runtime_a, dht_a, owner_a),
                (mut actor_b, runtime_b, dht_b, owner_b),
            ) = if first.0.key_pair.public_key > second.0.key_pair.public_key {
                (first, second)
            } else {
                (second, first)
            };
            let key_a = actor_a.key_pair.public_key;
            let key_b = actor_b.key_pair.public_key;
            assert!(key_a > key_b);
            let (mut first_a, mut first_b) =
                materialized_duplicate_test_pair(&runtime_a, &runtime_b, key_a, key_b, 91, true)
                    .await;
            let (second_a, mut second_b) =
                materialized_duplicate_test_pair(&runtime_a, &runtime_b, key_a, key_b, 101, false)
                    .await;
            // A's incoming ServerOpened for the second pair remains queued. Its
            // materialized counterpart stays open while B processes the first pair.
            let winner_b = admit_duplicate_test_endpoint(&mut actor_b, &mut first_b).unwrap();
            admit_duplicate_test_endpoint(&mut actor_a, &mut first_a).unwrap();

            // Only A processes its outgoing completion initially. Its preferred
            // stream and B's incoming stream now exchange actual encrypted frames.
            assert_duplicate_winner_exchanges_frames(&mut first_a, &mut first_b).await;
            assert!(first_b.stream.keep_alive_handle().has_exchanged_frames());
            // This outgoing candidate was created before the existing mapping and
            // remains live. The terminal-candidate guard cannot mask a missing
            // incoming-only restriction on established-stream replacement.
            assert!(!second_a.control.is_closed());
            assert!(!second_b.control.is_closed());
            assert!(admit_duplicate_test_endpoint(&mut actor_b, &mut second_b).is_none());
            assert_eq!(actor_b.connections.get(&key_a).unwrap().id, winner_b);
            assert_duplicate_winner_exchanges_frames(&mut first_a, &mut first_b).await;
            drop((first_a, first_b, second_a, second_b));
            stop_lifecycle_test_actor(actor_a, runtime_a, dht_a, owner_a).await;
            stop_lifecycle_test_actor(actor_b, runtime_b, dht_b, owner_b).await;
        })
        .await
        .expect("late outgoing materialization must not evict the established winner");
    }

    #[tokio::test]
    async fn closed_incoming_candidate_cannot_evict_established_stream() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let first = lifecycle_test_actor().await;
            let second = lifecycle_test_actor().await;
            let ((mut actor_a, runtime_a, dht_a, owner_a), (actor_b, runtime_b, dht_b, owner_b)) =
                if first.0.key_pair.public_key > second.0.key_pair.public_key {
                    (first, second)
                } else {
                    (second, first)
                };
            let key_a = actor_a.key_pair.public_key;
            let key_b = actor_b.key_pair.public_key;
            let (mut old_a, mut old_b) =
                materialized_duplicate_test_pair(&runtime_a, &runtime_b, key_a, key_b, 111, true)
                    .await;
            let old_id = admit_duplicate_test_endpoint(&mut actor_a, &mut old_a).unwrap();
            assert_duplicate_winner_exchanges_frames(&mut old_a, &mut old_b).await;
            assert!(old_a.stream.keep_alive_handle().has_exchanged_frames());
            let clients_before = actor_a.client_connections;
            let servers_before = actor_a.server_connections;
            let client_closed_before = actor_a.stats.connects.client.closed;
            let server_closed_before = actor_a.stats.connects.server.closed;

            let (mut candidate_a, candidate_b) =
                materialized_duplicate_test_pair(&runtime_a, &runtime_b, key_a, key_b, 121, false)
                    .await;
            // The real transport is materialized, but closes before its queued
            // ServerOpened event reaches the actor. Existing activity would make
            // this incoming reconnect eligible if terminal status were ignored.
            candidate_a.control.destroy();
            candidate_a.control.closed().await;
            assert!(candidate_a.control.is_closed());
            assert!(admit_duplicate_test_endpoint(&mut actor_a, &mut candidate_a).is_none());
            assert_eq!(actor_a.connections.get(&key_b).unwrap().id, old_id);
            assert_eq!(actor_a.client_connections, clients_before);
            assert_eq!(actor_a.server_connections, servers_before);
            assert_eq!(actor_a.stats.connects.client.closed, client_closed_before);
            assert_eq!(actor_a.stats.connects.server.closed, server_closed_before);
            assert_duplicate_winner_exchanges_frames(&mut old_a, &mut old_b).await;
            drop((old_a, old_b, candidate_a, candidate_b));
            stop_lifecycle_test_actor(actor_a, runtime_a, dht_a, owner_a).await;
            stop_lifecycle_test_actor(actor_b, runtime_b, dht_b, owner_b).await;
        })
        .await
        .expect("closed incoming materialization must preserve the established stream");
    }

    #[tokio::test]
    async fn cancelled_worker_join_aborts_its_extracted_task() {
        for poll_before_cancel in [false, true] {
            let task = tokio::spawn(std::future::pending::<()>());
            let abort = task.abort_handle();
            let mut join = Box::pin(join_owned_task(task));
            if poll_before_cancel {
                std::future::poll_fn(|cx| {
                    assert!(std::future::Future::poll(join.as_mut(), cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
            }
            drop(join);
            tokio::time::timeout(Duration::from_secs(2), async {
                while !abort.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cancelled worker join must not detach its extracted task");
        }
    }

    #[tokio::test]
    async fn aborting_swarm_owner_releases_its_private_dht_runtime() {
        let mut config = offline_swarm_config();
        config.dht.dht.host = "127.0.0.1".into();
        config.dht.network_watch_interval = Some(Duration::from_secs(3600));
        let (task, swarm, connections) = crate::spawn(config).await.unwrap();
        let runtime = swarm.dht().shared_runtime();
        let weak = Arc::downgrade(&runtime.handle());
        drop(runtime);
        drop(swarm);
        drop(connections);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("aborted swarm must release its owned DHT and socket workers");
    }

    #[tokio::test]
    async fn aborting_swarm_releases_its_target_without_destroying_injected_dht() {
        let runtime = UdxRuntime::new().unwrap();
        let mut dht_config = HyperDhtConfig::isolated();
        dht_config.dht.host = "127.0.0.1".into();
        dht_config.dht.ephemeral = Some(true);
        dht_config.network_watch_interval = None;
        let (dht_task, dht, _unscoped_events) =
            hyperdht::spawn(&runtime, dht_config).await.unwrap();
        let mut config = offline_swarm_config();
        config.dht_instance = Some(dht.clone());
        let (task, swarm, connections) = crate::spawn(config).await.unwrap();
        swarm.listen().await.unwrap();
        let target = hash(&swarm.key_pair().public_key);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(swarm);
        drop(connections);

        // A cancelled swarm releases only its own registration and event route.
        dht.local_port().await.unwrap();
        dht.try_register_server(&target).unwrap();
        let _events = dht.subscribe_server_events(target).unwrap();
        dht.unregister_server(&target);
        dht.unsubscribe_server_events(&target);
        dht.destroy().await.unwrap();
        dht_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn injected_live_dht_is_reused_and_destroyed_with_swarm() {
        let runtime = UdxRuntime::new().unwrap();
        let mut dht_config = HyperDhtConfig::default();
        dht_config.dht = DhtConfig::default();
        dht_config.network_watch_interval = None;
        let (dht_task, dht, _unscoped_events) =
            hyperdht::spawn(&runtime, dht_config).await.unwrap();

        let mut config = offline_swarm_config();
        config.dht_instance = Some(dht.clone());
        // Prove the constructor configuration is not consulted when a live
        // instance is supplied. The injected instance is already bound.
        config.dht.dht.port = 1;

        let (swarm_task, swarm, _connections) = crate::spawn(config).await.unwrap();
        assert!(swarm.dht().is_same_instance(&dht));

        swarm.destroy().await.unwrap();
        swarm_task.await.unwrap();
        dht_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn explicit_runtime_rejects_foreign_dht_without_destroying_it() {
        let runtime = UdxRuntime::new().unwrap();
        let other = UdxRuntime::new().unwrap();
        let other_observer = UdxRuntime::shared(other.handle());
        let mut dht_config = HyperDhtConfig::isolated();
        dht_config.dht.host = "127.0.0.1".into();
        dht_config.dht.ephemeral = Some(true);
        dht_config.network_watch_interval = None;
        let (dht_task, dht, _events) = hyperdht::spawn(&runtime, dht_config).await.unwrap();
        let mut config = offline_swarm_config();
        config.dht_instance = Some(dht.clone());
        let result = spawn_with_runtime(config, other).await;
        let mismatch = matches!(&result, Err(SwarmError::RuntimeMismatch));
        if let Ok((task, swarm, connections)) = result {
            drop(connections);
            let _ = swarm.destroy().await;
            let _ = task.await;
        }
        let dht_retained = dht.local_port().await.is_ok();
        let unused_runtime_packets = other_observer.stats().packets_transmitted;
        let cleanup = dht.destroy().await;
        let joined = dht_task.await;
        assert!(cleanup.is_ok(), "owned DHT cleanup: {cleanup:?}");
        assert!(matches!(joined, Ok(Ok(()))), "owned DHT join: {joined:?}");
        assert!(
            mismatch,
            "explicit foreign runtime must not be silently ignored"
        );
        assert!(
            dht_retained,
            "rejected spawn must preserve the supplied live DHT"
        );
        assert_eq!(unused_runtime_packets, 0);
    }

    #[tokio::test]
    async fn explicit_runtime_accepts_exact_shared_dht_context() {
        let runtime = UdxRuntime::new().unwrap();
        let supplied = UdxRuntime::shared(runtime.handle());
        let mut dht_config = HyperDhtConfig::isolated();
        dht_config.dht.host = "127.0.0.1".into();
        dht_config.dht.ephemeral = Some(true);
        dht_config.network_watch_interval = None;
        let (dht_task, dht, _events) = hyperdht::spawn(&runtime, dht_config).await.unwrap();
        let mut config = offline_swarm_config();
        config.dht_instance = Some(dht.clone());
        let result = spawn_with_runtime(config, supplied).await;
        let mut matched = false;
        if let Ok((task, swarm, connections)) = result {
            matched = swarm.dht().is_same_instance(&dht)
                && swarm.dht().shared_runtime().same_runtime(&runtime);
            drop(connections);
            swarm.destroy().await.unwrap();
            task.await.unwrap();
        } else {
            dht.destroy().await.unwrap();
        }
        dht_task.await.unwrap().unwrap();
        assert!(
            matched,
            "explicit runtime identity must survive swarm construction"
        );
    }

    #[test]
    fn listener_backoff_failed_announces_and_retained_degraded_relays() {
        let start=tokio::time::Instant::now();
        let mut s=ListenerSchedule::new(start);
        assert_eq!(s.take_due(start),Some(ListenerAction::Health));
        s.checked(0,3,start);
        assert_eq!(s.take_due(start),Some(ListenerAction::Announce));
        s.announced(false,start);
        let mut at=start;
        for delay in [3,6,12,24,48,60,60] {
            at+=Duration::from_secs(delay);
            assert_eq!(s.deadline(),at);
            assert_eq!(s.take_due(at-Duration::from_millis(1)),None);
            assert_eq!(s.take_due(at),Some(ListenerAction::Announce));
            s.announced(false,at);
        }
        // A successful announce alone does not reset the episode: the
        // same retained forwarding relay can still fail the real health check.
        at+=Duration::from_secs(60);
        assert_eq!(s.take_due(at),Some(ListenerAction::Announce));
        s.announced(true,at);
        assert_eq!(s.take_due(at),Some(ListenerAction::Health));
        s.checked(1,3,at);
        assert_eq!(s.deadline(),at+Duration::from_secs(60));
        at+=Duration::from_secs(60);
        assert_eq!(s.take_due(at),Some(ListenerAction::Announce));
        s.announced(true,at);
        assert_eq!(s.take_due(at),Some(ListenerAction::Health));
        s.checked(3,3,at);
        assert_eq!(s.deadline(),at+LISTENER_HEALTH_INTERVAL);
        at+=LISTENER_HEALTH_INTERVAL;
        assert_eq!(s.take_due(at),Some(ListenerAction::Health));
        s.checked(2,3,at);
        assert_eq!(s.take_due(at),Some(ListenerAction::Announce));
        s.announced(false,at);
        assert_eq!(s.deadline(),at+LISTENER_HEALTH_INTERVAL);
    }

    #[test]
    fn listener_network_event_bypasses_once_and_coalesces_newer_generation() {
        let start=tokio::time::Instant::now();
        let mut s=ListenerSchedule::new(start);
        assert_eq!(s.take_due(start),Some(ListenerAction::Health));
        s.checked(0,3,start);
        assert_eq!(s.take_due(start),Some(ListenerAction::Announce));
        s.announced(false,start);
        let changed=start+Duration::from_secs(1);
        s.network_changed(changed);
        assert_eq!(s.take_due(changed),Some(ListenerAction::Announce));
        s.announced(false,changed);
        let normal=changed+Duration::from_secs(6);
        for ms in 100..200 {
            s.network_changed(changed+Duration::from_millis(ms));
            assert_eq!(s.deadline(),normal);
        }
        assert_eq!(s.take_due(normal),Some(ListenerAction::Announce));
        assert!(!s.network_pending);
        // A genuinely newer event while this attempt was running is
        // retained once, not mistaken for the event the attempt consumed.
        s.announced(false,normal);
        let latest=normal+Duration::from_secs(1);
        s.network_changed(latest);
        assert_eq!(s.deadline(),normal+LISTENER_HEALTH_INTERVAL);
        assert_eq!(s.take_due(normal+LISTENER_HEALTH_INTERVAL),Some(ListenerAction::Announce));
        assert!(!s.network_pending);
    }

    #[test]
    fn listener_timer_race_coalesces_queued_event_before_actual_attempt() {
        let start=tokio::time::Instant::now();
        let mut s=ListenerSchedule::new(start);
        assert_eq!(s.take_due(start),Some(ListenerAction::Health));
        s.checked(0,3,start);
        assert_eq!(s.take_due(start),Some(ListenerAction::Announce));
        // Actual worker drains one pending channel event here before I/O.
        s.coalesce_before_announce(start);
        s.announced(false,start);
        let new=start+Duration::from_secs(1);
        s.network_changed(new);
        assert_eq!(s.deadline(),start+LISTENER_HEALTH_INTERVAL);
        let due=start+LISTENER_HEALTH_INTERVAL;
        assert_eq!(s.take_due(due),Some(ListenerAction::Announce));
        assert!(!s.network_pending);
        s.announced(false,due);
        // A clearly newer generation is still admitted once after its own
        // minimum event interval, not erased by the previous drained event.
        s.network_changed(due+Duration::from_secs(1));
        assert_eq!(s.deadline(),due+LISTENER_HEALTH_INTERVAL);
    }

    #[test]
    fn listener_healthy_cadence_and_direct_no_relay_are_unchanged() {
        let mut at=tokio::time::Instant::now();
        let mut s=ListenerSchedule::new(at);
        for round in 1..=100 {
            assert_eq!(s.take_due(at),Some(ListenerAction::Health));
            // Existing direct and normal relay states both stay healthy.
            if round%2==0 {s.checked(3,3,at)} else {s.checked(0,0,at)}
            if round<100 {
                at+=LISTENER_HEALTH_INTERVAL;
                assert_eq!(s.deadline(),at);
                assert_eq!(s.take_due(at-Duration::from_millis(1)),None);
            }
        }
        assert_eq!(s.take_due(at),Some(ListenerAction::Announce));
    }

    /// Real loopback DHT RPC traffic with an explicit test-only fault at
    /// the operation-result boundary. This does not claim physical packet
    /// loss: every counted operation invokes actual announce/ping. The
    /// production network-change test below independently verifies route lookup.
    #[tokio::test]
    async fn listener_retry_backoff_bounds_real_dht_calls_and_recovers() {
        use std::sync::atomic::{AtomicBool,AtomicUsize,Ordering};
        let bootstrap_runtime=UdxRuntime::new().unwrap();
        let mut bootstrap_config=HyperDhtConfig::default();
        bootstrap_config.dht.host="127.0.0.1".into();
        bootstrap_config.dht.bootstrap.clear();bootstrap_config.dht.nodes.clear();
        bootstrap_config.dht.firewalled=false;bootstrap_config.dht.ephemeral=Some(false);
        bootstrap_config.network_watch_interval=None;
        let (_bootstrap_task,bootstrap,_bootstrap_rx)=hyperdht::spawn(&bootstrap_runtime,bootstrap_config).await.unwrap();
        let runtime=UdxRuntime::new().unwrap();
        let mut config=HyperDhtConfig::default();
        config.dht.host="127.0.0.1".into();
        config.dht.bootstrap=vec![format!("127.0.0.1:{}",bootstrap.local_port().await.unwrap())];
        config.dht.nodes.clear();config.dht.port=0;config.dht.ephemeral=Some(true);
        config.network_watch_interval=None;
        let (_task,dht,_rx)=hyperdht::spawn(&runtime,config).await.unwrap();
        let key=KeyPair::generate();
        dht.bootstrapped().await.unwrap();
        dht.announce_self(&key).await.unwrap();
        assert!(!dht.current_relays().is_empty(),"initial real announce must receive a forwarding relay commit");
        let (active,total)=count_live_relays(&dht).await;
        assert!(total>0 && !announcer_needs_refresh(active,total),"fixture must establish actual forwarding relays");
        let before=dht.wire_stats();
        let fault=Arc::new(AtomicBool::new(true));
        let attempts=Arc::new(AtomicUsize::new(0));
        let completed=Arc::new(AtomicUsize::new(0));
        let actual_successes=Arc::new(AtomicUsize::new(0));
        let held_drops=Arc::new(AtomicUsize::new(0));
        let release=Arc::new(tokio::sync::Semaphore::new(0));
        struct HeldDrop(Arc<AtomicUsize>);
        impl Drop for HeldDrop {fn drop(&mut self){self.0.fetch_add(1,Ordering::Release);}}
        let recovered=Arc::new(AtomicBool::new(false));
        let (cancel_tx,cancel_rx)=oneshot::channel();
        let (refresh_tx,refresh_rx)=mpsc::channel(1);
        let worker={
            let (ad,hd,ak)=(dht.clone(),dht.clone(),key.clone());
            let (af,hf)=(fault.clone(),fault.clone());
            let (starts,ends,observed)=(attempts.clone(),completed.clone(),recovered.clone());
            let (successes,drops,gate)=(actual_successes.clone(),held_drops.clone(),release.clone());
            tokio::spawn(run_listener_announcer(cancel_rx,refresh_rx,
                move || {let (d,k,f,a,c)=(ad.clone(),ak.clone(),af.clone(),starts.clone(),ends.clone());
                    let (successes,drops,gate)=(successes.clone(),drops.clone(),gate.clone());
                    async move {
                        a.fetch_add(1,Ordering::Relaxed);
                        let _owned=HeldDrop(drops);
                        let actual=d.announce_self(&k).await.is_ok()&&!d.current_relays().is_empty();
                        if actual {successes.fetch_add(1,Ordering::Release);}
                        // Capture fault state at actual operation completion, then
                        // hold its result inside the real worker future. A newer
                        // refresh must not cancel/restart this outstanding future.
                        let result=actual&&!f.load(Ordering::Acquire);
                        c.fetch_add(1,Ordering::Release);
                        gate.acquire().await.unwrap().forget();
                        result
                    }},
                move || {let (d,f,o)=(hd.clone(),hf.clone(),observed.clone());
                    async move {
                        let (active,total)=count_live_relays(&d).await;
                        if f.load(Ordering::Acquire){(0,total)}
                        else {
                            if total>0&&!announcer_needs_refresh(active,total){o.store(true,Ordering::Release);}
                            (active,total)
                        }
                    }},
            ))
        };
        let result:Result<(),&str>=async {
            tokio::time::timeout(Duration::from_secs(10),async {
                while completed.load(Ordering::Acquire)==0{tokio::time::sleep(Duration::from_millis(10)).await}
            }).await.map_err(|_|"actual initial fault-injected announce did not complete")?;
            let first=attempts.load(Ordering::Relaxed);
            if first!=1||actual_successes.load(Ordering::Acquire)!=1{return Err("first actual DHT announce must succeed before injecting failure")}
            let during=dht.wire_stats();
            if during.0<=before.0||during.1<=before.1{return Err("fixture did not observe real bidirectional DHT bytes")}
            // Release the first failed result without a network event.
            // The actual worker must not issue another DHT call in the
            // first second; after the scheduled retry it holds call two.
            release.add_permits(1);
            tokio::time::sleep(Duration::from_secs(1)).await;
            if attempts.load(Ordering::Relaxed)!=1{return Err("actual subsequent announce occurred before retry interval")}
            tokio::time::timeout(Duration::from_secs(10),async {
                while completed.load(Ordering::Acquire)<2{tokio::time::sleep(Duration::from_millis(10)).await}
            }).await.map_err(|_|"scheduled actual retry did not complete")?;
            if attempts.load(Ordering::Relaxed)!=2||actual_successes.load(Ordering::Acquire)!=2||held_drops.load(Ordering::Acquire)!=1{return Err("scheduled retry must be one successful actual DHT call before injected failure")}
            // While the completed real operation is still held in the
            // worker's outstanding future, admit one newer network event.
            refresh_tx.try_send(()).map_err(|_|"newer network event admission failed")?;
            for _ in 0..32 {
                if !matches!(refresh_tx.try_send(()),Err(mpsc::error::TrySendError::Full(()))){return Err("held refresh queue did not coalesce")}
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            if attempts.load(Ordering::Relaxed)!=2||held_drops.load(Ordering::Acquire)!=1{return Err("network event cancelled or restarted held announce")}
            fault.store(false,Ordering::Release);
            release.add_permits(1);
            tokio::time::timeout(Duration::from_secs(10),async {
                while completed.load(Ordering::Acquire)<3{tokio::time::sleep(Duration::from_millis(10)).await}
            }).await.map_err(|_|"queued newer event did not cause actual successor announce")?;
            if attempts.load(Ordering::Relaxed)!=3||actual_successes.load(Ordering::Acquire)!=3||held_drops.load(Ordering::Acquire)!=2{return Err("recovery must be one successful actual successor announce")}
            release.add_permits(1);
            tokio::time::timeout(Duration::from_secs(10),async {
                while !recovered.load(Ordering::Acquire){tokio::time::sleep(Duration::from_millis(10)).await}
            }).await.map_err(|_|"actual healthy relay check did not recover")?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            if attempts.load(Ordering::Relaxed)!=3{return Err("unexpected successor after recovery")}
            // One more genuine event, then cancel while its real announce
            // result is held and another refresh is queued. Shutdown must
            // drop this exact future and never start its successor.
            refresh_tx.try_send(()).map_err(|_|"cancellation witness event admission failed")?;
            tokio::time::timeout(Duration::from_secs(10),async {
                while completed.load(Ordering::Acquire)<4{tokio::time::sleep(Duration::from_millis(10)).await}
            }).await.map_err(|_|"cancellation witness actual announce did not complete")?;
            if attempts.load(Ordering::Relaxed)!=4||actual_successes.load(Ordering::Acquire)!=4||held_drops.load(Ordering::Acquire)!=3{return Err("fourth actual announce not held")}
            refresh_tx.try_send(()).map_err(|_|"pending refresh before cancel admission failed")?;
            Ok(())
        }.await;
        let _=cancel_tx.send(());
        tokio::time::timeout(Duration::from_secs(2),worker).await.unwrap().unwrap();
        let retired=(attempts.load(Ordering::Relaxed),held_drops.load(Ordering::Acquire));
        let final_wire=dht.wire_stats();
        dht.unannounce(hash(&key.public_key),&key).await.unwrap();
        dht.destroy().await.unwrap();bootstrap.destroy().await.unwrap();
        assert!(result.is_ok(),"listener actual DHT qualification {result:?}");
        assert_eq!(retired,(4,4),"cancel must drop the held fourth future with no queued successor");
        eprintln!("LISTENER_REAL_DHT_HELD_REFRESH_CANCEL_PASS calls={} tx={} rx={} (fault and hold at actual result boundary)",attempts.load(Ordering::Relaxed),final_wire.0-before.0,final_wire.1-before.1);
    }

    #[test]
    fn announcer_refreshes_when_any_expected_relay_is_lost() {
        assert!(!announcer_needs_refresh(0, 0));
        assert!(!announcer_needs_refresh(1, 1));
        assert!(announcer_needs_refresh(0, 1));
        assert!(!announcer_needs_refresh(3, 3));
        assert!(announcer_needs_refresh(2, 3));
        // HyperDHT only requires the first three active forwarding relays.
        assert!(!announcer_needs_refresh(3, 5));
        assert!(announcer_needs_refresh(2, 5));
    }

    #[test]
    fn retry_delay_first_attempt_unproven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 0;
        let delays = [
            Duration::from_millis(1_000),
            Duration::from_millis(5_000),
            Duration::from_millis(15_000),
            Duration::from_millis(600_000),
        ];
        let d = retry_delay(&info, &delays).expect("initial retry should be scheduled");
        // Hyperswarm schedules attempt 0 on the short tier.
        assert!(d.as_millis() >= 1000);
        assert!(d.as_millis() < 1500);
    }

    #[test]
    fn retry_delay_first_attempt_proven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 0;
        info.proven = true;
        let delays = [
            Duration::from_millis(1_000),
            Duration::from_millis(5_000),
            Duration::from_millis(15_000),
            Duration::from_millis(600_000),
        ];
        let d = retry_delay(&info, &delays).expect("initial retry should be scheduled");
        assert!(d.as_millis() >= 1000);
        assert!(d.as_millis() < 1500);
    }

    #[test]
    fn discovered_peer_resume_resets_exhausted_retry_state() {
        let mut info = PeerInfo::new([9u8; 32], vec![]);
        info.proven = true;
        info.client = true;
        info.attempts = 4;
        info.priority = Priority::VeryLow;
        info.set_waiting(true);

        info.reset();
        info.set_waiting(false);

        assert_eq!(info.attempts, 0);
        assert!(!info.proven);
        assert!(!info.client);
        assert!(!info.is_waiting());
        assert!(info.update_priority());
        assert_eq!(info.priority, Priority::Normal);
    }

    #[test]
    fn retry_delay_many_attempts() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 10;
        info.explicit = true;
        let delays = [
            Duration::from_millis(1_000),
            Duration::from_millis(5_000),
            Duration::from_millis(15_000),
            Duration::from_millis(600_000),
        ];
        let d = retry_delay(&info, &delays).expect("explicit peers keep retrying");
        assert!(d.as_millis() >= 600_000);
        assert!(d.as_millis() < 710_000);
    }

    #[test]
    fn retry_delay_unproven_uses_medium_then_long() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        let delays = [
            Duration::from_millis(1_000),
            Duration::from_millis(5_000),
            Duration::from_millis(15_000),
            Duration::from_millis(600_000),
        ];

        info.attempts = 1;
        assert_eq!(retry_delay(&info, &delays), Some(delays[1]));
        info.attempts = 2;
        assert_eq!(retry_delay(&info, &delays), Some(delays[2]));
        info.attempts = 3;
        assert_eq!(retry_delay(&info, &delays), Some(delays[2]));
        info.attempts = 4;
        assert_eq!(retry_delay(&info, &delays), None);
    }

    #[test]
    fn retry_delay_respects_ban_and_reconnect_flags() {
        let delays = [Duration::from_secs(1); 4];
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.banned = true;
        assert_eq!(retry_delay(&info, &delays), None);
        info.banned = false;
        info.reconnecting = false;
        assert_eq!(retry_delay(&info, &delays), None);
    }

    #[test]
    fn holepunch_failures_force_configured_relay_on_retry() {
        assert!(should_force_relaying(&SwarmError::Dht(
            peeroxide_dht::hyperdht::HyperDhtError::HolepunchFailed
        )));
        assert!(should_force_relaying(&SwarmError::Dht(
            peeroxide_dht::hyperdht::HyperDhtError::HolepunchAborted
        )));
        assert!(!should_force_relaying(&SwarmError::Dht(
            peeroxide_dht::hyperdht::HyperDhtError::PeerNotFound
        )));
    }

    #[test]
    fn static_relay_through_matches_hyperswarm_selection_policy() {
        assert!(!should_use_configured_relay(false, FIREWALL_UNKNOWN));
        assert!(!should_use_configured_relay(false, FIREWALL_OPEN));
        assert!(!should_use_configured_relay(false, FIREWALL_CONSISTENT));
        assert!(should_use_configured_relay(false, FIREWALL_RANDOM));
        assert!(should_use_configured_relay(true, FIREWALL_OPEN));
    }

    #[test]
    fn flush_waits_for_queued_peer_when_normal_limits_allow_progress() {
        assert!(!hyperswarm_flush_ready(true, 0, true, 0, usize::MAX, false));
    }

    #[test]
    fn flush_with_zero_parallelism_matches_hyperswarm_queue_semantics() {
        // maxParallel is intentionally absent from `_flushAllMaybe()` in the
        // JS reference. A queued peer therefore keeps flush pending even when
        // maxParallel=0 prevents any attempt from starting.
        assert!(!hyperswarm_flush_ready(true, 0, true, 0, usize::MAX, false));
    }

    #[test]
    fn flush_resolves_when_normal_peer_limit_is_saturated() {
        assert!(hyperswarm_flush_ready(true, 0, false, 0, usize::MAX, false));
        assert!(hyperswarm_flush_ready(true, 0, true, 4, 4, false));
    }

    #[test]
    fn newest_discovery_record_clears_stale_relay_hints() {
        let topic = [7u8; 32];
        let mut info = PeerInfo::new(
            [9u8; 32],
            vec![Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 1234,
            }],
        );

        apply_discovery_peer_update(&mut info, Vec::new(), topic);

        assert!(info.relay_addresses.is_empty());
        assert_eq!(info.topics, vec![topic]);
    }

    #[test]
    fn finite_discovery_limit_does_not_charge_already_connected_peer_twice() {
        let mut remaining = discovery_limit_remaining(Some(2), 1);
        assert_eq!(remaining, Some(1));

        assert!(consume_discovery_limit(&mut remaining, true));
        assert_eq!(remaining, Some(1));

        assert!(consume_discovery_limit(&mut remaining, false));
        assert_eq!(remaining, Some(0));
        assert!(!consume_discovery_limit(&mut remaining, false));
    }

    #[test]
    fn zero_discovery_limit_emits_no_peers() {
        let mut remaining = discovery_limit_remaining(Some(0), 0);
        assert!(!consume_discovery_limit(&mut remaining, true));
        assert!(!consume_discovery_limit(&mut remaining, false));
    }

    #[test]
    fn server_handshake_firewall_matches_hyperdht() {
        assert_eq!(
            server_advertised_firewall(FIREWALL_UNKNOWN, true),
            FIREWALL_OPEN
        );
        assert_eq!(
            server_advertised_firewall(FIREWALL_UNKNOWN, false),
            FIREWALL_UNKNOWN
        );
        // Preserve Peeroxide's pre-existing explicit numeric override.
        assert_eq!(
            server_advertised_firewall(FIREWALL_CONSISTENT, true),
            FIREWALL_CONSISTENT
        );
    }

    #[test]
    fn custom_retry_backoffs_with_zero_jitter_are_exact() {
        let backoffs = [
            Duration::from_millis(11),
            Duration::from_millis(22),
            Duration::from_millis(33),
            Duration::from_millis(44),
        ];
        assert_eq!(build_retry_delays(Some(backoffs), Duration::ZERO), backoffs);
    }

    #[test]
    fn duplicate_tiebreak_matches_hyperswarm() {
        let low = [1u8; 32];
        let high = [2u8; 32];

        // High local key is the expected initiator. Keep an existing client.
        assert!(!should_replace_duplicate(&high, &low, true, false, false));
        // Replace a server-role existing connection with the expected client.
        assert!(should_replace_duplicate(&high, &low, false, false, true));
        // A closed old transport permits reconnect even when its actor close
        // event has not removed the mapping and the new role loses the tie-break.
        assert!(should_replace_duplicate(&high, &low, true, true, false));

        // Low local key expects the remote to initiate (server role locally).
        assert!(!should_replace_duplicate(&low, &high, false, false, true));
        assert!(should_replace_duplicate(&low, &high, true, false, false));
    }

    #[test]
    fn remote_relay_through_is_honored_as_responder() {
        let remote = RelayThroughInfo {
            version: 1,
            public_key: [3u8; 32],
            token: [4u8; 32],
        };
        let hints = vec![Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 49737,
        }];
        let selected = select_server_relay_request(None, None, None, Some(&remote), Some(&hints))
            .expect("remote relayThrough must be honored");
        assert_eq!(selected.public_key, remote.public_key);
        assert_eq!(selected.token, remote.token);
        assert!(!selected.is_initiator);
        assert_eq!(selected.address_hints.len(), 1);
        assert!(should_attempt_passive_holepunch(
            FIREWALL_UNKNOWN,
            false,
            true
        ));
    }

    #[test]
    fn local_relay_through_takes_precedence_like_hyperdht_server() {
        let remote = RelayThroughInfo {
            version: 1,
            public_key: [3u8; 32],
            token: [4u8; 32],
        };
        let selected = select_server_relay_request(
            Some([1u8; 32]),
            Some([2u8; 32]),
            None,
            Some(&remote),
            None,
        )
        .expect("local relayThrough must win");
        assert_eq!(selected.public_key, [1u8; 32]);
        assert_eq!(selected.token, [2u8; 32]);
        assert!(selected.is_initiator);
        assert!(should_attempt_passive_holepunch(
            FIREWALL_UNKNOWN,
            true,
            true
        ));
        assert!(should_attempt_passive_holepunch(
            FIREWALL_UNKNOWN,
            false,
            false
        ));
        assert!(!should_attempt_passive_holepunch(
            FIREWALL_OPEN,
            false,
            false
        ));
    }

    #[test]
    fn short_hex_format() {
        let bytes = [0xde, 0xad, 0xbe, 0xef, 0x00, 0x11, 0x22, 0x33];
        assert_eq!(short_hex(&bytes), "deadbeef");
    }

    #[test]
    fn finite_server_connection_limit_rejects_new_capacity_but_allows_replacement() {
        assert!(server_connection_capacity_available(3, 4, true, false));
        assert!(!server_connection_capacity_available(4, 4, true, false));
        assert!(!server_connection_capacity_available(3, 4, false, false));
        assert!(server_connection_capacity_available(4, 4, false, true));
        assert!(!server_connection_capacity_available(0, 0, true, false));
    }

    #[test]
    fn default_config() {
        let c = SwarmConfig::default();
        assert!(c.seed.is_none());
        assert!(c.key_pair.is_none());
        assert_eq!(c.max_peers, 64);
        assert_eq!(c.max_parallel, 3);
        assert_eq!(c.max_client_connections, usize::MAX);
        assert_eq!(c.max_server_connections, usize::MAX);
        assert!(c.backoffs.is_none());
        assert_eq!(c.jitter, Duration::from_millis(500));
        assert_eq!(c.firewall, 0);
        assert!(c.peer_firewall.is_none());
        assert!(c.relay_through.is_none());
        assert_eq!(c.handshake_clear_wait, Duration::from_secs(10));
    }

    #[test]
    fn default_join_opts() {
        let j = JoinOpts::default();
        assert!(j.server);
        assert!(j.client);
    }

    #[test]
    fn seeded_identity_matches_hyperswarm_constructor_precedence() {
        let seed = [7u8; 32];
        let from_seed = KeyPair::from_seed(seed);
        let explicit = KeyPair::from_seed([8u8; 32]);

        let selected = select_key_pair(Some(explicit.clone()), Some(seed));
        assert_eq!(selected.public_key, explicit.public_key);
        assert_ne!(selected.public_key, from_seed.public_key);
    }

    #[tokio::test]
    async fn listener_persists_after_leaving_last_server_topic() {
        let config = offline_swarm_config();

        let (_task, handle, _conn_rx) = crate::spawn(config).await.unwrap();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xAA; 32];

        handle
            .join(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();

        {
            let router = handle.dht().router().lock().unwrap();
            assert!(
                router.get(&target).is_some(),
                "server must be registered after join"
            );
        }

        handle.leave(topic).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        {
            let router = handle.dht().router().lock().unwrap();
            assert!(
                router.get(&target).is_some(),
                "Hyperswarm listen() is independent of topic membership"
            );
        }

        handle.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn client_only_first_refresh_waits_for_bootstrap() {
        let bootstrap_runtime = UdxRuntime::new().unwrap();
        let mut bootstrap_dht = DhtConfig::default();
        bootstrap_dht.host = "127.0.0.1".to_string();
        bootstrap_dht.firewalled = false;
        // dht-rpc defaults to adaptive ephemeral mode. This fixture is the
        // routing bootstrap itself, so make it an explicit persistent node.
        bootstrap_dht.ephemeral = Some(false);
        let mut bootstrap_config = HyperDhtConfig::default();
        bootstrap_config.dht = bootstrap_dht;
        let (_bootstrap_task, bootstrap, _bootstrap_rx) =
            hyperdht::spawn(&bootstrap_runtime, bootstrap_config)
                .await
                .unwrap();
        let bootstrap_port = bootstrap.local_port().await.unwrap();
        let bootstrap_addr = format!("127.0.0.1:{bootstrap_port}");

        let topic = [0xAB; 32];
        let mut server_dht = DhtConfig::default();
        server_dht.bootstrap = vec![bootstrap_addr.clone()];
        let mut server_config = SwarmConfig::default();
        server_config.dht.dht = server_dht;
        let (_server_task, server, _server_rx) = crate::spawn(server_config).await.unwrap();
        let server_opts = JoinOpts {
            client: false,
            ..JoinOpts::default()
        };
        server.join(topic, server_opts).await.unwrap();
        server.flush().await.unwrap();

        let mut client_dht = DhtConfig::default();
        client_dht.bootstrap = vec![bootstrap_addr];
        let mut client_config = SwarmConfig::default();
        client_config.dht.dht = client_dht;
        let (_client_task, client, mut client_rx) = crate::spawn(client_config).await.unwrap();
        let live_peers = client.peers();
        let live_connections = client.connections();
        assert!(live_peers.is_empty().await.unwrap());
        assert!(live_connections.is_empty().await.unwrap());
        let client_opts = JoinOpts {
            server: false,
            ..JoinOpts::default()
        };
        client.join(topic, client_opts).await.unwrap();

        let connection = tokio::time::timeout(Duration::from_secs(5), client_rx.recv())
            .await
            .expect("client-only first refresh should find the announced peer")
            .expect("connection channel closed");
        assert_eq!(
            connection.remote_public_key(),
            &server.key_pair().public_key
        );
        let peer = live_peers
            .get(&server.key_pair().public_key)
            .await
            .unwrap()
            .expect("retained peer view should reflect the newly connected peer");
        assert!(peer.client);
        let live = live_connections
            .get(&server.key_pair().public_key)
            .await
            .unwrap()
            .expect("retained connection view should reflect the open connection");
        assert!(live.is_initiator);
        assert!(live.connected());
        assert_eq!(live.public_key, *connection.remote_public_key());

        client.destroy().await.unwrap();
        server.destroy().await.unwrap();
        bootstrap.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn client_only_initial_no_peer_refresh_finds_later_publication() {
        use std::future::{Future, poll_fn};
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::task::Poll;

        async fn join_owned<T>(mut task: JoinHandle<T>) -> Result<T, String> {
            match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                    Err("owned task did not close normally within 5 seconds".into())
                }
            }
        }

        let bootstrap_runtime = UdxRuntime::new().expect("owned bootstrap runtime");
        let mut dht_owners = Vec::new();
        let mut swarm_owners = Vec::new();
        // Catch test-body panics as well as timeout/errors before joining the
        // retained owners. No assertion may bypass the cleanup below.
        let scenario_started = std::time::Instant::now();
        let result = {
            let scenario = async {
                let mut bootstrap_config = HyperDhtConfig::isolated();
                bootstrap_config.dht.host = "127.0.0.1".into();
                bootstrap_config.dht.firewalled = false;
                bootstrap_config.dht.ephemeral = Some(false);
                bootstrap_config.network_watch_interval = None;
                dht_owners.push(hyperdht::spawn(&bootstrap_runtime, bootstrap_config).await?);
                let bootstrap = &dht_owners[0].1;
                bootstrap.bootstrapped().await?;
                let bootstrap_addr = format!("127.0.0.1:{}", bootstrap.local_port().await?);
                for _ in 0..2 {
                    let mut dht_config = HyperDhtConfig::isolated();
                    dht_config.dht.host = "127.0.0.1".into();
                    dht_config.dht.bootstrap = vec![bootstrap_addr.clone()];
                    dht_config.dht.firewalled = false;
                    dht_config.dht.ephemeral = Some(false);
                    dht_config.network_watch_interval = None;
                    dht_owners.push(hyperdht::spawn(&bootstrap_runtime, dht_config).await?);
                    let dht = dht_owners.last().unwrap().1.clone();
                    dht.bootstrapped().await?;
                    // The fixture owns this DHT task separately, including if
                    // swarm startup is cancelled before returning its task.
                    let mut config = offline_swarm_config();
                    config.dht_instance = Some(dht);
                    swarm_owners.push(crate::spawn(config).await?);
                }
                let server = swarm_owners[0].1.clone();
                let client = swarm_owners[1].1.clone();
                let topic = [0xB7; 32];
                if server.status(topic).await?.is_some() {
                    return Err(std::io::Error::other(
                        "server published before the no-peer refresh",
                    )
                    .into());
                }
                client
                    .join(
                        topic,
                        JoinOpts {
                            server: false,
                            client: true,
                            limit: None,
                        },
                    )
                    .await?;
                client.flush().await?;
                let status = client.status(topic).await?.ok_or_else(|| {
                    std::io::Error::other("client discovery disappeared before publication")
                })?;
                if !status.refreshed
                    || status.server
                    || !status.client
                    || !client.peers().is_empty().await?
                    || !client.connections().is_empty().await?
                    || client.stats().await?.connects.client.attempted != 0
                    || !matches!(
                        swarm_owners[1].2.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    )
                {
                    return Err(std::io::Error::other(
                        "first client-only refresh did not complete with no peers",
                    )
                    .into());
                }

                // Publish only after a completed refresh has produced no peers.
                // Nothing refreshes, rejoins, or manually dials from the client.
                server
                    .join(
                        topic,
                        JoinOpts {
                            server: true,
                            client: false,
                            limit: None,
                        },
                    )
                    .await?;
                server.flush().await?;
                let client_connection = swarm_owners[1]
                    .2
                    .recv()
                    .await
                    .ok_or_else(|| std::io::Error::other("client connection channel closed"))?;
                let server_connection = swarm_owners[0]
                    .2
                    .recv()
                    .await
                    .ok_or_else(|| std::io::Error::other("server connection channel closed"))?;
                let live = client
                    .connections()
                    .get(&server.key_pair().public_key)
                    .await?
                    .ok_or_else(|| std::io::Error::other("client has no retained connection"))?;
                if client_connection.remote_public_key() != &server.key_pair().public_key
                    || server_connection.remote_public_key() != &client.key_pair().public_key
                    || !live.is_initiator
                    || !live.connected()
                {
                    return Err(std::io::Error::other(
                        "automatic discovery did not connect the owned peers",
                    )
                    .into());
                }
                Ok::<(), Box<dyn std::error::Error>>(())
            };
            let mut scenario = std::pin::pin!(scenario);
            let caught =
                poll_fn(
                    |cx| match catch_unwind(AssertUnwindSafe(|| scenario.as_mut().poll(cx))) {
                        Ok(Poll::Pending) => Poll::Pending,
                        Ok(Poll::Ready(result)) => Poll::Ready(Ok(result)),
                        Err(panic) => Poll::Ready(Err(panic)),
                    },
                );
            // This is the existing startup oracle's bound, not a latency target.
            tokio::time::timeout(Duration::from_secs(90), caught).await
        };

        let scenario_outcome = match &result {
            Ok(Ok(Ok(()))) => "passed",
            Ok(Ok(Err(_))) => "failed",
            Ok(Err(_)) => "panicked",
            Err(_) => "timed out",
        };
        eprintln!(
            "late publication scenario {scenario_outcome}; elapsed={:?}",
            scenario_started.elapsed()
        );
        let mut cleanup_errors = Vec::new();
        // Retire the sole advertiser while every routing peer is still live.
        // Its topic and listener unannounce before its DHT is destroyed.
        for (index, (task, swarm, connections)) in swarm_owners.into_iter().enumerate() {
            let role = if index == 0 { "server" } else { "client" };
            drop(connections);
            eprintln!(
                "cleanup {role} swarm destroy begin; dht_destroyed={}",
                swarm.dht().destroyed()
            );
            let started = std::time::Instant::now();
            let destroyed = tokio::time::timeout(Duration::from_secs(5), swarm.destroy()).await;
            eprintln!(
                "cleanup {role} swarm destroy end; elapsed={:?}; result={destroyed:?}; dht_destroyed={}",
                started.elapsed(),
                swarm.dht().destroyed()
            );
            match destroyed {
                Ok(Ok(())) => {}
                other => cleanup_errors.push(format!("{role} swarm destroy: {other:?}")),
            }
            eprintln!(
                "cleanup {role} swarm join begin; task_finished={}",
                task.is_finished()
            );
            let started = std::time::Instant::now();
            let joined = join_owned(task).await;
            eprintln!(
                "cleanup {role} swarm join end; elapsed={:?}; result={joined:?}",
                started.elapsed()
            );
            if let Err(error) = joined {
                cleanup_errors.push(format!("{role} swarm join: {error}"));
            }
        }
        while let Some((task, dht, connections)) = dht_owners.pop() {
            let role = match dht_owners.len() {
                2 => "client",
                1 => "server",
                _ => "bootstrap",
            };
            drop(connections);
            // Normal swarm destruction also destroys its injected DHT. If
            // startup or cleanup failed earlier, the fixture still owns it.
            eprintln!(
                "cleanup {role} DHT destroy admission; already_destroyed={}",
                dht.destroyed()
            );
            if !dht.destroyed() {
                let started = std::time::Instant::now();
                let destroyed = tokio::time::timeout(Duration::from_secs(5), dht.destroy()).await;
                eprintln!(
                    "cleanup {role} DHT destroy end; elapsed={:?}; result={destroyed:?}",
                    started.elapsed()
                );
                match destroyed {
                    Ok(Ok(())) => {}
                    other => cleanup_errors.push(format!("{role} DHT destroy: {other:?}")),
                }
            }
            eprintln!(
                "cleanup {role} DHT join begin; task_finished={}",
                task.is_finished()
            );
            let started = std::time::Instant::now();
            let joined = join_owned(task).await;
            eprintln!(
                "cleanup {role} DHT join end; elapsed={:?}; result={joined:?}",
                started.elapsed()
            );
            match joined {
                Ok(Ok(())) => {}
                other => cleanup_errors.push(format!("{role} DHT join: {other:?}")),
            }
        }
        drop(bootstrap_runtime);
        if !cleanup_errors.is_empty() {
            eprintln!("owned fixture cleanup: {cleanup_errors:?}");
        }
        match result {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => panic!("late publication regression: {error}"),
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(error) => panic!("late publication regression timed out: {error}"),
        }
        assert!(
            cleanup_errors.is_empty(),
            "owned fixture cleanup: {cleanup_errors:?}"
        );
    }

    #[tokio::test]
    async fn discovery_sessions_close_independently() {
        let (_task, handle, _conn_rx) = crate::spawn(offline_swarm_config()).await.unwrap();
        let topic = [0xAD; 32];

        let server = handle
            .join_session(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();
        let client = handle
            .join_session(
                topic,
                JoinOpts {
                    server: false,
                    client: true,
                    limit: Some(2),
                },
            )
            .await
            .unwrap();

        let status = handle.status(topic).await.unwrap().unwrap();
        assert!(status.server);
        assert!(status.client);
        assert_eq!(status.limit, Some(2));

        client.close().await.unwrap();
        let status = handle.status(topic).await.unwrap().unwrap();
        assert!(status.server);
        assert!(!status.client);

        server.close().await.unwrap();
        assert!(handle.status(topic).await.unwrap().is_none());
        handle.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn discovery_limit_follows_most_recent_session_refresh() {
        let (_task, handle, _conn_rx) = crate::spawn(offline_swarm_config()).await.unwrap();
        let topic = [0xAC; 32];

        let server = handle
            .join_session(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: Some(1),
                },
            )
            .await
            .unwrap();
        let client = handle
            .join_session(
                topic,
                JoinOpts {
                    server: false,
                    client: true,
                    limit: Some(2),
                },
            )
            .await
            .unwrap();

        assert_eq!(handle.status(topic).await.unwrap().unwrap().limit, Some(2));

        server
            .refresh(JoinOpts {
                server: true,
                client: false,
                limit: Some(3),
            })
            .await
            .unwrap();
        assert_eq!(handle.status(topic).await.unwrap().unwrap().limit, Some(3));

        server.close().await.unwrap();
        let status = handle.status(topic).await.unwrap().unwrap();
        assert!(!status.server);
        assert!(status.client);
        assert_eq!(status.limit, Some(3));

        client.close().await.unwrap();
        handle.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn closing_last_server_session_unannounces_while_client_session_remains() {
        let bootstrap_runtime = UdxRuntime::new().unwrap();
        let mut bootstrap_dht = DhtConfig::default();
        bootstrap_dht.host = "127.0.0.1".to_string();
        bootstrap_dht.firewalled = false;
        bootstrap_dht.ephemeral = Some(false);
        let mut bootstrap_config = HyperDhtConfig::default();
        bootstrap_config.dht = bootstrap_dht;
        bootstrap_config.network_watch_interval = None;
        let (_bootstrap_task, bootstrap, _bootstrap_rx) =
            hyperdht::spawn(&bootstrap_runtime, bootstrap_config)
                .await
                .unwrap();
        let bootstrap_port = bootstrap.local_port().await.unwrap();
        let bootstrap_addr = format!("127.0.0.1:{bootstrap_port}");

        let topic = [0xB0; 32];
        let mut swarm_config = SwarmConfig::default();
        swarm_config.dht.dht.bootstrap = vec![bootstrap_addr.clone()];
        swarm_config.dht.dht.port = 0;
        swarm_config.dht.dht.ephemeral = Some(true);
        swarm_config.dht.network_watch_interval = None;
        let (_swarm_task, swarm, _swarm_rx) = crate::spawn(swarm_config).await.unwrap();
        let server = swarm
            .join_session(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();
        let client = swarm
            .join_session(
                topic,
                JoinOpts {
                    server: false,
                    client: true,
                    limit: None,
                },
            )
            .await
            .unwrap();
        swarm.flush().await.unwrap();

        let observer_runtime = UdxRuntime::new().unwrap();
        let mut observer_config = HyperDhtConfig::default();
        observer_config.dht.bootstrap = vec![bootstrap_addr];
        observer_config.dht.port = 0;
        observer_config.dht.ephemeral = Some(true);
        observer_config.network_watch_interval = None;
        let (_observer_task, observer, _observer_rx) =
            hyperdht::spawn(&observer_runtime, observer_config)
                .await
                .unwrap();
        observer.bootstrapped().await.unwrap();

        let before = observer.lookup(topic).await.unwrap();
        assert!(
            before
                .iter()
                .flat_map(|record| record.peers.iter())
                .any(|peer| peer.public_key == swarm.key_pair().public_key),
            "server session must be discoverable before it is closed"
        );

        server.close().await.unwrap();
        client.flushed().await.unwrap();

        let after = observer.lookup(topic).await.unwrap();
        assert!(
            after
                .iter()
                .flat_map(|record| record.peers.iter())
                .all(|peer| peer.public_key != swarm.key_pair().public_key),
            "closing the final server role must remove its announcement"
        );

        client.close().await.unwrap();
        observer.destroy().await.unwrap();
        swarm.destroy().await.unwrap();
        bootstrap.destroy().await.unwrap();
    }

    async fn backpressured_network_probe(shutdown_while_blocked: bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (mut actor, runtime, dht_join, dht_owner) = lifecycle_test_actor().await;
            let remote_runtime = UdxRuntime::new().unwrap();
            let remote_key = KeyPair::generate().public_key;
            let (mut local, mut remote) = materialized_duplicate_test_pair(
                &runtime,
                &remote_runtime,
                actor.key_pair.public_key,
                remote_key,
                610,
                true,
            )
            .await;
            admit_duplicate_test_endpoint(&mut actor, &mut local).unwrap();
            let control = local.control.clone();
            let initial_written = control.stats().raw_bytes_written;
            let initial_read = remote.control.stats().raw_bytes_read;

            // Exceed the actual 4 MiB receive window plus 8 MiB local send
            // budget. Keep the framed write alive; cancelling it would close
            // the transport and would hide the actor's backpressure defect.
            let payload = vec![0x5a; 14 * 1024 * 1024];
            let mut write = Box::pin(local.stream.write(&payload));
            let mut last_written = 0;
            let mut stable_samples = 0;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! {
                        result = &mut write => panic!("large write completed without a reader: {result:?}"),
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {
                            let stats = control.stats();
                            if stats.raw_bytes_written > initial_written + 8 * 1024 * 1024
                                && stats.inflight == 0
                                && stats.raw_bytes_written == last_written
                            {
                                stable_samples += 1;
                            } else {
                                stable_samples = 0;
                            }
                            last_written = stats.raw_bytes_written;
                            if stable_samples == 5 {
                                break;
                            }
                        }
                    }
                }
            })
            .await
            .expect("real ordered stream must reach stable receive-window backpressure");
            let received = remote.control.stats().raw_bytes_read;
            assert!(received > initial_read, "receiver must have accepted real stream bytes");
            assert!(received < initial_read + payload.len() as u64, "whole frame must remain blocked");
            assert!(!control.is_closed());

            // Run the actual actor/select loop, not a mock of its probe path.
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (discovery_tx, discovery_rx) = mpsc::channel(16);
            actor.discovery_event_tx = discovery_tx;
            let (_server_tx, server_rx) = mpsc::unbounded_channel();
            let (connection_tx, connection_rx) = mpsc::channel(16);
            actor.connection_event_tx = connection_tx;
            let (passive_tx, passive_rx) = mpsc::unbounded_channel();
            actor.passive_hp_event_tx = passive_tx;
            let network_rx = actor.dht.subscribe_network_changes();
            let handle = SwarmHandle {
                #[cfg(windows)]
                owned_dht: None,
                cmd_tx,
                dht: actor.dht.clone(),
                key_pair: actor.key_pair.clone(),
            };
            let actor_task = tokio::spawn(actor.run(
                cmd_rx,
                discovery_rx,
                server_rx,
                connection_rx,
                passive_rx,
                network_rx,
            ));
            let actor_owner = AbortOwnedTaskOnDrop(Some(actor_task.abort_handle()));

            for generation in 2..=4 {
                let (reply_tx, reply_rx) = oneshot::channel();
                handle
                    .cmd_tx
                    .send(SwarmCommand::NetworkChanged { generation, reply_tx })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(1), reply_rx)
                    .await
                    .expect("network-change actor stalled behind a full ordered stream")
                    .unwrap()
                    .unwrap();
            }
            tokio::time::timeout(Duration::from_secs(1), handle.stats())
                .await
                .expect("backpressured probe blocked unrelated actor commands")
                .unwrap();
            assert!(!control.is_closed(), "slow readers must not be disconnected");

            if shutdown_while_blocked {
                tokio::time::timeout(Duration::from_secs(2), handle.destroy_force(true))
                    .await
                    .expect("pending network probe blocked actor shutdown")
                    .unwrap();
                assert!(write.await.is_err());
                assert!(control.is_closed());
            } else {
                let (written, received) = tokio::join!(&mut write, remote.stream.read());
                written.unwrap();
                assert_eq!(received.unwrap().unwrap(), payload);
                drop(write);
                // One completed application frame plus one coalesced empty
                // encrypted probe (17-byte tag + 3-byte length for each).
                let expected = initial_written + payload.len() as u64 + 40;
                tokio::time::timeout(Duration::from_secs(2), async {
                    while control.stats().raw_bytes_written < expected {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("retained probe did not finish after receive capacity returned");
                assert_eq!(control.stats().raw_bytes_written, expected);
                // Reading through the queued keepalive must preserve framing
                // and cipher order; subsequent data still decrypts both ways.
                assert_duplicate_winner_exchanges_frames(&mut local, &mut remote).await;
                handle.destroy_force(true).await.unwrap();
            }
            actor_task.await.unwrap();
            drop(actor_owner);
            dht_join.await.unwrap().unwrap();
            drop(dht_owner);
            drop((local, remote, runtime, remote_runtime));
        })
        .await
        .expect("isolated backpressured network-change lifecycle must complete");
    }

    #[tokio::test]
    async fn network_change_progresses_and_delivers_after_ordered_backpressure() {
        backpressured_network_probe(false).await;
    }

    #[tokio::test]
    async fn network_change_probe_does_not_block_owned_shutdown() {
        backpressured_network_probe(true).await;
    }

    #[tokio::test]
    async fn network_change_probes_each_live_connection_immediately() {
        let bootstrap_runtime = UdxRuntime::new().unwrap();
        let mut bootstrap_dht = DhtConfig::default();
        bootstrap_dht.host = "127.0.0.1".to_string();
        bootstrap_dht.firewalled = false;
        bootstrap_dht.ephemeral = Some(false);
        let mut bootstrap_config = HyperDhtConfig::default();
        bootstrap_config.dht = bootstrap_dht;
        bootstrap_config.network_watch_interval = None;
        let (_bootstrap_task, bootstrap, _bootstrap_rx) =
            hyperdht::spawn(&bootstrap_runtime, bootstrap_config)
                .await
                .unwrap();
        let bootstrap_addr = format!("127.0.0.1:{}", bootstrap.local_port().await.unwrap());

        let mut server_config = SwarmConfig::default();
        server_config.dht.dht.bootstrap = vec![bootstrap_addr.clone()];
        server_config.dht.dht.port = 0;
        server_config.dht.dht.firewalled = false;
        server_config.dht.dht.ephemeral = Some(false);
        server_config.dht.connection_keep_alive = None;
        server_config.dht.network_watch_interval = None;
        let (_server_task, server, mut server_rx) = crate::spawn(server_config).await.unwrap();
        server.listen().await.unwrap();

        let mut client_config = SwarmConfig::default();
        client_config.dht.dht.bootstrap = vec![bootstrap_addr];
        client_config.dht.dht.port = 0;
        client_config.dht.dht.firewalled = false;
        client_config.dht.dht.ephemeral = Some(false);
        client_config.dht.connection_keep_alive = None;
        client_config.dht.network_watch_interval = None;
        let (_client_task, client, mut client_rx) = crate::spawn(client_config).await.unwrap();
        client
            .join_peer(server.key_pair().public_key)
            .await
            .unwrap();

        let client_connection = tokio::time::timeout(Duration::from_secs(5), client_rx.recv())
            .await
            .expect("client connection timeout")
            .expect("client connection channel closed");
        let _server_connection = tokio::time::timeout(Duration::from_secs(5), server_rx.recv())
            .await
            .expect("server connection timeout")
            .expect("server connection channel closed");
        let control = client_connection.peer.transport_control();
        let before = control.stats().raw_bytes_written;

        client.network_changed().await.unwrap();
        let after = control.stats().raw_bytes_written;
        assert!(
            after > before,
            "network change must immediately queue an encrypted reliable keepalive"
        );

        client.destroy().await.unwrap();
        server.destroy().await.unwrap();
        bootstrap.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn network_change_refreshes_explicit_listener_announcement() {
        let bootstrap_runtime = UdxRuntime::new().unwrap();
        let mut bootstrap_dht = DhtConfig::default();
        bootstrap_dht.host = "127.0.0.1".to_string();
        bootstrap_dht.firewalled = false;
        bootstrap_dht.ephemeral = Some(false);
        let mut bootstrap_config = HyperDhtConfig::default();
        bootstrap_config.dht = bootstrap_dht;
        bootstrap_config.network_watch_interval = None;
        let (_bootstrap_task, bootstrap, _bootstrap_rx) =
            hyperdht::spawn(&bootstrap_runtime, bootstrap_config)
                .await
                .unwrap();
        let bootstrap_addr = format!("127.0.0.1:{}", bootstrap.local_port().await.unwrap());

        let mut server_config = SwarmConfig::default();
        server_config.dht.dht.bootstrap = vec![bootstrap_addr.clone()];
        server_config.dht.dht.port = 0;
        server_config.dht.dht.ephemeral = Some(true);
        server_config.dht.network_watch_interval = None;
        let (_server_task, server, _server_rx) = crate::spawn(server_config).await.unwrap();
        server.listen().await.unwrap();
        let server_key = server.key_pair().public_key;
        let target = hash(&server_key);

        server
            .dht()
            .unannounce(target, server.key_pair())
            .await
            .unwrap();

        let observer_runtime = UdxRuntime::new().unwrap();
        let mut observer_config = HyperDhtConfig::default();
        observer_config.dht.bootstrap = vec![bootstrap_addr];
        observer_config.dht.port = 0;
        observer_config.dht.ephemeral = Some(true);
        observer_config.network_watch_interval = None;
        let (_observer_task, observer, _observer_rx) =
            hyperdht::spawn(&observer_runtime, observer_config)
                .await
                .unwrap();
        observer.bootstrapped().await.unwrap();
        let absent = observer.lookup(target).await.unwrap();
        assert!(
            absent
                .iter()
                .flat_map(|record| record.peers.iter())
                .all(|peer| peer.public_key != server_key),
            "fixture must remove the explicit listener route before refresh"
        );

        server.network_changed().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let records = observer.lookup(target).await.unwrap();
                if records
                    .iter()
                    .flat_map(|record| record.peers.iter())
                    .any(|peer| peer.public_key == server_key)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("network change did not refresh the explicit listener announcement");

        observer.destroy().await.unwrap();
        server.destroy().await.unwrap();
        bootstrap.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn suspend_resume_preserves_topic_intent_and_rebuilds_listener() {
        let (_task, handle, _conn_rx) = crate::spawn(offline_swarm_config()).await.unwrap();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xAE; 32];

        handle
            .join(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();
        assert!(handle.dht().router().lock().unwrap().get(&target).is_some());

        handle.suspend().await.unwrap();
        let status = handle.status(topic).await.unwrap().unwrap();
        assert!(status.server);
        assert!(!status.client);
        assert!(handle.dht().router().lock().unwrap().get(&target).is_none());

        handle.resume().await.unwrap();
        let status = handle.status(topic).await.unwrap().unwrap();
        assert!(status.server);
        assert!(handle.dht().router().lock().unwrap().get(&target).is_some());

        handle.network_changed().await.unwrap();
        assert!(handle.status(topic).await.unwrap().is_some());
        assert!(handle.dht().router().lock().unwrap().get(&target).is_some());
        handle.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn server_unregistered_on_destroy() {
        let config = offline_swarm_config();

        let (_task, handle, _conn_rx) = crate::spawn(config).await.unwrap();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xBB; 32];

        handle
            .join(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();

        {
            let router = handle.dht().router().lock().unwrap();
            assert!(
                router.get(&target).is_some(),
                "server must be registered after join"
            );
        }

        handle.destroy().await.unwrap();
        // Hyperswarm destroy() is idempotent.
        handle.destroy().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        {
            let router = handle.dht().router().lock().unwrap();
            assert!(
                router.get(&target).is_none(),
                "server must be unregistered after destroy"
            );
        }
    }

    #[tokio::test]
    async fn force_destroy_is_idempotent_and_skips_graceful_topic_waits() {
        let (_task, handle, _conn_rx) = crate::spawn(offline_swarm_config()).await.unwrap();
        handle
            .join(
                [0xbd; 32],
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), handle.destroy_force(true))
            .await
            .expect("forced swarm destroy must complete")
            .unwrap();
        handle.destroy_force(true).await.unwrap();
    }

    #[tokio::test]
    async fn server_unregistered_on_handle_drop() {
        let config = offline_swarm_config();

        let (task, handle, _conn_rx) = crate::spawn(config).await.unwrap();
        let dht_handle = handle.dht().clone();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xCC; 32];

        handle
            .join(
                topic,
                JoinOpts {
                    server: true,
                    client: false,
                    limit: None,
                },
            )
            .await
            .unwrap();

        {
            let router = dht_handle.router().lock().unwrap();
            assert!(
                router.get(&target).is_some(),
                "server must be registered after join"
            );
        }

        drop(handle);
        drop(_conn_rx);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;

        {
            let router = dht_handle.router().lock().unwrap();
            assert!(
                router.get(&target).is_none(),
                "server must be unregistered after implicit shutdown (handle drop)"
            );
        }
    }
}
