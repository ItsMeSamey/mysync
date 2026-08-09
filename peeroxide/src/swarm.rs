use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rand::Rng;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use std::sync::Arc;

use libudx::{RuntimeHandle, UdxRuntime, UdxSocket, UdxStream};
use peeroxide_dht::crypto::hash;
use peeroxide_dht::holepuncher::{HolepunchEvent, Holepuncher};
use peeroxide_dht::hyperdht::{
    self, HyperDhtConfig, HyperDhtHandle, KeyPair, PeerConnection, ServerEvent,
};
use peeroxide_dht::hyperdht_messages::{
    encode_handshake_to_bytes, encode_holepunch_msg_to_bytes, HandshakeMessage, HolepunchInfo,
    HolepunchMessage, HolepunchPayload, NoisePayload, RelayInfo, RelayThroughInfo,
    SecretStreamInfo, UdxInfo, ERROR_ABORTED, ERROR_NONE, ERROR_VERSION_MISMATCH,
    FIREWALL_CONSISTENT, FIREWALL_OPEN, FIREWALL_RANDOM, FIREWALL_UNKNOWN,
    MODE_FROM_RELAY, MODE_FROM_SECOND_RELAY, MODE_FROM_SERVER, MODE_REPLY,
};
use peeroxide_dht::messages::Ipv4Peer;
use peeroxide_dht::noise::Keypair as NoiseKeypair;
use peeroxide_dht::noise_wrap::{NoiseWrap, NoiseWrapResult};
use peeroxide_dht::secret_stream::SecretStream;
use peeroxide_dht::secure_payload::SecurePayload;
use peeroxide_dht::socket_pool::SocketPool;

use crate::connection_set::{ConnectionInfo, ConnectionSet};
use crate::error::SwarmError;
use crate::peer_discovery::{run_discovery, DiscoveryEvent, PeerDiscoveryConfig};
use crate::peer_info::{PeerInfo, Priority};

static NEXT_STREAM_ID: AtomicU32 = AtomicU32::new(1);

fn next_stream_id() -> u32 {
    NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed)
}

const DEFAULT_MAX_PEERS: usize = 64;
const DEFAULT_MAX_PARALLEL: usize = 3;
const DEFAULT_MAX_CLIENT_CONNECTIONS: usize = usize::MAX;
const DEFAULT_MAX_SERVER_CONNECTIONS: usize = usize::MAX;

/// Per-peer firewall callback, matching Hyperswarm's `firewall` option.
///
/// Return `true` to reject the peer. Outgoing checks receive `None` for the
/// handshake payload; incoming checks receive the decoded remote Noise payload.
pub type PeerFirewall = Arc<
    dyn Fn(&[u8; 32], Option<&NoisePayload>) -> bool + Send + Sync + 'static,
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
        Duration::from_millis(base_ms.saturating_add(initial_jitter).saturating_add(timer_jitter))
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

fn should_use_configured_relay(force: bool, firewall: u64) -> bool {
    force || firewall == FIREWALL_RANDOM
}

fn should_replace_duplicate(
    local_public_key: &[u8; 32],
    remote_public_key: &[u8; 32],
    existing_is_initiator: bool,
    existing_is_outdated: bool,
    new_is_initiator: bool,
) -> bool {
    if existing_is_outdated {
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
    local_relay: bool,
    remote_relay: bool,
) -> bool {
    advertised_firewall != FIREWALL_OPEN && !local_relay && !remote_relay
}

fn server_handshake_error(payload: &NoisePayload) -> u64 {
    if payload.version != 1 {
        ERROR_VERSION_MISMATCH
    } else if payload.udx.is_none() {
        ERROR_ABORTED
    } else {
        ERROR_NONE
    }
}

fn server_holepunch_abort_payload(round: u64) -> HolepunchPayload {
    HolepunchPayload {
        error: ERROR_ABORTED,
        firewall: FIREWALL_UNKNOWN,
        round,
        connected: false,
        punching: false,
        addresses: None,
        remote_address: None,
        token: None,
        remote_token: None,
    }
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

// ── Public types ─────────────────────────────────────────────────────────────

/// Configuration for a [`Hyperswarm`](SwarmHandle) instance.
#[non_exhaustive]
pub struct SwarmConfig {
    /// Optional deterministic 32-byte seed, matching Hyperswarm's `seed` option.
    /// Ignored when [`SwarmConfig::key_pair`] is explicitly set.
    pub seed: Option<[u8; 32]>,
    /// Ed25519 key pair. Auto-generated from `seed` or randomly when `None`.
    pub key_pair: Option<KeyPair>,
    /// Underlying HyperDHT configuration.
    pub dht: HyperDhtConfig,
    /// Maximum total peer connections (default 64).
    pub max_peers: usize,
    /// Maximum concurrent outgoing connection attempts (default 3).
    pub max_parallel: usize,
    /// Maximum outgoing client connections (default unlimited).
    pub max_client_connections: usize,
    /// Maximum incoming server connections (default unlimited, matching 4.17).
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
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            seed: None,
            key_pair: None,
            dht: HyperDhtConfig::default(),
            max_peers: DEFAULT_MAX_PEERS,
            max_parallel: DEFAULT_MAX_PARALLEL,
            max_client_connections: DEFAULT_MAX_CLIENT_CONNECTIONS,
            max_server_connections: DEFAULT_MAX_SERVER_CONNECTIONS,
            backoffs: None,
            jitter: Duration::from_millis(DEFAULT_RETRY_JITTER_MS),
            firewall: 0,
            peer_firewall: None,
            relay_through: None,
            relay_address: None,
            local_connection: true,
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
            .field("remote_public_key", &short_hex(&self.peer.remote_public_key))
            .field("is_initiator", &self.is_initiator)
            .field("topics", &self.topics.len())
            .finish()
    }
}

/// Clone-able handle for controlling a running Hyperswarm.
#[derive(Clone)]
pub struct SwarmHandle {
    cmd_tx: mpsc::Sender<SwarmCommand>,
    dht: HyperDhtHandle,
    key_pair: KeyPair,
}

impl SwarmHandle {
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
    /// - **`connect` methods require a `UdxRuntime`** that is not accessible
    ///   from the public API. Use swarm-level topic joins for connection
    ///   establishment instead.
    pub fn dht(&self) -> &HyperDhtHandle {
        &self.dht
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

    /// Leave a topic, stopping discovery and unannouncing.
    pub async fn leave(&self, topic: [u8; 32]) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::Leave { topic, reply_tx })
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
            .send(SwarmCommand::JoinPeer { public_key, reply_tx })
            .await
            .map_err(|_| SwarmError::Destroyed)?;
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }

    /// Stop reconnecting to a peer previously added with [`SwarmHandle::join_peer`].
    pub async fn leave_peer(&self, public_key: [u8; 32]) -> Result<(), SwarmError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SwarmCommand::LeavePeer { public_key, reply_tx })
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
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SwarmCommand::Destroy { reply_tx })
            .await
            .is_err()
        {
            // Hyperswarm destroy() is idempotent. Once the actor is gone,
            // there is nothing left for another destroy call to do.
            return Ok(());
        }
        reply_rx.await.map_err(|_| SwarmError::ChannelClosed)?
    }
}

// ── Internal types ───────────────────────────────────────────────────────────

enum SwarmCommand {
    Join {
        topic: [u8; 32],
        server: bool,
        client: bool,
        limit: Option<usize>,
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    Leave {
        topic: [u8; 32],
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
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
    Listen {
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
    JoinPeer {
        public_key: [u8; 32],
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
        reply_tx: oneshot::Sender<Result<(), SwarmError>>,
    },
}

#[allow(dead_code)] // Fields read during leave/unannounce (future)
struct TopicState {
    is_server: bool,
    is_client: bool,
    limit: Option<usize>,
    generation: u64,
    first_announce_done: bool,
    cancel_tx: Option<oneshot::Sender<bool>>,
    task: JoinHandle<()>,
    refreshed: bool,
}

struct ActorConfig {
    max_peers: usize,
    max_parallel: usize,
    max_client_connections: usize,
    _max_server_connections: usize,
    retry_delays: [Duration; 4],
    peer_firewall: Option<PeerFirewall>,
    legacy_firewall: u64,
    relay_through: Option<[u8; 32]>,
    relay_address: Option<std::net::SocketAddr>,
    local_connection: bool,
}

struct SwarmActor {
    key_pair: KeyPair,
    dht: HyperDhtHandle,
    config: ActorConfig,
    runtime_handle: Arc<RuntimeHandle>,
    local_port: u16,

    topics: HashMap<[u8; 32], TopicState>,
    discovery_event_tx: mpsc::UnboundedSender<DiscoveryEvent>,

    peers: HashMap<[u8; 32], PeerInfo>,
    connections: ConnectionSet,
    queue: Vec<[u8; 32]>,

    conn_tx: mpsc::Sender<SwarmConnection>,

    server_registered: bool,
    listener_cancel_tx: Option<oneshot::Sender<()>>,
    listener_task: Option<JoinHandle<()>>,

    active_connects: usize,
    client_connections: usize,
    server_connections: usize,
    stats: SwarmStats,
    dht_destroyed: bool,
    next_topic_generation: u64,
    next_connection_id: u64,
    flush_waiters: Vec<oneshot::Sender<Result<(), SwarmError>>>,
    server_failure_tx: Option<mpsc::UnboundedSender<([u8; 32], u64)>>,
    connection_event_tx: mpsc::UnboundedSender<ConnectionEvent>,

    // Passive-holepunch state. When the server is firewalled, each accepted
    // handshake stages an InFlightHolepunch entry instead of immediately
    // creating a UDX connection. The entry persists across PEER_HOLEPUNCH
    // rounds (preserving SecurePayload tokens + the Holepuncher's NAT
    // analysis) and is resolved into a real SwarmConnection only when the
    // firewall hook on the puncher's primary socket commits the 4-tuple.
    connects: HashMap<u64, InFlightHolepunch>,
    pending_handshakes: HashMap<[u8; 32], u64>,
    next_holepunch_id: u64,
    passive_hp_event_tx: mpsc::UnboundedSender<PassiveHolepunchEvent>,
}

/// State carried between the initial server handshake and the moment the
/// passive Holepuncher's primary socket sees its first probe. Owned
/// directly by `SwarmActor` (single-threaded mutation, no `Arc<Mutex>`).
struct InFlightHolepunch {
    remote_pk: [u8; 32],
    /// Persists across rounds so `token()` derivation is stable per Node
    /// `lib/holepuncher.js`.
    payload: SecurePayload,
    /// `None` once `punch()` has been spawned (the task takes ownership).
    /// Round handling between spawn and punch-land only updates state that
    /// can be reconstructed from the incoming round.
    puncher: Option<Holepuncher>,
    /// Listening-mode UDX stream whose `set_firewall_hook` will commit the
    /// 4-tuple when the first probe lands.
    udx_stream: UdxStream,
    /// Local UDX stream id advertised in the initial Noise payload. Reused
    /// if HyperDHT's NAT analyzer reopens the punch socket.
    local_stream_id: u32,
    /// Remote UDX stream id from the client's initial Noise payload.
    remote_udx_id: u32,
    /// Clone of the puncher's primary `UdxSocket`. Held independently so
    /// the live UDP socket survives even after `puncher` is moved into a
    /// spawned `punch()` task, and so we have something to hand to
    /// `PeerConnection::new` when finalizing.
    udx_socket: UdxSocket,
    /// Kept verbatim from the original handshake; consumed by `SecretStream::from_session`
    /// when the punch lands.
    noise_result: NoiseWrapResult,
    /// Highest holepunch round accepted so far. Stale lower rounds never
    /// overwrite remote state; replies report this monotonic round.
    round: u64,
    /// NAT classification for the punch socket itself, not the swarm's main
    /// DHT socket. Updated after each analyzer pass before the puncher moves
    /// into its long-running probe task.
    local_firewall: u64,
    /// Whether the passive punch task has started.
    punching: bool,
    /// 10s deadline. Cancelled when the firewall hook fires or when a new
    /// handshake from the same remote_pk preempts this entry.
    abort_task: Option<JoinHandle<()>>,
    /// Long-running passive probe task after the remote asks us to punch.
    /// Aborted on success, timeout, remote abort, replacement, or shutdown.
    punch_task: Option<JoinHandle<()>>,
    /// Addresses advertised in PEER_HOLEPUNCH replies. They are derived
    /// from OUR current punch socket (reflexive samples plus LAN fallbacks),
    /// never echoed from the initiator, and are refreshed after a NAT reopen.
    local_punch_addrs: Vec<Ipv4Peer>,
}

/// Internal actor-loop events fired by the passive-holepunch path.
/// Decoupled from `SwarmCommand` because the firewall-hook closure must be
/// `FnOnce + Send + 'static` and cannot await the public command channel.
enum PassiveHolepunchEvent {
    /// Firewall hook fired — the puncher's primary socket has bound a
    /// remote 4-tuple at `addr`. Time to finalize the SecretStream.
    Punched { id: u64, addr: SocketAddr },
    /// 10s deadline elapsed without the hook firing.
    Abort { id: u64 },
}

struct ConnectAttemptResult {
    public_key: [u8; 32],
    result: Result<(PeerConnection, UdxRuntime), SwarmError>,
}

enum ConnectionEvent {
    ServerOpened {
        public_key: [u8; 32],
        connection_id: u64,
        control: libudx::UdxStreamControl,
        accepted_tx: oneshot::Sender<Option<Vec<[u8; 32]>>>,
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
    let key_pair = select_key_pair(config.key_pair, config.seed);
    let runtime = UdxRuntime::new()?;

    let (dht_join, dht, server_rx) = hyperdht::spawn(&runtime, config.dht).await?;
    dht.bootstrapped().await?;

    let local_port = dht.dht().local_port().await?;
    // Fetch the actual port of the socket the server-side firewall hook
    // listens on (matches `dht.server_socket()` = primary_socket port). This
    // is what we must advertise in `addresses4` so the receiver dials the
    // same UDP socket where the sender's UDX demux is registered. For
    // firewalled nodes (default) this is the client_socket port, NOT the
    // dht `local_port` (which is the server_socket port).
    let primary_socket_port = match dht.server_socket().await? {
        Some(s) => match s.local_addr().await {
            Ok(addr) => addr.port(),
            Err(_) => local_port,
        },
        None => local_port,
    };
    tracing::info!(
        target: "peeroxide::_events::swarm::started",
        port = local_port,
        primary_port = primary_socket_port,
        "swarm started"
    );

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (conn_tx, conn_rx) = mpsc::channel(64);
    let (discovery_event_tx, discovery_event_rx) = mpsc::unbounded_channel();
    let (connection_event_tx, connection_event_rx) = mpsc::unbounded_channel();
    let (passive_hp_event_tx, passive_hp_event_rx) = mpsc::unbounded_channel();

    let handle_dht = dht.clone();
    let handle_key_pair = key_pair.clone();

    let retry_delays = build_retry_delays(config.backoffs, config.jitter);

    let actor = SwarmActor {
        key_pair,
        dht,
        config: ActorConfig {
            max_peers: config.max_peers,
            max_parallel: config.max_parallel,
            max_client_connections: config.max_client_connections,
            _max_server_connections: config.max_server_connections,
            retry_delays,
            peer_firewall: config.peer_firewall.clone(),
            legacy_firewall: config.firewall,
            relay_through: config.relay_through,
            relay_address: config.relay_address,
            local_connection: config.local_connection,
        },
        runtime_handle: runtime.handle(),
        local_port: primary_socket_port,
        topics: HashMap::new(),
        discovery_event_tx,
        peers: HashMap::new(),
        connections: ConnectionSet::new(),
        queue: Vec::new(),
        conn_tx,
        server_registered: false,
        listener_cancel_tx: None,
        listener_task: None,
        active_connects: 0,
        client_connections: 0,
        server_connections: 0,
        stats: SwarmStats::default(),
        dht_destroyed: false,
        next_topic_generation: 1,
        next_connection_id: 1,
        flush_waiters: Vec::new(),
        server_failure_tx: None,
        connection_event_tx,
        connects: HashMap::new(),
        pending_handshakes: HashMap::new(),
        next_holepunch_id: 0,
        passive_hp_event_tx,
    };

    // Keep the DHT runtime alive for the swarm's lifetime.
    // We must await dht_join AFTER actor.run() (which calls dht.destroy()),
    // so the DhtNode finishes closing its IO sockets before we drop the runtime.
    let join = tokio::spawn(async move {
        actor
            .run(
                cmd_rx,
                discovery_event_rx,
                server_rx,
                connection_event_rx,
                passive_hp_event_rx,
            )
            .await;
        let _ = dht_join.await;
        drop(runtime);
    });

    let handle = SwarmHandle {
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
        mut discovery_rx: mpsc::UnboundedReceiver<DiscoveryEvent>,
        mut server_rx: mpsc::UnboundedReceiver<ServerEvent>,
        mut connection_event_rx: mpsc::UnboundedReceiver<ConnectionEvent>,
        mut passive_hp_event_rx: mpsc::UnboundedReceiver<PassiveHolepunchEvent>,
    ) {
        let (connect_result_tx, mut connect_result_rx) =
            mpsc::unbounded_channel::<ConnectAttemptResult>();
        // Reverse channel: spawned create_server_connection tasks signal back
        // on failure so the actor can release the pre-emptively reserved
        // `connections` slot. Without this, a single failed handshake stream
        // would lock that peer's slot forever, blocking any retry from a
        // different relay path.
        let (server_failure_tx, mut server_failure_rx) =
            mpsc::unbounded_channel::<([u8; 32], u64)>();
        self.server_failure_tx = Some(server_failure_tx);

        loop {
            tokio::select! {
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
                failed = server_failure_rx.recv() => {
                    if let Some((pk, id)) = failed {
                        if self.connections.remove_if_id(&pk, id) {
                            tracing::debug!(pk = %short_hex(&pk), "server: stream failed, released pending connection slot");
                        }
                        self.gc_peers();
                        self.attempt_connections(&connect_result_tx);
                        self.check_flush_waiters();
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
            }
        }

        // Implicit shutdown (all handles dropped) follows the same cleanup
        // path as `destroy()`: wait for discovery workers to unannounce, then
        // stop the persistent public-key listener before destroying the DHT.
        let _ = self.clear_topics().await;
        self.stop_listening().await;
        self.destroy_connections();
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
            SwarmCommand::Leave { topic, reply_tx } => {
                let result = self.do_leave(topic).await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::Status { topic, reply_tx } => {
                let _ = reply_tx.send(self.topic_status(topic));
                false
            }
            SwarmCommand::Topics { reply_tx } => {
                let mut topics: Vec<_> = self
                    .topics
                    .keys()
                    .copied()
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
            SwarmCommand::Listen { reply_tx } => {
                let result = self.ensure_listening().await;
                let _ = reply_tx.send(result);
                false
            }
            SwarmCommand::JoinPeer {
                public_key,
                reply_tx,
            } => {
                let result = self.do_join_peer(public_key, connect_result_tx);
                let _ = reply_tx.send(result);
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
            SwarmCommand::Destroy { reply_tx } => {
                let cleanup = self.clear_topics().await;
                self.stop_listening().await;
                self.destroy_inflight_holepunches();
                self.destroy_connections();
                let destroy = self.dht.destroy().await.map_err(SwarmError::from);
                self.dht_destroyed = true;
                let result = cleanup.and(destroy);
                let _ = reply_tx.send(result);
                true
            }
        }
    }

    fn topic_status(&self, topic: [u8; 32]) -> Option<TopicStatus> {
        self.topics.get(&topic).map(|state| TopicStatus {
            topic,
            server: state.is_server,
            client: state.is_client,
            limit: state.limit,
            refreshed: state.refreshed,
        })
    }

    async fn ensure_listening(&mut self) -> Result<(), SwarmError> {
        if self.listener_task.is_some() {
            return Ok(());
        }

        let target = hash(&self.key_pair.public_key);
        if !self.server_registered {
            self.dht.register_server(&target);
            self.server_registered = true;
        }

        // HyperDHT's public-key announcer stores an empty peer relay list.
        // The successful DHT nodes themselves become `server.relayAddresses`
        // and are tracked by HyperDhtHandle::current_relay_addresses().
        let self_record_relays: Vec<Ipv4Peer> = Vec::new();
        if let Err(err) = self
            .dht
            .announce(target, &self.key_pair, &self_record_relays)
            .await
        {
            self.dht.unregister_server(&target);
            self.server_registered = false;
            return Err(err.into());
        }

        let dht = self.dht.clone();
        let key_pair = self.key_pair.clone();
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        self.listener_cancel_tx = Some(cancel_tx);
        self.listener_task = Some(tokio::spawn(async move {
            loop {
                // HyperDHT's Announcer performs a full relay refresh roughly
                // every five minutes (100 x 3-second liveness rounds). We do
                // not yet have its per-relay ping loop, so refreshing at the
                // same cadence avoids keeping dead relay state for a full
                // topic-discovery interval.
                let delay = Duration::from_secs(300);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {
                        let _ = dht.announce(target, &key_pair, &[]).await;
                    }
                    _ = &mut cancel_rx => break,
                }
            }
            let _ = dht.unannounce(target, &key_pair).await;
        }));
        Ok(())
    }

    async fn stop_listening(&mut self) {
        if let Some(cancel) = self.listener_cancel_tx.take() {
            let _ = cancel.send(());
        }
        if let Some(task) = self.listener_task.take() {
            let _ = task.await;
        }
        if self.server_registered {
            let target = hash(&self.key_pair.public_key);
            self.dht.unregister_server(&target);
            self.server_registered = false;
        }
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

        if server {
            self.ensure_listening().await?;
        }

        let mut new_server = server;
        let mut new_client = client;
        let mut first_announce_done = false;
        if let Some(existing) = self.topics.get(&topic) {
            new_server |= existing.is_server;
            new_client |= existing.is_client;
            first_announce_done = existing.first_announce_done || existing.is_server;
            if new_server == existing.is_server
                && new_client == existing.is_client
                && limit == existing.limit
            {
                return Ok(());
            }
        }

        if let Some(mut old) = self.topics.remove(&topic) {
            if let Some(cancel) = old.cancel_tx.take() {
                // A generation restart (role promotion / limit change) keeps
                // an existing server announcement live. Only an actual leave
                // should unannounce, matching PeerDiscovery.refresh().
                let _ = cancel.send(false);
            }
            let _ = old.task.await;
        }

        let generation = self.next_topic_generation;
        self.next_topic_generation = self.next_topic_generation.wrapping_add(1).max(1);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let task = tokio::spawn(run_discovery(
            PeerDiscoveryConfig {
                topic,
                generation,
                is_server: new_server,
                is_client: new_client,
                first_announce: new_server && !first_announce_done,
                limit,
            },
            self.dht.clone(),
            self.key_pair.clone(),
            self.discovery_event_tx.clone(),
            cancel_rx,
        ));

        self.topics.insert(
            topic,
            TopicState {
                is_server: new_server,
                is_client: new_client,
                limit,
                generation,
                first_announce_done: first_announce_done || new_server,
                cancel_tx: Some(cancel_tx),
                task,
                refreshed: false,
            },
        );
        Ok(())
    }

    async fn do_leave(&mut self, topic: [u8; 32]) -> Result<(), SwarmError> {
        if let Some(mut state) = self.topics.remove(&topic) {
            if let Some(cancel) = state.cancel_tx.take() {
                let _ = cancel.send(true);
            }
            let _ = state.task.await;
            // Hyperswarm keeps PeerInfo.topics as historical metadata. A
            // left topic remains in that list, while retry/queue decisions
            // consult the currently active discovery map.
            let topics = &self.topics;
            let peers = &self.peers;
            self.queue.retain(|pk| {
                peers.get(pk).is_some_and(|info| {
                    info.explicit
                        || info.topics.iter().any(|t| {
                            topics.get(t).is_some_and(|state| state.is_client)
                        })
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
        let topics: Vec<_> = self.topics.keys().copied().collect();
        for topic in topics {
            self.do_leave(topic).await?;
        }
        Ok(())
    }

    fn do_join_peer(
        &mut self,
        public_key: [u8; 32],
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) -> Result<(), SwarmError> {
        if public_key == self.key_pair.public_key {
            return Ok(());
        }
        let info = self
            .peers
            .entry(public_key)
            .or_insert_with(|| PeerInfo::new(public_key, Vec::new()));
        info.explicit = true;
        info.reconnecting = true;
        if !self.connections.has(&public_key) && !info.connecting && !info.is_waiting() {
            if info.update_priority() {
                info.queued = true;
                if !self.queue.contains(&public_key) {
                    self.queue.push(public_key);
                }
            }
        }
        self.attempt_connections(connect_result_tx);
        Ok(())
    }

    fn do_leave_peer(&mut self, public_key: [u8; 32]) {
        if let Some(info) = self.peers.get_mut(&public_key) {
            info.explicit = false;
            let has_active_client_topic = info
                .topics
                .iter()
                .any(|topic| self.topics.get(topic).is_some_and(|state| state.is_client));
            if !has_active_client_topic && info.queued {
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
            DiscoveryEvent::PeerFound {
                public_key,
                relay_addresses,
                topic,
                generation,
            } => {
                let Some(topic_state) = self.topics.get(&topic) else {
                    return;
                };
                if topic_state.generation != generation || !topic_state.is_client {
                    return;
                }
                if public_key == self.key_pair.public_key {
                    return;
                }

                let info = self
                    .peers
                    .entry(public_key)
                    .or_insert_with(|| PeerInfo::new(public_key, relay_addresses.clone()));

                apply_discovery_peer_update(info, relay_addresses, topic);

                // Hyperswarm records topic membership even for an already-open
                // connection, but does not enqueue a duplicate connection.
                if self.connections.has(&public_key) {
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
                self.attempt_connections(connect_result_tx);
                self.check_flush_waiters();
            }
            DiscoveryEvent::RetryReady { public_key } => {
                let Some(info) = self.peers.get_mut(&public_key) else {
                    return;
                };
                info.set_waiting(false);
                if self.connections.has(&public_key) || info.connecting {
                    return;
                }
                let wanted = info.explicit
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
                    if !self.queue.contains(&public_key) {
                        self.queue.push(public_key);
                    }
                }
                self.attempt_connections(connect_result_tx);
                self.check_flush_waiters();
            }
        }
    }

    fn destroy_inflight_holepunches(&mut self) {
        for (_, mut entry) in self.connects.drain() {
            if let Some(task) = entry.abort_task.take() {
                task.abort();
            }
            if let Some(task) = entry.punch_task.take() {
                task.abort();
            }
            if let Some(mut puncher) = entry.puncher.take() {
                puncher.destroy();
            }
        }
        self.pending_handshakes.clear();
    }

    fn destroy_connections(&mut self) {
        for control in self.connections.controls() {
            control.destroy();
        }
    }

    fn gc_peers(&mut self) {
        let connections = &self.connections;
        self.peers.retain(|pk, info| connections.has(pk) || !info.should_gc());
    }

    fn reserve_connection_slot(
        &mut self,
        public_key: [u8; 32],
        is_initiator: bool,
        opened: bool,
        control: Option<libudx::UdxStreamControl>,
    ) -> Option<u64> {
        let mut replaced_open_client = false;
        if let Some((existing_is_initiator, existing_opened, existing_control)) = self
            .connections
            .get(&public_key)
            .map(|existing| (
                existing.is_initiator,
                existing.opened,
                existing.control.clone(),
            ))
        {
            let existing_is_outdated = existing_control.as_ref().is_some_and(|control| {
                control.raw_bytes_read() > 0 && control.raw_bytes_written() > 0
            });
            if !should_replace_duplicate(
                &self.key_pair.public_key,
                &public_key,
                existing_is_initiator,
                existing_is_outdated,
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
            },
        );
        Some(connection_id)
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
        factor.saturating_mul(self.connections.len() + self.active_connects) < self.config.max_peers
    }

    fn can_start_normal_connect(&self) -> bool {
        self.active_connects < self.config.max_parallel
            && self.within_max_peers()
            && self.client_connections + self.active_connects < self.config.max_client_connections
    }

    fn attempt_connections(
        &mut self,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) {
        loop {
            if self.active_connects >= self.config.max_parallel || self.queue.is_empty() {
                break;
            }

            self.queue.sort_by(|a, b| {
                let ia = self.peers.get(a);
                let ib = self.peers.get(b);
                let explicit_cmp = ib.map_or(false, |i| i.explicit).cmp(&ia.map_or(false, |i| i.explicit));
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

            if self.connections.has(&pk) {
                if let Some(info) = self.peers.get_mut(&pk) {
                    info.queued = false;
                }
                continue;
            }

            if let Some(firewall) = &self.config.peer_firewall {
                if firewall(&pk, None) {
                    if let Some(info) = self.peers.get_mut(&pk) {
                        info.queued = false;
                        if !info.banned {
                            info.banned = true;
                            self.stats.banned_peers = self.stats.banned_peers.saturating_add(1);
                        }
                    }
                    continue;
                }
            }

            let (relay_addrs, force_relaying) = if let Some(info) = self.peers.get_mut(&pk) {
                info.queued = false;
                info.connecting = true;
                (info.relay_addresses.clone(), info.force_relaying)
            } else {
                continue;
            };

            self.active_connects += 1;
            self.stats.connects.client.attempted =
                self.stats.connects.client.attempted.saturating_add(1);
            self.stats.updates = self.stats.updates.saturating_add(1);
            let dht = self.dht.clone();
            let key_pair = self.key_pair.clone();
            let result_tx = connect_result_tx.clone();
            let rh = self.runtime_handle.clone();
            let mut connect_opts = peeroxide_dht::hyperdht::ConnectOpts::default();
            connect_opts.local_connection = self.config.local_connection;
            let configured_relay = self.config.relay_through;

            tokio::spawn(async move {
                let conn_runtime = UdxRuntime::shared(rh);
                if configured_relay.is_some() {
                    let firewall = dht.firewalled().await.unwrap_or(FIREWALL_UNKNOWN);
                    if should_use_configured_relay(force_relaying, firewall) {
                        connect_opts.relay_through = configured_relay;
                    }
                }
                tracing::debug!(pk = %short_hex(&pk), "connecting to peer");
                match dht
                    .connect_with_options(&key_pair, pk, &relay_addrs, &conn_runtime, connect_opts)
                    .await
                {
                    Ok(conn) => {
                        let _ = result_tx.send(ConnectAttemptResult {
                            public_key: pk,
                            result: Ok((conn, conn_runtime)),
                        });
                    }
                    Err(e) => {
                        let _ = result_tx.send(ConnectAttemptResult {
                            public_key: pk,
                            result: Err(SwarmError::Dht(e)),
                        });
                    }
                }
            });
        }
    }

    fn handle_connect_result(
        &mut self,
        result: ConnectAttemptResult,
        connect_result_tx: &mpsc::UnboundedSender<ConnectAttemptResult>,
    ) {
        self.active_connects = self.active_connects.saturating_sub(1);

        if let Some(info) = self.peers.get_mut(&result.public_key) {
            info.connecting = false;
        }

        match result.result {
            Ok((mut conn, runtime)) => {
                let pk = result.public_key;

                // Hyperswarm's deterministic tie-break prefers the connection
                // whose initiator is the lexicographically larger public key.
                let control = conn.transport_control();
                let Some(connection_id) = self.reserve_connection_slot(
                    pk,
                    true,
                    true,
                    Some(control),
                ) else {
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
                    tracing::warn!("connection channel full, dropping connection");
                }
            }
            Err(e) => {
                self.stats.connects.client.closed =
                    self.stats.connects.client.closed.saturating_add(1);
                self.stats.updates = self.stats.updates.saturating_add(1);
                tracing::debug!(pk = %short_hex(&result.public_key), err = %e, "connect failed");
                let force_relaying = self.config.relay_through.is_some() && should_force_relaying(&e);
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
            let _ = event_tx.send(ConnectionEvent::Closed {
                public_key,
                connection_id,
                is_initiator,
            });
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
                connection_id,
                control,
                accepted_tx,
            } => {
                if !self
                    .connections
                    .mark_opened(&public_key, connection_id, control)
                {
                    let _ = accepted_tx.send(None);
                    return;
                }
                self.server_connections += 1;
                self.stats.connects.server.opened =
                    self.stats.connects.server.opened.saturating_add(1);
                self.stats.updates = self.stats.updates.saturating_add(1);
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
                let _ = accepted_tx.send(Some(topics));
            }
            ConnectionEvent::Closed {
                public_key,
                connection_id,
                is_initiator,
            } => {
                if !self.connections.remove_if_id(&public_key, connection_id) {
                    return;
                }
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
        info.set_waiting(true);
        let event_tx = self.discovery_event_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(DiscoveryEvent::RetryReady { public_key: pk });
        });
    }

    async fn nat_firewall(&self) -> u64 {
        if self.config.legacy_firewall != FIREWALL_UNKNOWN {
            self.config.legacy_firewall
        } else {
            self.dht.firewalled().await.unwrap_or(FIREWALL_UNKNOWN)
        }
    }

    async fn handshake_firewall(&self) -> u64 {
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
                self.handle_server_handshake(msg, from, peer_address, reply_tx).await;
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
            _ => {}
        }
    }

    async fn handle_server_handshake(
        &mut self,
        msg: HandshakeMessage,
        from: Ipv4Peer,
        peer_address: Option<Ipv4Peer>,
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    ) {
        let initial_client_address = peer_address.clone().unwrap_or_else(|| from.clone());
        let is_forwarded = peer_address.is_some();

        if is_forwarded {
            tracing::debug!(
                relay = %format!("{}:{}", from.host, from.port),
                peer = %format!("{}:{}", initial_client_address.host, initial_client_address.port),
                "server handshake: forwarded — dialing peer_address"
            );
        }

        let noise_kp = NoiseKeypair {
            public_key: self.key_pair.public_key,
            secret_key: self.key_pair.secret_key,
        };

        let mut nw = NoiseWrap::new_responder(noise_kp);

        let remote_payload = match nw.recv(&msg.noise) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(err = %e, "server handshake: noise recv failed");
                let _ = reply_tx.send(None);
                return;
            }
        };

        let reply_error = server_handshake_error(&remote_payload);

        let remote_noise_pk = nw.remote_public_key().copied();
        if let Some(remote_pk) = remote_noise_pk {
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
                }
                let _ = reply_tx.send(None);
                return;
            }
        }

        let client_address = initial_client_address;

        let local_stream_id = next_stream_id();
        let nat_firewall = self.nat_firewall().await;
        let reply_firewall = self.handshake_firewall().await;

        // Hyperswarm's static `relayThrough` selector returns the configured
        // relay on the server side only when the DHT is randomized. A remote
        // peer's explicit relayThrough request is handled separately below.
        let selected_local_relay = if should_use_configured_relay(false, nat_firewall) {
            self.config.relay_through
        } else {
            None
        };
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
        // UNKNOWN. Keep relay-through requests exclusive for now: the JS
        // implementation can race a relay with a later direct upgrade, while
        // this Rust path currently transfers ownership to one transport path.
        let attempt_holepunch = reply_error == ERROR_NONE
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
            match self
                .try_setup_passive_holepunch(
                    remote_payload.firewall,
                    local_stream_id,
                    remote_payload.udx.as_ref(),
                )
                .await
            {
                Ok(setup) => Some(setup),
                Err(e) => {
                    tracing::debug!(err = %e, "passive holepunch setup failed; sending direct-path reply");
                    None
                }
            }
        } else {
            None
        };

        // addresses4 advertised in our noise reply: real LAN interfaces
        // (Node parity, `hyperdht/lib/server.js:277-284`). The port we
        // pair with each address is the puncher socket's bound port when
        // a passive holepunch is staged — that's where the firewall hook
        // is registered, so same-host receivers dialling it land on a
        // real punch. Otherwise advertise the DHT primary socket port.
        let advertise_port = holepunch_setup
            .as_ref()
            .map_or(self.local_port, |s| s.puncher_port);
        let addresses4 = self.dht.noise_addresses4(advertise_port).await;

        let holepunch_info = holepunch_setup.as_ref().map(|setup| {
            let relays = self.dht.current_relays();
            HolepunchInfo {
                id: setup.id,
                relays,
            }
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
                reusable_socket: false,
                id: if reply_error == ERROR_NONE {
                    u64::from(local_stream_id)
                } else {
                    0
                },
                seq: 0,
            }),
            secret_stream: Some(SecretStreamInfo { version: 1 }),
            relay_through: relay_through_info,
            relay_addresses: (!server_relay_addresses.is_empty())
                .then_some(server_relay_addresses),
        };

        let noise_reply = match nw.send(&reply_payload) {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!(err = %e, "server handshake: noise send failed");
                if let Some(setup) = holepunch_setup {
                    setup.abort_task.abort();
                }
                let _ = reply_tx.send(None);
                return;
            }
        };

        let nw_result = match nw.finalize() {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(err = %e, "server handshake: noise finalize failed");
                if let Some(setup) = holepunch_setup {
                    setup.abort_task.abort();
                }
                let _ = reply_tx.send(None);
                return;
            }
        };

        // Encode reply with mode + peer_address derived from inbound mode.
        // Per Node `lib/server.js _addHandshake`:
        //   - inbound FROM_CLIENT → respond MODE_REPLY (direct reply path).
        //   - inbound FROM_RELAY / FROM_SECOND_RELAY → respond MODE_FROM_SERVER
        //     with peer_address pointing to the originating client (carried in
        //     the inbound msg.peer_address). The dht layer will dispatch this
        //     via dht.relay_with_tid back to the FE-holder, which then routes
        //     a tid-preserved REPLY to the receiver.
        let (reply_mode, reply_peer_address) = match msg.mode {
            MODE_FROM_RELAY | MODE_FROM_SECOND_RELAY => {
                (MODE_FROM_SERVER, peer_address.clone())
            }
            _ => (MODE_REPLY, None),
        };

        let reply_msg = HandshakeMessage {
            mode: reply_mode,
            noise: noise_reply,
            peer_address: reply_peer_address,
            relay_address: None,
        };
        let reply_bytes = encode_handshake_to_bytes(&reply_msg).ok();
        if let (Some(reply_value), Some(setup)) = (reply_bytes.as_ref(), holepunch_setup.as_ref()) {
            // HyperDHT's server sets `replyFromPuncher` when the reply
            // stages a passive puncher. For routed handshakes this makes
            // the FROM_SERVER leg originate from the punch socket, so the
            // FE-holder reports the server's actual punch address back to
            // the client. Direct replies use the same socket override.
            self.dht
                .set_server_reply_socket(reply_value, setup.udx_socket.clone());
        }
        if let Err(unsent) = reply_tx.send(reply_bytes) {
            if let Some(reply_value) = unsent.as_ref() {
                self.dht.clear_server_reply_socket(reply_value);
            }
        }

        let remote_pk = nw_result.remote_public_key;

        if reply_error != ERROR_NONE {
            return;
        }

        // If we staged a passive holepunch above, hand ownership of the
        // staged state into the actor's `connects` map and return. Slot
        // accounting (self.connections.add) is deferred until the firewall
        // hook fires — see `PassiveHolepunchEvent::Punched` handling.
        if let Some(setup) = holepunch_setup {
            self.commit_passive_holepunch(setup, remote_pk, nw_result);
            return;
        }

        let remote_udx = match remote_payload.udx {
            Some(u) => u,
            None => {
                tracing::debug!("server: no UDX info in handshake");
                return;
            }
        };

        let connection_id = self.reserve_connection_slot(remote_pk, false, false, None);
        if connection_id.is_none() {
            // HyperDHT has already completed the Noise handshake at this point.
            // Hyperswarm still materializes the losing candidate transport and
            // destroys it as a duplicate, so the remote side observes a clean
            // close instead of timing out against an absent UDX stream.
            tracing::debug!(pk = %short_hex(&remote_pk), "server: dedup keeping existing connection; opening loser only to close it cleanly");
        }
        let conn_tx = self.conn_tx.clone();
        let connection_event_tx = self.connection_event_tx.clone();

        let relay_request = select_server_relay_request(
            self.config.relay_through,
            relay_token,
            self.config.relay_address,
            remote_payload.relay_through.as_ref(),
            remote_payload.relay_addresses.as_deref(),
        );

        if let Some(relay_request) = relay_request {
            let dht = self.dht.clone();
            let key_pair = self.key_pair.clone();
            let rh = self.runtime_handle.clone();
            let failure_tx = self.server_failure_tx.clone();
            tokio::spawn(async move {
                match create_server_relay_connection(
                    rh,
                    dht,
                    key_pair,
                    relay_request.public_key,
                    relay_request.direct_address,
                    &relay_request.address_hints,
                    relay_request.token,
                    relay_request.is_initiator,
                    nw_result,
                )
                .await
                {
                    Ok((mut conn, runtime)) => {
                        let Some(connection_id) = connection_id else {
                            conn.transport_control().destroy();
                            return;
                        };
                        let (accepted_tx, accepted_rx) = oneshot::channel();
                        if connection_event_tx
                            .send(ConnectionEvent::ServerOpened {
                                public_key: remote_pk,
                                connection_id,
                                control: conn.transport_control(),
                                accepted_tx,
                            })
                            .is_err()
                        {
                            conn.transport_control().destroy();
                            return;
                        }
                        let topics = match accepted_rx.await {
                            Ok(Some(topics)) => topics,
                            _ => {
                                conn.transport_control().destroy();
                                return;
                            }
                        };
                        if let Some(close_rx) = conn.take_close_signal() {
                            let event_tx = connection_event_tx.clone();
                            tokio::spawn(async move {
                                let _ = close_rx.await;
                                let _ = event_tx.send(ConnectionEvent::Closed {
                                    public_key: remote_pk,
                                    connection_id,
                                    is_initiator: false,
                                });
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
                        if let (Some(tx), Some(connection_id)) = (failure_tx, connection_id) {
                            let _ = tx.send((remote_pk, connection_id));
                        }
                    }
                }
            });
        } else {
            let connection_event_tx = self.connection_event_tx.clone();
            let rh = self.runtime_handle.clone();
            let dht = self.dht.clone();
            let client_addr_for_task = client_address.clone();
            let failure_tx = self.server_failure_tx.clone();
            tokio::spawn(async move {
                match create_server_connection(rh, dht, local_stream_id, &remote_udx, &client_addr_for_task, &nw_result)
                    .await
                {
                    Ok((mut conn, runtime)) => {
                        let Some(connection_id) = connection_id else {
                            conn.transport_control().destroy();
                            return;
                        };
                        let (accepted_tx, accepted_rx) = oneshot::channel();
                        if connection_event_tx
                            .send(ConnectionEvent::ServerOpened {
                                public_key: remote_pk,
                                connection_id,
                                control: conn.transport_control(),
                                accepted_tx,
                            })
                            .is_err()
                        {
                            conn.transport_control().destroy();
                            return;
                        }
                        let topics = match accepted_rx.await {
                            Ok(Some(topics)) => topics,
                            _ => {
                                conn.transport_control().destroy();
                                return;
                            }
                        };
                        if let Some(close_rx) = conn.take_close_signal() {
                            let event_tx = connection_event_tx.clone();
                            tokio::spawn(async move {
                                let _ = close_rx.await;
                                let _ = event_tx.send(ConnectionEvent::Closed {
                                    public_key: remote_pk,
                                    connection_id,
                                    is_initiator: false,
                                });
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
                        if let (Some(tx), Some(connection_id)) = (failure_tx, connection_id) {
                            let _ = tx.send((remote_pk, connection_id));
                        }
                    }
                }
            });
        }
    }

    fn all_topics_refreshed(&self) -> bool {
        self.topics.values().all(|t| t.refreshed)
    }

    fn has_connectable_queued_peer(&self) -> bool {
        if self.active_connects >= self.config.max_parallel {
            return false;
        }
        self.queue.iter().any(|pk| {
            self.peers.get(pk).is_some_and(|info| {
                info.explicit || self.can_start_normal_connect()
            })
        })
    }

    fn is_flushed(&self) -> bool {
        self.all_topics_refreshed()
            && self.active_connects == 0
            && !self.has_connectable_queued_peer()
    }

    fn check_flush_waiters(&mut self) {
        if self.is_flushed() {
            for waiter in self.flush_waiters.drain(..) {
                let _ = waiter.send(Ok(()));
            }
        }
    }

    /// Stage a passive Holepuncher, create its listening UdxStream, wire
    /// the firewall hook, and arm the 10s abort timer — all the work that
    /// must happen *before* the handshake reply goes out (the reply has
    /// to advertise the puncher's bound port and the session id).
    async fn try_setup_passive_holepunch(
        &mut self,
        remote_firewall: u64,
        local_stream_id: u32,
        remote_udx: Option<&UdxInfo>,
    ) -> Result<HolepunchSetup, SwarmError> {
        use peeroxide_dht::hyperdht::HyperDhtError;

        let remote_udx = remote_udx.ok_or_else(|| {
            SwarmError::Dht(HyperDhtError::HandshakeFailed(
                "passive holepunch: client did not advertise UDX info".into(),
            ))
        })?;

        let remote_id = u32::try_from(remote_udx.id).map_err(|_| {
            SwarmError::Dht(HyperDhtError::StreamEstablishment(
                "remote UDX id out of u32 range".into(),
            ))
        })?;

        let pool = SocketPool::new("0.0.0.0".into());
        let runtime = UdxRuntime::shared(self.runtime_handle.clone());

        // Per the Holepuncher contract this is_initiator=false, firewalled=true
        // construction is the passive side of the punch. The HolepunchEvent
        // channel is intentionally discarded (`_event_rx` is dropped): the
        // passive puncher never emits `Connected` itself — the libudx
        // firewall hook on its primary socket is the authoritative
        // punch-landed signal for the server side.
        let (event_tx, _event_rx) = mpsc::unbounded_channel::<HolepunchEvent>();
        let mut puncher = Holepuncher::new(&pool, &runtime, true, false, remote_firewall, event_tx)
            .await
            .map_err(|e| {
                SwarmError::Dht(HyperDhtError::HandshakeFailed(format!(
                    "passive holepunch: socket pool acquire failed: {e}"
                )))
            })?;

        // Seed the passive puncher's NAT BEFORE punch() can run. auto_sample
        // takes ownership of the puncher socket's dht_reply_rx and must be
        // the only consumer — running it first guarantees that. Without this
        // the passive NAT stays UNKNOWN and the coerce_firewall revert
        // (removing UNKNOWN→CONSISTENT) would break the passive punch path.
        // Mirrors Node lib/holepuncher.js:13-20.
        let _added = puncher.auto_sample(self.dht.dht()).await;

        let socket_ref = puncher.primary_socket().ok_or_else(|| {
            SwarmError::Dht(HyperDhtError::StreamEstablishment(
                "puncher returned no primary socket".into(),
            ))
        })?;
        let socket = socket_ref.socket.clone();
        let socket_addr = socket.local_addr().await.map_err(|e| {
            SwarmError::Dht(HyperDhtError::StreamEstablishment(format!(
                "puncher socket local_addr failed: {e}"
            )))
        })?;
        let puncher_port = socket_addr.port();

        let udx_stream = runtime.create_stream(local_stream_id).await?;

        let holepunch_id = self.next_holepunch_id;
        self.next_holepunch_id = self.next_holepunch_id.wrapping_add(1);

        // Single-fire hook: the FIRST inbound packet whose 4-tuple matches
        // (local_id == this stream, source is currently unknown) commits
        // the remote address and unblocks the connection. The closure must
        // be FnOnce + Send + 'static, so we send the result to the actor
        // through an mpsc channel rather than awaiting anything inline.
        let event_tx = self.passive_hp_event_tx.clone();
        udx_stream.set_firewall_hook(&socket, remote_id, move |_sock, port, ip| {
            let addr = SocketAddr::new(ip, port);
            let _ = event_tx.send(PassiveHolepunchEvent::Punched {
                id: holepunch_id,
                addr,
            });
            true
        })?;

        let abort_tx = self.passive_hp_event_tx.clone();
        let abort_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let _ = abort_tx.send(PassiveHolepunchEvent::Abort { id: holepunch_id });
        });

        Ok(HolepunchSetup {
            id: holepunch_id,
            puncher_port,
            puncher,
            udx_stream,
            local_stream_id,
            remote_udx_id: remote_id,
            udx_socket: socket,
            abort_task,
        })
    }

    /// Move a successfully-staged setup into the `connects` map. Performs
    /// remote_pk dedup: if a previous handshake from this same peer is
    /// still in-flight, its puncher/stream/timer are dropped here so the
    /// new entry replaces them cleanly.
    fn commit_passive_holepunch(
        &mut self,
        setup: HolepunchSetup,
        remote_pk: [u8; 32],
        noise_result: NoiseWrapResult,
    ) {
        if let Some(old_id) = self.pending_handshakes.insert(remote_pk, setup.id) {
            if let Some(mut old_entry) = self.connects.remove(&old_id) {
                if let Some(task) = old_entry.abort_task.take() {
                    task.abort();
                }
                if let Some(task) = old_entry.punch_task.take() {
                    task.abort();
                }
                if let Some(mut puncher) = old_entry.puncher.take() {
                    puncher.destroy();
                }
                tracing::debug!(
                    pk = %short_hex(&remote_pk),
                    old_id,
                    new_id = setup.id,
                    "passive holepunch: replacing stale in-flight entry"
                );
            }
        }

        let payload = SecurePayload::new(noise_result.holepunch_secret);

        // Holepunch payload `addresses` list (Algorithm B): prefer
        // autoSample-derived reflexive samples on the puncher; fall
        // back to local LAN interfaces when autoSample produced none.
        // Mirrors Node `hyperdht/lib/holepuncher.js:221-227`.
        let local_punch_addrs = setup.puncher.punch_addresses(setup.puncher_port);
        let local_firewall = setup.puncher.firewall();

        self.connects.insert(
            setup.id,
            InFlightHolepunch {
                remote_pk,
                payload,
                puncher: Some(setup.puncher),
                udx_stream: setup.udx_stream,
                local_stream_id: setup.local_stream_id,
                remote_udx_id: setup.remote_udx_id,
                udx_socket: setup.udx_socket,
                noise_result,
                round: 0,
                local_firewall,
                punching: false,
                abort_task: Some(setup.abort_task),
                punch_task: None,
                local_punch_addrs,
            },
        );
    }

    fn abort_passive_holepunch_reply(
        &mut self,
        msg: &HolepunchMessage,
        peer_address: &Ipv4Peer,
    ) -> Option<Vec<u8>> {
        let (remote_pk, reply_bytes) = {
            let entry = self.connects.get(&msg.id)?;
            let payload = entry
                .payload
                .encrypt(&server_holepunch_abort_payload(entry.round))
                .ok()?;
            let (mode, id) = match msg.mode {
                MODE_FROM_RELAY | MODE_FROM_SECOND_RELAY => (MODE_FROM_SERVER, 0),
                _ => (MODE_REPLY, msg.id),
            };
            let reply = HolepunchMessage {
                mode,
                id,
                payload,
                peer_address: Some(peer_address.clone()),
            };
            (entry.remote_pk, encode_holepunch_msg_to_bytes(&reply).ok()?)
        };

        if let Some(mut aborted) = self.connects.remove(&msg.id) {
            if let Some(task) = aborted.abort_task.take() {
                task.abort();
            }
            if let Some(task) = aborted.punch_task.take() {
                task.abort();
            }
            if let Some(mut puncher) = aborted.puncher.take() {
                puncher.destroy();
            }
        }
        self.pending_handshakes.remove(&remote_pk);
        Some(reply_bytes)
    }

    async fn handle_peer_holepunch(
        &mut self,
        msg: HolepunchMessage,
        peer_address: Ipv4Peer,
        is_server_relay: bool,
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    ) {
        let Some(entry) = self.connects.get_mut(&msg.id) else {
            tracing::debug!(id = msg.id, "peer holepunch: unknown id");
            let _ = reply_tx.send(None);
            return;
        };

        let remote_hp = match entry.payload.decrypt(&msg.payload) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(id = msg.id, err = %e, "peer holepunch: decrypt failed");
                let _ = reply_tx.send(None);
                return;
            }
        };

        // HyperDHT treats any non-zero remote holepunch error as an abort.
        // Echo the highest observed round, destroy the passive punch state,
        // and deliberately do NOT register the punch socket for this reply:
        // `_abort()` replies from the normal DHT server socket.
        if remote_hp.error != ERROR_NONE {
            if remote_hp.round > entry.round {
                entry.round = remote_hp.round;
            }
            let reply_bytes = self.abort_passive_holepunch_reply(&msg, &peer_address);
            let _ = reply_tx.send(reply_bytes);
            return;
        }

        // HyperDHT only applies remote state from the newest round. A stale
        // reordered request still receives a reply, but cannot roll back the
        // puncher's firewall/address view.
        let mut abort_unstable = false;
        if remote_hp.round >= entry.round {
            entry.round = remote_hp.round;
            if let Some(puncher) = entry.puncher.as_mut() {
                puncher.update_remote(
                    remote_hp.punching,
                    remote_hp.firewall,
                    remote_hp.addresses.as_deref().unwrap_or_default(),
                    Some(peer_address.host.as_str()),
                );

                // Match Server._onpeerholepunch: wait for current analysis.
                // If the remote has not started punching and the socket is
                // unstable, allow one stabilization attempt and abort if it
                // still cannot produce a usable NAT view.
                let pool = SocketPool::new("0.0.0.0".into());
                let runtime = UdxRuntime::shared(self.runtime_handle.clone());
                let old_socket = entry.udx_socket.clone();
                let mut stable = puncher
                    .analyze_with_reopen(false, &pool, &runtime, self.dht.dht())
                    .await;
                if !puncher.remote_holepunching && !stable {
                    stable = puncher
                        .analyze_with_reopen(true, &pool, &runtime, self.dht.dht())
                        .await;
                    abort_unstable = !stable;
                }

                if !abort_unstable {
                    if let Some(socket_ref) = puncher.primary_socket() {
                        let new_socket = socket_ref.socket.clone();
                        if !new_socket.is_same_socket(&old_socket) {
                            // JS Holepuncher._reopen() swaps the UDP holder.
                            // Rust's listening UDX stream is socket-bound, so
                            // rebuild it with the same advertised stream id and
                            // re-arm the single-fire firewall hook on the new
                            // punch socket before replying to the peer.
                            match runtime.create_stream(entry.local_stream_id).await {
                                Ok(new_stream) => {
                                    let event_tx = self.passive_hp_event_tx.clone();
                                    let hp_id = msg.id;
                                    let hook = new_stream.set_firewall_hook(
                                        &new_socket,
                                        entry.remote_udx_id,
                                        move |_sock, port, ip| {
                                            let addr = SocketAddr::new(ip, port);
                                            let _ = event_tx.send(PassiveHolepunchEvent::Punched {
                                                id: hp_id,
                                                addr,
                                            });
                                            true
                                        },
                                    );
                                    if hook.is_ok() {
                                        entry.udx_stream = new_stream;
                                        entry.udx_socket = new_socket;
                                        if let Ok(addr) = entry.udx_socket.local_addr().await {
                                            entry.local_punch_addrs =
                                                puncher.punch_addresses(addr.port());
                                        }
                                    } else {
                                        abort_unstable = true;
                                    }
                                }
                                Err(_) => abort_unstable = true,
                            }
                        }
                    } else {
                        abort_unstable = true;
                    }
                }
                entry.local_firewall = puncher.firewall();
            }
        }

        if abort_unstable {
            let reply_bytes = self.abort_passive_holepunch_reply(&msg, &peer_address);
            let _ = reply_tx.send(reply_bytes);
            return;
        }

        // Spawn the active probe task only on the first round where the
        // initiator asks us to punch. `puncher.punch()` takes &mut self and
        // runs a long-lived probe loop, so the puncher is moved out and
        // owned by the task — subsequent rounds just keep building replies.
        if remote_hp.punching && entry.puncher.is_some() {
            if let Some(mut puncher) = entry.puncher.take() {
                entry.punching = true;
                entry.punch_task = Some(tokio::spawn(async move {
                    let pool = SocketPool::new("0.0.0.0".into());
                    if let Ok(rt) = UdxRuntime::new() {
                        puncher.punch(&pool, &rt).await;
                    }
                    puncher.destroy();
                }));
            }
        }

        let reply_hp = HolepunchPayload {
            error: ERROR_NONE,
            firewall: entry.local_firewall,
            round: entry.round,
            connected: false,
            punching: entry.punching,
            addresses: Some(entry.local_punch_addrs.clone()),
            remote_address: None,
            token: is_server_relay.then(|| entry.payload.token(&peer_address.host)),
            remote_token: remote_hp.token,
        };

        let encrypted = match entry.payload.encrypt(&reply_hp) {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!(id = msg.id, err = %e, "peer holepunch: encrypt failed");
                let _ = reply_tx.send(None);
                return;
            }
        };

        // Mirror item-8 handshake reply-mode selection: relayed inbound
        // (FROM_RELAY / FROM_SECOND_RELAY) MUST be answered with mode
        // FROM_SERVER so the FE-holder's router dispatches a tid-preserved
        // ReplyTo back to the original client. A direct FROM_CLIENT inbound
        // (currently unused for holepunch, but kept for symmetry) is
        // answered with MODE_REPLY.
        let (reply_mode, reply_id) = match msg.mode {
            MODE_FROM_RELAY | MODE_FROM_SECOND_RELAY => (MODE_FROM_SERVER, 0),
            _ => (MODE_REPLY, msg.id),
        };

        let reply_msg = HolepunchMessage {
            mode: reply_mode,
            id: reply_id,
            payload: encrypted,
            peer_address: Some(peer_address),
        };

        let reply_bytes = encode_holepunch_msg_to_bytes(&reply_msg).ok();
        if let Some(reply_value) = reply_bytes.as_ref() {
            // HyperDHT routes successful holepunch replies from the puncher
            // socket so the relay observes the NAT mapping being exercised.
            self.dht
                .set_server_reply_socket(reply_value, entry.udx_socket.clone());
        }
        if let Err(unsent) = reply_tx.send(reply_bytes) {
            if let Some(reply_value) = unsent.as_ref() {
                self.dht.clear_server_reply_socket(reply_value);
            }
        }
    }

    async fn handle_passive_holepunch_event(&mut self, event: PassiveHolepunchEvent) {
        match event {
            PassiveHolepunchEvent::Punched { id, addr } => {
                let Some(mut entry) = self.connects.remove(&id) else {
                    return;
                };
                if let Some(task) = entry.abort_task.take() {
                    task.abort();
                }
                if let Some(task) = entry.punch_task.take() {
                    task.abort();
                }
                self.pending_handshakes.remove(&entry.remote_pk);

                tracing::debug!(
                    id,
                    pk = %short_hex(&entry.remote_pk),
                    ?addr,
                    "passive holepunch landed; finalizing SecretStream"
                );

                let Some(connection_id) =
                    self.reserve_connection_slot(entry.remote_pk, false, false, None)
                else {
                    tracing::debug!(
                        pk = %short_hex(&entry.remote_pk),
                        "passive holepunch dedup kept existing connection"
                    );
                    return;
                };
                let runtime = UdxRuntime::shared(self.runtime_handle.clone());
                let conn_tx = self.conn_tx.clone();
                let failure_tx = self.server_failure_tx.clone();
                let connection_event_tx = self.connection_event_tx.clone();
                let remote_pk = entry.remote_pk;

                tokio::spawn(async move {
                    let async_stream = entry.udx_stream.into_async_stream();
                    let ss = match SecretStream::from_session(
                        false,
                        async_stream,
                        entry.noise_result.tx,
                        entry.noise_result.rx,
                        entry.noise_result.handshake_hash,
                        entry.noise_result.remote_public_key,
                    )
                    .await
                    {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::debug!(err = %e, "passive holepunch: SecretStream failed");
                            if let Some(tx) = failure_tx {
                                let _ = tx.send((remote_pk, connection_id));
                            }
                            return;
                        }
                    };

                    let mut conn = PeerConnection::new(ss, remote_pk, entry.udx_socket, None);
                    let (accepted_tx, accepted_rx) = oneshot::channel();
                    if connection_event_tx
                        .send(ConnectionEvent::ServerOpened {
                            public_key: remote_pk,
                            connection_id,
                            control: conn.transport_control(),
                            accepted_tx,
                        })
                        .is_err()
                    {
                        conn.transport_control().destroy();
                        return;
                    }
                    let topics = match accepted_rx.await {
                        Ok(Some(topics)) => topics,
                        _ => {
                            conn.transport_control().destroy();
                            return;
                        }
                    };
                    if let Some(close_rx) = conn.take_close_signal() {
                        let event_tx = connection_event_tx.clone();
                        tokio::spawn(async move {
                            let _ = close_rx.await;
                            let _ = event_tx.send(ConnectionEvent::Closed {
                                public_key: remote_pk,
                                connection_id,
                                is_initiator: false,
                            });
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
                });
            }
            PassiveHolepunchEvent::Abort { id } => {
                let Some(mut entry) = self.connects.remove(&id) else {
                    return;
                };
                if let Some(task) = entry.abort_task.take() {
                    task.abort();
                }
                if let Some(task) = entry.punch_task.take() {
                    task.abort();
                }
                self.pending_handshakes.remove(&entry.remote_pk);
                if let Some(mut puncher) = entry.puncher.take() {
                    puncher.destroy();
                }
                tracing::warn!(
                    id,
                    pk = %short_hex(&entry.remote_pk),
                    "passive holepunch timed out"
                );
            }
        }
    }
}

/// Output of [`SwarmActor::try_setup_passive_holepunch`]. Holds everything
/// the actor needs to (a) build the handshake reply and (b) install the
/// in-flight entry once Noise finalisation has produced a `remote_pk` +
/// holepunch secret.
struct HolepunchSetup {
    id: u64,
    puncher_port: u16,
    puncher: Holepuncher,
    udx_stream: UdxStream,
    local_stream_id: u32,
    remote_udx_id: u32,
    udx_socket: UdxSocket,
    abort_task: JoinHandle<()>,
}

async fn create_server_connection(
    runtime_handle: Arc<RuntimeHandle>,
    dht: HyperDhtHandle,
    local_stream_id: u32,
    remote_udx: &UdxInfo,
    _client_address: &Ipv4Peer,
    noise_result: &peeroxide_dht::noise_wrap::NoiseWrapResult,
) -> Result<(PeerConnection, UdxRuntime), SwarmError> {
    let runtime = UdxRuntime::shared(runtime_handle);

    let remote_id = u32::try_from(remote_udx.id).map_err(|_| {
        SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::StreamEstablishment(
            "remote UDX id out of u32 range".into(),
        ))
    })?;

    let socket = dht
        .server_socket()
        .await
        .map_err(SwarmError::Dht)?
        .ok_or_else(|| {
            SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::StreamEstablishment(
                "DHT server socket not available".into(),
            ))
        })?;

    let stream = runtime.create_stream(local_stream_id).await?;
    stream.set_firewall_hook(&socket, remote_id, |_, _, _| true)?;

    let async_stream = stream.into_async_stream();
    let ss = SecretStream::from_session(
        false,
        async_stream,
        noise_result.tx,
        noise_result.rx,
        noise_result.handshake_hash,
        noise_result.remote_public_key,
    )
    .await
    .map_err(|e| SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::SecretStream(e)))?;

    let conn = PeerConnection::new(ss, noise_result.remote_public_key, socket, None);
    Ok((conn, runtime))
}

#[allow(clippy::too_many_arguments)]
async fn create_server_relay_connection(
    runtime_handle: Arc<RuntimeHandle>,
    dht: HyperDhtHandle,
    key_pair: KeyPair,
    relay_pk: [u8; 32],
    relay_addr: Option<std::net::SocketAddr>,
    relay_addr_hints: &[Ipv4Peer],
    token: [u8; 32],
    relay_is_initiator: bool,
    noise_result: peeroxide_dht::noise_wrap::NoiseWrapResult,
) -> Result<(PeerConnection, UdxRuntime), SwarmError> {
    use peeroxide_dht::blind_relay::BlindRelayClient;
    use peeroxide_dht::protomux::Mux;

    let runtime = UdxRuntime::shared(runtime_handle);

    // 1. HyperDHT connection to the relay node (control channel).
    // Use direct address when available, fall back to DHT routing.
    let connect_fut: std::pin::Pin<Box<dyn std::future::Future<Output = Result<PeerConnection, peeroxide_dht::hyperdht::HyperDhtError>> + Send>> =
        if let Some(addr) = relay_addr {
            tracing::debug!(?addr, "server: connecting to relay at known address");
            Box::pin(dht.connect_to(&key_pair, relay_pk, addr, &runtime))
        } else {
            Box::pin(dht.connect_with_nodes(&key_pair, relay_pk, relay_addr_hints, &runtime))
        };
    let relay_conn = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        connect_fut,
    )
    .await
    .map_err(|_| {
        SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::HandshakeFailed(
            "relay connect timeout".into(),
        ))
    })?
    .map_err(SwarmError::Dht)?;

    let relay_addr = relay_conn.remote_addr.ok_or_else(|| {
        SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::StreamEstablishment(
            "relay connection has no remote_addr".into(),
        ))
    })?;

    // 2. Protomux over the control channel.
    let (mux, mux_run) = Mux::new(relay_conn.stream);
    let mux_task = tokio::spawn(mux_run);

    // 3. Open blind-relay client and pair with the role selected by the requester.
    // Channel id = our public key (must match relay server's `id: socket.remotePublicKey`).
    let mut relay_client = BlindRelayClient::open(&mux, Some(key_pair.public_key.to_vec()))
        .await
        .map_err(|e| SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::Relay(e)))?;
    relay_client
        .wait_opened()
        .await
        .map_err(|e| SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::Relay(e)))?;

    // Mint a fresh data-stream id from the *same* counter `dht.connect_to`
    // used internally for the control connection above (both reuse
    // `relay_conn.socket`). Reusing the `local_stream_id` parameter here
    // (originally allocated from this crate's own, separately-counted
    // `next_stream_id()` and already advertised in the direct-connect
    // handshake reply) risks colliding with whatever id the control
    // connection registered on that same socket, since the two counters
    // are independent and can coincidentally produce the same value —
    // silently clobbering the control channel's demux registration and
    // breaking it out from under the still-running Protomux/blind-relay
    // exchange (observed as an immediate spurious "stream closed").
    let data_stream_id = peeroxide_dht::hyperdht::alloc_stream_id();

    let pair_response = relay_client
        .pair(relay_is_initiator, &token, u64::from(data_stream_id))
        .await
        .map_err(|e| SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::Relay(e)))?;

    let remote_id = u32::try_from(pair_response.remote_id).map_err(|_| {
        SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::StreamEstablishment(
            "relay remote_id out of u32 range".into(),
        ))
    })?;

    // 4. Connect data UDX stream through the relay, reusing the control
    //    channel's socket so the relay sees traffic from the same source address.
    let data_stream = runtime.create_stream(data_stream_id).await?;
    data_stream
        .connect(&relay_conn.socket, remote_id, relay_addr)
        .await?;

    // 5. Wrap with SecretStream using the original Noise keys.
    // Server is responder (is_initiator=false) in the Noise handshake.
    let async_stream = data_stream.into_async_stream();
    let ss = SecretStream::from_session(
        false,
        async_stream,
        noise_result.tx,
        noise_result.rx,
        noise_result.handshake_hash,
        noise_result.remote_public_key,
    )
    .await
    .map_err(|e| SwarmError::Dht(peeroxide_dht::hyperdht::HyperDhtError::SecretStream(e)))?;

    let conn = PeerConnection::with_remote_addr(
        ss,
        noise_result.remote_public_key,
        relay_addr,
        relay_conn.socket,
        Some(mux_task),
    );
    Ok((conn, runtime))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn newest_discovery_record_clears_stale_relay_hints() {
        let topic = [7u8; 32];
        let mut info = PeerInfo::new(
            [9u8; 32],
            vec![Ipv4Peer { host: "127.0.0.1".into(), port: 1234 }],
        );

        apply_discovery_peer_update(&mut info, Vec::new(), topic);

        assert!(info.relay_addresses.is_empty());
        assert_eq!(info.topics, vec![topic]);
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
        // Once the existing stream exchanged bytes both ways, the new server
        // candidate wins even if the old role was the deterministic winner.
        assert!(should_replace_duplicate(&high, &low, true, true, false));

        // Low local key expects the remote to initiate (server role locally).
        assert!(!should_replace_duplicate(&low, &high, false, false, true));
        assert!(should_replace_duplicate(&low, &high, true, false, false));
    }

    #[test]
    fn malformed_server_handshakes_match_hyperdht_errors() {
        let mut payload = NoisePayload {
            version: 1,
            error: ERROR_NONE,
            firewall: FIREWALL_UNKNOWN,
            holepunch: None,
            addresses4: vec![],
            addresses6: vec![],
            udx: Some(UdxInfo {
                version: 1,
                reusable_socket: true,
                id: 1,
                seq: 0,
            }),
            secret_stream: Some(SecretStreamInfo { version: 1 }),
            relay_through: None,
            relay_addresses: None,
        };

        assert_eq!(server_handshake_error(&payload), ERROR_NONE);
        payload.udx = None;
        assert_eq!(server_handshake_error(&payload), ERROR_ABORTED);
        payload.version = 2;
        assert_eq!(server_handshake_error(&payload), ERROR_VERSION_MISMATCH);
    }

    #[test]
    fn server_holepunch_abort_matches_hyperdht_payload() {
        let payload = server_holepunch_abort_payload(7);
        assert_eq!(payload.error, ERROR_ABORTED);
        assert_eq!(payload.firewall, FIREWALL_UNKNOWN);
        assert_eq!(payload.round, 7);
        assert!(!payload.connected);
        assert!(!payload.punching);
        assert!(payload.addresses.is_none());
        assert!(payload.remote_address.is_none());
        assert!(payload.token.is_none());
        assert!(payload.remote_token.is_none());
    }

    #[test]
    fn remote_relay_through_is_honored_as_responder() {
        let remote = RelayThroughInfo {
            version: 1,
            public_key: [3u8; 32],
            token: [4u8; 32],
        };
        let hints = vec![Ipv4Peer { host: "127.0.0.1".into(), port: 49737 }];
        let selected = select_server_relay_request(
            None,
            None,
            None,
            Some(&remote),
            Some(&hints),
        )
        .expect("remote relayThrough must be honored");
        assert_eq!(selected.public_key, remote.public_key);
        assert_eq!(selected.token, remote.token);
        assert!(!selected.is_initiator);
        assert_eq!(selected.address_hints.len(), 1);
        assert!(!should_attempt_passive_holepunch(FIREWALL_UNKNOWN, false, true));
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
        assert!(!should_attempt_passive_holepunch(FIREWALL_UNKNOWN, true, true));
        assert!(should_attempt_passive_holepunch(FIREWALL_UNKNOWN, false, false));
        assert!(!should_attempt_passive_holepunch(FIREWALL_OPEN, false, false));
    }

    #[test]
    fn short_hex_format() {
        let bytes = [0xde, 0xad, 0xbe, 0xef, 0x00, 0x11, 0x22, 0x33];
        assert_eq!(short_hex(&bytes), "deadbeef");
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
        let config = SwarmConfig::default();

        let (_task, handle, _conn_rx) = crate::spawn(config).await.unwrap();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xAA; 32];

        handle.join(topic, JoinOpts { server: true, client: false, limit: None }).await.unwrap();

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
    async fn server_unregistered_on_destroy() {
        let config = SwarmConfig::default();

        let (_task, handle, _conn_rx) = crate::spawn(config).await.unwrap();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xBB; 32];

        handle.join(topic, JoinOpts { server: true, client: false, limit: None }).await.unwrap();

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
    async fn server_unregistered_on_handle_drop() {
        let config = SwarmConfig::default();

        let (task, handle, _conn_rx) = crate::spawn(config).await.unwrap();
        let dht_handle = handle.dht().clone();
        let target = hash(&handle.key_pair().public_key);
        let topic = [0xCC; 32];

        handle.join(topic, JoinOpts { server: true, client: false, limit: None }).await.unwrap();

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
