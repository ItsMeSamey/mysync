//! IO layer for the DHT-RPC protocol.
//!
//! Faithful Rust port of the Node.js dht-rpc IO layer.
//! The [`crate::io::Io`] struct is driven by the caller from a
//! `tokio::select!` loop.

#![allow(missing_docs)]
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use blake2::Blake2bMac;
use blake2::digest::consts::U32;
use blake2::digest::{KeyInit, Mac};
use tokio::time::Instant;

use libudx::{Datagram, RuntimeHandle, UdxRuntime, UdxSocket};

use crate::messages::{self, Ipv4Peer, Response};
use crate::peer::{self, NodeId};
use crate::routing_table::{K, RoutingTable};

type Blake2bMac256 = Blake2bMac<U32>;

const ERROR_INVALID_TOKEN: u64 = 2;
const DEFAULT_TIMEOUT_MS: u64 = 1000;
/// DHT-RPC keeps UDP datagrams below the network MTU budget used by HyperDHT.
/// Larger packets are not protocol-compatible and create avoidable decode and
/// query-retention amplification if accepted from arbitrary UDP senders.
const MAX_DHT_DATAGRAM_SIZE: usize = 1200;
const DEFAULT_RETRIES: u32 = 3;

/// Configuration for dht-rpc's optional `adaptiveTimeout` request estimator.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AdaptiveTimeoutConfig {
    pub max_size: usize,
    pub max_age: Duration,
    pub fallback: Vec<Duration>,
    pub min: Duration,
    pub max: Duration,
    pub jitter: Duration,
}

impl Default for AdaptiveTimeoutConfig {
    fn default() -> Self {
        Self {
            max_size: 65_536,
            max_age: Duration::from_secs(10 * 60),
            fallback: vec![
                Duration::from_millis(250),
                Duration::from_millis(500),
                Duration::from_millis(1_000),
                Duration::from_millis(2_000),
                Duration::from_millis(4_000),
            ],
            min: Duration::from_millis(300),
            max: Duration::from_millis(4_000),
            jitter: Duration::from_millis(256),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdaptiveTimeoutSample {
    avg_ms: i64,
    variance_ms: i64,
}

struct AdaptiveTimeout {
    config: AdaptiveTimeoutConfig,
    latest: HashMap<String, AdaptiveTimeoutSample>,
    oldest: HashMap<String, AdaptiveTimeoutSample>,
    last_gc: Instant,
}

impl AdaptiveTimeout {
    fn new(config: AdaptiveTimeoutConfig) -> Self {
        Self {
            config,
            latest: HashMap::new(),
            oldest: HashMap::new(),
            last_gc: Instant::now(),
        }
    }

    fn gc_if_needed(&mut self) {
        if self.config.max_age.is_zero() || self.config.max_age == Duration::MAX {
            return;
        }
        let age_ms = self.config.max_age.as_millis();
        let tick_ms = age_ms.saturating_mul(2).div_ceil(3).max(1);
        let tick = Duration::from_millis(tick_ms.min(u128::from(u64::MAX)) as u64);
        let now = Instant::now();
        while now.saturating_duration_since(self.last_gc) >= tick {
            self.oldest = std::mem::take(&mut self.latest);
            self.last_gc += tick;
        }
    }

    fn get_sample(&mut self, key: &str) -> Option<AdaptiveTimeoutSample> {
        self.gc_if_needed();
        if let Some(sample) = self.latest.get(key).copied() {
            return Some(sample);
        }
        if let Some(sample) = self.oldest.remove(key) {
            self.latest.insert(key.to_string(), sample);
            return Some(sample);
        }
        None
    }

    fn put(&mut self, key: String, value_ms: i64) -> AdaptiveTimeoutSample {
        let sample = match self.get_sample(&key) {
            None => AdaptiveTimeoutSample {
                avg_ms: value_ms,
                variance_ms: value_ms >> 1,
            },
            Some(mut sample) => {
                sample.variance_ms += ((sample.avg_ms - value_ms).abs() - sample.variance_ms) >> 2;
                sample.avg_ms += (value_ms - sample.avg_ms) >> 3;
                sample
            }
        };
        self.latest.insert(key, sample);
        self.oldest.retain(|key, _| !self.latest.contains_key(key));
        if self.config.max_size > 0 && self.latest.len() >= self.config.max_size {
            self.oldest = std::mem::take(&mut self.latest);
            self.last_gc = Instant::now();
        }
        sample
    }

    fn get(&mut self, key: &str, attempt: u32) -> Duration {
        let jitter_max = self.config.jitter.as_millis().min(u128::from(u64::MAX)) as u64;
        let jitter_ms = if jitter_max == 0 {
            0
        } else {
            rand::random::<u64>() % jitter_max
        };
        if let Some(sample) = self.get_sample(key) {
            let base = sample
                .avg_ms
                .saturating_add(sample.variance_ms.saturating_mul(2));
            let backoff = base.saturating_mul(i64::from(attempt.max(1)));
            let min_ms = self.config.min.as_millis().min(i64::MAX as u128) as i64;
            let max_ms = self.config.max.as_millis().min(i64::MAX as u128) as i64;
            let ms = backoff
                .saturating_add(jitter_ms as i64)
                .clamp(min_ms, max_ms.max(min_ms));
            return Duration::from_millis(ms.max(0) as u64);
        }

        let fallback = if self.config.fallback.is_empty() {
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        } else {
            let idx = attempt.saturating_sub(1) as usize;
            self.config.fallback[idx.min(self.config.fallback.len() - 1)]
        };
        fallback.saturating_add(Duration::from_millis(jitter_ms))
    }
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IoError {
    #[error("UDP error: {0}")]
    Udx(#[from] libudx::UdxError),
    #[error("address parse error: {0}")]
    AddrParse(#[from] std::net::AddrParseError),
    #[error("encoding error: {0}")]
    Encoding(#[from] crate::compact_encoding::EncodingError),
    #[error("routing table lock poisoned")]
    LockPoisoned,
}

pub type IoResult<T> = Result<T, IoError>;

fn bind_addr(host: &str, port: u16) -> Result<SocketAddr, std::net::AddrParseError> {
    Ok(SocketAddr::new(host.parse()?, port))
}

// ── Public config / stats / types ─────────────────────────────────────────────

/// IO layer configuration.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct IoConfig {
    pub max_window: usize,
    pub port: u16,
    /// Optional half-open server-port range `[start, end)`.
    pub port_range: Option<(u16, u16)>,
    /// Whether binding may fall back to another/ephemeral port.
    pub any_port: bool,
    pub host: String,
    pub firewalled: bool,
    pub ephemeral: bool,
    /// Optional adaptive request timeout estimator.
    pub adaptive_timeout: Option<AdaptiveTimeoutConfig>,
}

impl Default for IoConfig {
    fn default() -> Self {
        Self {
            max_window: 80,
            port: 0,
            port_range: None,
            any_port: true,
            host: "0.0.0.0".to_string(),
            firewalled: true,
            ephemeral: true,
            adaptive_timeout: None,
        }
    }
}

/// IO layer statistics.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct IoCommandStats {
    /// Internal requests transmitted for this command.
    pub tx: u64,
    /// Matching responses received for this command.
    pub rx: u64,
}

/// IO layer request statistics.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct IoStats {
    pub active: u64,
    pub total: u64,
    pub responses: u64,
    pub timeouts: u64,
    pub retries: u64,
    /// Per-command counters for PING, PING_NAT, FIND_NODE and DOWN_HINT.
    pub commands: [IoCommandStats; 4],
}

/// Wire-byte counters shared between the IO layer and consumers (e.g. progress
/// diagnostic reporters). Increments are `Relaxed` — these are
/// observability metrics, not synchronization primitives.
///
/// The counters track every UDP datagram the IO layer hands to or receives
/// from the OS sockets, regardless of which protocol layer originated it
/// (queries, requests, replies, relays, retries — all counted).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WireCounters {
    pub bytes_sent: Arc<AtomicU64>,
    pub bytes_received: Arc<AtomicU64>,
}

impl WireCounters {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a `WireCounters` snapshot from externally-shared atomic counters.
    ///
    /// Use when a downstream consumer (e.g. a UI progress reporter) already
    /// owns `Arc<AtomicU64>` byte counters and wants a `WireCounters` view
    /// over them. The returned value shares the atomics with the caller.
    pub fn from_counters(bytes_sent: Arc<AtomicU64>, bytes_received: Arc<AtomicU64>) -> Self {
        Self {
            bytes_sent,
            bytes_received,
        }
    }

    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.bytes_sent.load(Ordering::Relaxed),
            self.bytes_received.load(Ordering::Relaxed),
        )
    }
}

/// Which socket was used for a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    Client,
    Server,
}

/// Info about an inflight request that was resolved by a response.
#[derive(Debug, Clone)]
pub struct ResolvedRequest {
    pub tid: u16,
    pub to: Ipv4Peer,
    pub command: u64,
    pub internal: bool,
    pub target: Option<NodeId>,
}

/// Events emitted by the IO layer.
#[non_exhaustive]
pub enum IoEvent {
    IncomingRequest(IncomingRequest),
    Response {
        tid: u16,
        from: Ipv4Peer,
        to: Ipv4Peer,
        id: Option<NodeId>,
        token: Option<[u8; 32]>,
        closer_nodes: Vec<Ipv4Peer>,
        error: u64,
        value: Option<Vec<u8>>,
        rtt: Duration,
        request: ResolvedRequest,
    },
}

/// An incoming request (server-side).
pub struct IncomingRequest {
    pub tid: u16,
    pub from: Ipv4Peer,
    pub to: Ipv4Peer,
    pub id: Option<NodeId>,
    pub token: Option<[u8; 32]>,
    pub internal: bool,
    pub command: u64,
    pub target: Option<NodeId>,
    pub value: Option<Vec<u8>>,
    pub(crate) reply_ctx: ReplyContext,
}

/// Parameters for creating an outgoing request.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct RequestParams {
    pub to: Ipv4Peer,
    pub token: Option<[u8; 32]>,
    pub internal: bool,
    pub command: u64,
    pub target: Option<NodeId>,
    pub value: Option<Vec<u8>>,
    pub timeout_ms: Option<u64>,
    pub retries: Option<u32>,
    /// Optional IPv4 packet TTL for this request and all of its retries.
    /// `None` uses the socket/OS default, matching dht-rpc's `ttl: 0` path.
    pub ttl: Option<u32>,
    /// Send immediately even when the congestion window is full. Forced
    /// requests also disable retries, matching dht-rpc's request force path.
    pub force: bool,
}

/// A timeout event — emitted when a request exceeds all retries.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TimeoutEvent {
    pub tid: u16,
    pub to: Ipv4Peer,
    pub command: u64,
    pub internal: bool,
    pub target: Option<NodeId>,
}

// ── Private types ─────────────────────────────────────────────────────────────

#[cfg(windows)]
#[derive(Clone)]
enum ReplySender {
    External,
    Actor(libudx::UdpActorSender),
    Revoked,
}

#[cfg(windows)]
impl ReplySender {
    fn send(&self, raw: &UdxSocket, data: &[u8], addr: SocketAddr) -> libudx::Result<()> {
        match self {
            Self::External => raw.send_to(data, addr),
            Self::Actor(sender) => sender.enqueue(data, addr, None),
            Self::Revoked => Err(libudx::UdxError::StreamClosed),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ReplyContext {
    #[cfg(windows)]
    sender: ReplySender,
    pub(crate) socket_kind: SocketKind,
    pub(crate) socket: UdxSocket,
}

/// Bundled parameters for `send_reply_internal` to stay under clippy's argument limit.
struct ReplyInternalParams {
    #[cfg(windows)]
    sender: ReplySender,
    socket_kind: SocketKind,
    socket_override: Option<UdxSocket>,
    tid: u16,
    target: Option<NodeId>,
    error: u64,
    include_token: bool,
    include_closer_nodes: bool,
    value: Option<Vec<u8>>,
}

struct InflightEntry {
    #[cfg(windows)]
    actor_original: Option<libudx::UdpActorSender>,
    tid: u16,
    to: Ipv4Peer,
    addr: SocketAddr,
    internal: bool,
    command: u64,
    target: Option<NodeId>,
    buffer: Vec<u8>,
    socket_kind: SocketKind,
    sent: u32,
    retries: u32,
    cycle_emitted: bool,
    deadline: Instant,
    timestamp: Instant,
    timeout: Option<Duration>,
    ttl: Option<u32>,
}

struct PendingSend {
    tid: u16,
}

// ── CongestionWindow ──────────────────────────────────────────────────────────

/// Congestion window — direct port of JS CongestionWindow class.
pub struct CongestionWindow {
    i: usize,
    total: usize,
    window: [usize; 4],
    max_window: usize,
}

impl CongestionWindow {
    pub fn new(max_window: usize) -> Self {
        Self {
            i: 0,
            total: 0,
            window: [0; 4],
            max_window,
        }
    }

    /// Returns true if the window is full and no more sends should be attempted.
    pub fn is_full(&self) -> bool {
        self.total >= self.max_window.saturating_mul(2) || self.window[self.i] >= self.max_window
    }

    /// Decrement the current quarter (called on response received).
    pub fn recv(&mut self) {
        if self.window[self.i] > 0 {
            self.window[self.i] -= 1;
            self.total -= 1;
        }
    }

    /// Increment the current quarter (called on send).
    pub fn send(&mut self) {
        self.total = self.total.saturating_add(1);
        self.window[self.i] = self.window[self.i].saturating_add(1);
    }

    /// Advance to the next quarter, clearing the oldest.
    pub fn drain(&mut self) {
        self.i = (self.i + 1) & 3;
        self.total -= self.window[self.i];
        self.window[self.i] = 0;
    }

    /// Reset all counters.
    pub fn clear(&mut self) {
        self.i = 0;
        self.total = 0;
        self.window = [0; 4];
    }
}

// ── Io ────────────────────────────────────────────────────────────────────────

// Only Io owns revocation. Socket clones and prepared attempts cannot prolong admission.
#[derive(Clone, Debug)]
pub(crate) struct ListenerLease(Arc<std::sync::RwLock<bool>>);

impl ListenerLease {
    pub(crate) fn while_current<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let live = self.0.try_read().ok()?;
        if !*live {
            return None;
        }
        let value = f();
        drop(live);
        Some(value)
    }
}

#[cfg(test)]
#[test]
fn listener_replacement_and_owner_drop_revoke_existing_admission() {
    let mut owner = ListenerOwner::new();
    let first = owner.0.clone();
    let writer = first.0.write().unwrap();
    assert!(
        first
            .while_current(|| panic!("contended listener published"))
            .is_none()
    );
    drop(writer);
    assert_eq!(first.while_current(|| 7), Some(7));
    owner.revoke();
    assert!(
        first
            .while_current(|| panic!("revoked listener published"))
            .is_none()
    );
    owner = ListenerOwner::new();
    let second = owner.0.clone();
    assert!(first.while_current(|| ()).is_none());
    assert!(second.while_current(|| ()).is_some());
    drop(owner);
    assert!(
        second
            .while_current(|| panic!("unowned listener published"))
            .is_none()
    );
}

struct ListenerOwner(ListenerLease);

impl ListenerOwner {
    fn new() -> Self {
        Self(ListenerLease(Arc::new(std::sync::RwLock::new(true))))
    }

    fn revoke(&self) {
        *self
            .0
            .0
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = false;
    }
}

impl Drop for ListenerOwner {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(windows)]
#[derive(Clone)]
pub struct DhtOriginalPair(tokio::sync::watch::Receiver<Option<[libudx::UdpActorOriginal; 2]>>);

#[cfg(windows)]
impl DhtOriginalPair {
    /// A synchronous observation. The native operation must check both originals
    /// and the live epoch again inside its admission transaction.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self(tokio::sync::watch::channel(None).1)
    }
    pub fn snapshot(&self) -> Option<[libudx::UdpActorOriginal; 2]> {
        self.0.borrow().clone()
    }
}

pub struct Io {
    #[cfg(windows)]
    originals: tokio::sync::watch::Sender<Option<[libudx::UdpActorOriginal; 2]>>,
    #[cfg(windows)]
    actor_epoch: Option<libudx::UdpActorEpoch>,
    listener_owner: ListenerOwner,
    runtime: Arc<RuntimeHandle>,
    config: IoConfig,
    client_socket: UdxSocket,
    server_socket: UdxSocket,
    client_rx: tokio::sync::mpsc::Receiver<Datagram>,
    server_rx: tokio::sync::mpsc::Receiver<Datagram>,
    client_rx_open: bool,
    server_rx_open: bool,
    bound_server_port: u16,
    bound_client_port: u16,
    inflight: Vec<InflightEntry>,
    congestion: CongestionWindow,
    pending: VecDeque<PendingSend>,
    cycle_events: Vec<u16>,
    tid: u16,
    secrets: Option<[[u8; 32]; 2]>,
    rotate_countdown: u32,
    firewalled: bool,
    pub ephemeral: bool,
    pub stats: IoStats,
    pub wire: WireCounters,
    table: Arc<Mutex<RoutingTable>>,
    destroying: bool,
    suspended: bool,
    adaptive_timeout: Option<AdaptiveTimeout>,
}

impl Io {
    #[cfg(windows)]
    pub(crate) fn watch_originals(&self) -> DhtOriginalPair {
        DhtOriginalPair(self.originals.subscribe())
    }

    pub(crate) fn inflight_len(&self) -> usize {
        self.inflight.len()
    }

    /// Create and bind the IO layer (two sockets).
    pub async fn bind(
        runtime: &UdxRuntime,
        table: Arc<Mutex<RoutingTable>>,
        config: IoConfig,
    ) -> IoResult<Self> {
        let server_socket = runtime.create_socket().await?;
        bind_server_socket(&server_socket, &config, None).await?;
        let bound_server_port = server_socket.local_addr().await?.port();
        let server_rx = server_socket.recv_start_bounded()?;

        let client_socket = runtime.create_socket().await?;
        bind_client_socket(&client_socket, &config.host, None).await?;
        let bound_client_port = client_socket.local_addr().await?.port();
        let client_rx = client_socket.recv_start_bounded()?;

        let tid: u16 = rand::random();

        #[cfg(windows)]
        let epoch = libudx::UdpActorEpoch::default();
        #[cfg(windows)]
        let originals = tokio::sync::watch::channel(Some([
            epoch.witness(&client_socket),
            epoch.witness(&server_socket),
        ]))
        .0;
        Ok(Io {
            #[cfg(windows)]
            originals,
            runtime: runtime.handle(),
            config: config.clone(),
            client_socket,
            server_socket,
            #[cfg(windows)]
            actor_epoch: Some(epoch),
            listener_owner: ListenerOwner::new(),
            client_rx,
            server_rx,
            client_rx_open: true,
            server_rx_open: true,
            bound_server_port,
            bound_client_port,
            inflight: Vec::new(),
            congestion: CongestionWindow::new(config.max_window),
            pending: VecDeque::new(),
            cycle_events: Vec::new(),
            tid,
            secrets: None,
            rotate_countdown: 10,
            firewalled: config.firewalled,
            ephemeral: config.ephemeral,
            stats: IoStats::default(),
            wire: WireCounters::default(),
            table,
            destroying: false,
            suspended: false,
            adaptive_timeout: config.adaptive_timeout.clone().map(AdaptiveTimeout::new),
        })
    }

    /// Get a clone of the wire-byte counters. Cheap (Arc clone).
    pub fn wire_counters(&self) -> WireCounters {
        self.wire.clone()
    }

    pub async fn server_local_addr(&self) -> IoResult<std::net::SocketAddr> {
        self.server_socket.local_addr().await.map_err(IoError::from)
    }

    /// Close DHT UDP sockets and cancel queued wire work while keeping the
    /// routing table and higher-level protocol state intact.
    pub(crate) async fn suspend(&mut self) -> IoResult<()> {
        if self.suspended {
            return Ok(());
        }

        // Swap in fresh unbound handles before closing the old shared
        // sockets. Every clone of the old UdxSocket observes the close, while
        // resume has clean handles ready for a true rebind.
        let runtime = UdxRuntime::shared(Arc::clone(&self.runtime));
        let next_client = runtime.create_socket().await?;
        let next_server = runtime.create_socket().await?;
        #[cfg(windows)]
        {
            drop(self.actor_epoch.take());
            self.originals.send_replace(None);
        }
        self.listener_owner.revoke();
        self.suspended = true;
        let old_client = std::mem::replace(&mut self.client_socket, next_client);
        let old_server = std::mem::replace(&mut self.server_socket, next_server);

        let (client_tx, client_rx) = tokio::sync::mpsc::channel(1);
        let (server_tx, server_rx) = tokio::sync::mpsc::channel(1);
        drop(client_tx);
        drop(server_tx);
        self.client_rx = client_rx;
        self.server_rx = server_rx;
        self.client_rx_open = false;
        self.server_rx_open = false;

        self.inflight.clear();
        self.pending.clear();
        self.cycle_events.clear();
        self.congestion.clear();

        let client_close = old_client.close().await;
        let server_close = old_server.close().await;
        client_close?;
        server_close?;
        Ok(())
    }

    /// Rebind fresh UDP sockets after [`Self::suspend`].
    pub(crate) async fn resume(&mut self) -> IoResult<()> {
        if !self.suspended {
            return Ok(());
        }

        bind_server_socket(
            &self.server_socket,
            &self.config,
            Some(self.bound_server_port),
        )
        .await?;
        self.bound_server_port = self.server_socket.local_addr().await?.port();
        bind_client_socket(
            &self.client_socket,
            &self.config.host,
            Some(self.bound_client_port),
        )
        .await?;
        self.bound_client_port = self.client_socket.local_addr().await?.port();
        self.server_rx = self.server_socket.recv_start_bounded()?;
        self.client_rx = self.client_socket.recv_start_bounded()?;
        self.server_rx_open = true;
        self.client_rx_open = true;
        #[cfg(windows)]
        {
            let epoch = libudx::UdpActorEpoch::default();
            let pair = [
                epoch.witness(&self.client_socket),
                epoch.witness(&self.server_socket),
            ];
            self.actor_epoch = Some(epoch);
            self.originals.send_replace(Some(pair));
        }
        self.listener_owner = ListenerOwner::new();
        self.suspended = false;
        Ok(())
    }

    pub(crate) fn revoke_listener(&mut self) {
        #[cfg(windows)]
        {
            drop(self.actor_epoch.take());
            self.originals.send_replace(None);
        }
        self.listener_owner.revoke();
    }

    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended
    }

    pub(crate) fn listener_lease(&self) -> ListenerLease {
        self.listener_owner.0.clone()
    }

    pub fn server_socket(&self) -> UdxSocket {
        self.server_socket.clone()
    }

    pub fn primary_socket(&self) -> UdxSocket {
        if self.firewalled {
            self.client_socket.clone()
        } else {
            self.server_socket.clone()
        }
    }

    pub(crate) fn set_firewalled(&mut self, firewalled: bool) {
        self.firewalled = firewalled;
    }

    pub(crate) fn is_firewalled(&self) -> bool {
        self.firewalled
    }

    /// Receive and decode the next message from either socket.
    /// Returns None only if both channels are closed.
    pub async fn recv(&mut self) -> Option<IoEvent> {
        loop {
            if !self.client_rx_open && !self.server_rx_open {
                return None;
            }

            let received = tokio::select! {
                biased;
                msg = self.client_rx.recv(), if self.client_rx_open => {
                    match msg {
                        Some(datagram) => Some((datagram, SocketKind::Client)),
                        None => {
                            self.client_rx_open = false;
                            None
                        }
                    }
                },
                msg = self.server_rx.recv(), if self.server_rx_open => {
                    match msg {
                        Some(datagram) => Some((datagram, SocketKind::Server)),
                        None => {
                            self.server_rx_open = false;
                            None
                        }
                    }
                },
            };
            let Some((datagram, socket_kind)) = received else {
                continue;
            };
            self.wire
                .bytes_received
                .fetch_add(datagram.data.len() as u64, Ordering::Relaxed);
            tracing::trace!(
                from = %datagram.addr,
                len = datagram.data.len(),
                first_byte = datagram.data.first().copied().unwrap_or(0),
                ?socket_kind,
                "IO::recv raw datagram"
            );
            if let Some(event) = self.process_datagram(datagram, socket_kind, true) {
                return Some(event);
            }
        }
    }

    /// Drain congestion window and rotate secrets. Call every ~750 ms.
    pub fn drain(&mut self) {
        if let Some(secrets) = &mut self.secrets {
            self.rotate_countdown -= 1;
            if self.rotate_countdown == 0 {
                self.rotate_countdown = 10;
                // Rotate: swap[0] and [1], then re-hash old [0] (now at [1]).
                secrets.swap(0, 1);
                // Hash secrets[1] (the old secrets[0]) with itself.
                if let Ok(mut mac) = Blake2bMac256::new_from_slice(&secrets[1]) {
                    mac.update(&secrets[1]);
                    let hash = mac.finalize().into_bytes();
                    secrets[1].copy_from_slice(&hash);
                }
            }
        }

        self.congestion.drain();

        while !self.congestion.is_full() {
            match self.pending.pop_front() {
                Some(p) => {
                    if let Some(idx) = self.inflight.iter().position(|e| e.tid == p.tid) {
                        self.send_inflight_at(idx);
                    }
                }
                None => break,
            }
        }
    }

    /// Return the earliest deadline across all inflight requests.
    /// Returns a far-future instant if there are no inflight requests.
    pub fn next_timeout_deadline(&self) -> Instant {
        self.inflight
            .iter()
            .filter(|entry| entry.sent > 0)
            .map(|e| e.deadline)
            .min()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
    }

    /// Check for expired timeouts. Returns events for timed-out requests.
    /// Retries are handled internally.
    pub fn check_timeouts(&mut self) -> Vec<TimeoutEvent> {
        let now = Instant::now();
        let mut timeout_indices: Vec<usize> = Vec::new();
        let mut retry_indices: Vec<usize> = Vec::new();

        for (i, entry) in self.inflight.iter().enumerate() {
            // dht-rpc starts the timeout in Request._sendNow(). Requests that
            // are queued behind the congestion window have not been sent yet
            // and therefore must not age or retry.
            if entry.sent == 0 {
                continue;
            }
            if entry.deadline <= now {
                if entry.sent > entry.retries {
                    timeout_indices.push(i);
                } else {
                    retry_indices.push(i);
                }
            }
        }

        // dht-rpc exposes a one-shot `oncycle` callback on each request. A
        // query uses it to stop waiting exclusively on a slow tail and open
        // another concurrency slot. Record the first cycle before the retry
        // is sent; callers drain these immediately after check_timeouts().
        for &i in retry_indices.iter().chain(timeout_indices.iter()) {
            let entry = &mut self.inflight[i];
            if !entry.cycle_emitted {
                entry.cycle_emitted = true;
                self.cycle_events.push(entry.tid);
            }
        }

        // Process retries first (in-place, no index shifts).
        for &i in &retry_indices {
            self.stats.retries += 1;
            self.send_inflight_at(i);
        }

        // Remove timed-out entries from highest to lowest index.
        timeout_indices.sort_unstable_by(|a, b| b.cmp(a));
        let mut events = Vec::with_capacity(timeout_indices.len());
        for i in timeout_indices {
            let entry = self.inflight.swap_remove(i);
            self.congestion.recv();
            self.stats.active = self.stats.active.saturating_sub(1);
            self.stats.timeouts += 1;
            events.push(TimeoutEvent {
                tid: entry.tid,
                to: entry.to,
                command: entry.command,
                internal: entry.internal,
                target: entry.target,
            });
        }
        events
    }

    pub(crate) fn take_cycle_events(&mut self) -> Vec<u16> {
        std::mem::take(&mut self.cycle_events)
    }

    /// Cancel one inflight request without reporting a timeout/response.
    /// Used when a query finishes early and destroys its request session,
    /// matching dht-rpc's session cleanup semantics.
    pub(crate) fn cancel_request(&mut self, tid: u16) -> bool {
        self.pending.retain(|pending| pending.tid != tid);
        self.cycle_events.retain(|cycle_tid| *cycle_tid != tid);
        let Some(index) = self.inflight.iter().position(|entry| entry.tid == tid) else {
            return false;
        };
        self.inflight.swap_remove(index);
        self.congestion.recv();
        self.stats.active = self.stats.active.saturating_sub(1);
        true
    }

    /// Create an outgoing request.
    /// Returns the assigned TID, or `None` if the IO is destroying or the
    /// destination address is invalid.
    pub fn create_request(&mut self, params: RequestParams) -> Option<u16> {
        if self.destroying {
            return None;
        }

        #[cfg(windows)]
        let epoch = self.actor_epoch.as_ref()?;
        let addr_str = format!("{}:{}", params.to.host, params.to.port);
        let addr: SocketAddr = addr_str.parse().ok()?;

        let tid = self.tid;
        self.tid = self.tid.wrapping_add(1);

        let socket_kind = if self.firewalled {
            SocketKind::Client
        } else {
            SocketKind::Server
        };

        let include_id = !self.ephemeral && socket_kind == SocketKind::Server;
        let id = if include_id {
            self.table.lock().ok().map(|t| *t.id())
        } else {
            None
        };

        let request = messages::Request {
            tid,
            to: params.to.clone(),
            id,
            token: params.token,
            internal: params.internal,
            command: params.command,
            target: params.target,
            value: params.value,
        };

        let buffer = match messages::encode_request_to_bytes(&request) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(err = %e, "create_request: encode failed");
                return None;
            }
        };
        if buffer.len() > MAX_DHT_DATAGRAM_SIZE {
            tracing::warn!(
                len = buffer.len(),
                "create_request: encoded datagram exceeds protocol budget"
            );
            return None;
        }

        self.stats.active += 1;
        self.stats.total += 1;
        if params.internal
            && let Some(stats) = self.stats.commands.get_mut(params.command as usize)
        {
            stats.tx += 1;
        }

        let now = Instant::now();
        let to_str = format!("{}:{}", params.to.host, params.to.port);

        let timeout = params.timeout_ms.map(Duration::from_millis);
        let initial_timeout = timeout.unwrap_or(Duration::from_millis(DEFAULT_TIMEOUT_MS));
        let entry = InflightEntry {
            #[cfg(windows)]
            actor_original: Some(epoch.sender(match socket_kind {
                SocketKind::Client => &self.client_socket,
                SocketKind::Server => &self.server_socket,
            })),
            tid,
            to: params.to,
            addr,
            internal: params.internal,
            command: params.command,
            target: params.target,
            buffer,
            socket_kind,
            sent: 0,
            retries: if params.force {
                0
            } else {
                params.retries.unwrap_or(DEFAULT_RETRIES)
            },
            cycle_emitted: false,
            deadline: now + initial_timeout,
            timestamp: now,
            timeout,
            ttl: params.ttl.filter(|ttl| *ttl > 0),
        };

        self.inflight.push(entry);

        let cong_full = self.congestion.is_full();
        tracing::debug!(
            tid,
            command = params.command,
            to = %to_str,
            ?socket_kind,
            cong_full,
            inflight_count = self.inflight.len(),
            "create_request: new inflight"
        );

        if cong_full && !params.force {
            self.pending.push_back(PendingSend { tid });
        } else {
            let idx = self.inflight.len() - 1;
            self.send_inflight_at(idx);
        }

        Some(tid)
    }

    /// Send a one-shot DHT request out an arbitrary UDP socket (typically a
    /// puncher socket). The TID is allocated from the shared registry so the
    /// reply still matches via the existing inflight machinery, but no
    /// automatic retry will fire — we don't own the override socket beyond
    /// this call. Replies must be forwarded back through
    /// [`Self::handle_inbound_reply_bytes`].
    pub fn send_request_via_socket(
        &mut self,
        params: RequestParams,
        socket: &UdxSocket,
    ) -> Option<u16> {
        if self.destroying {
            return None;
        }

        let addr_str = format!("{}:{}", params.to.host, params.to.port);
        let addr: SocketAddr = addr_str.parse().ok()?;

        let tid = self.tid;
        self.tid = self.tid.wrapping_add(1);

        let include_id = !self.ephemeral;
        let id = if include_id {
            self.table.lock().ok().map(|t| *t.id())
        } else {
            None
        };

        let request = messages::Request {
            tid,
            to: params.to.clone(),
            id,
            token: params.token,
            internal: params.internal,
            command: params.command,
            target: params.target,
            value: params.value,
        };

        let buffer = match messages::encode_request_to_bytes(&request) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(err = %e, "send_request_via_socket: encode failed");
                return None;
            }
        };
        if buffer.len() > MAX_DHT_DATAGRAM_SIZE {
            tracing::warn!(
                len = buffer.len(),
                "send_request_via_socket: encoded datagram exceeds protocol budget"
            );
            return None;
        }

        let buffer_len = buffer.len() as u64;
        let send_result = match params.ttl.filter(|ttl| *ttl > 0) {
            Some(ttl) => socket.send_to_with_ttl(&buffer, addr, ttl),
            None => socket.send_to(&buffer, addr),
        };
        if let Err(e) = send_result {
            tracing::warn!(err = %e, "send_request_via_socket: send_to failed");
            return None;
        }
        self.wire
            .bytes_sent
            .fetch_add(buffer_len, Ordering::Relaxed);

        self.stats.active += 1;
        self.stats.total += 1;
        if params.internal
            && let Some(stats) = self.stats.commands.get_mut(params.command as usize)
        {
            stats.tx += 1;
        }

        let now = Instant::now();
        let timeout = params.timeout_ms.map(Duration::from_millis);
        let key = format!("{}:{}", params.to.host, params.to.port);
        let deadline_timeout = timeout.unwrap_or_else(|| {
            self.adaptive_timeout
                .as_mut()
                .map(|adaptive| adaptive.get(&key, 1))
                .unwrap_or(Duration::from_millis(DEFAULT_TIMEOUT_MS))
        });

        self.inflight.push(InflightEntry {
            #[cfg(windows)]
            actor_original: None,
            tid,
            to: params.to,
            addr,
            internal: params.internal,
            command: params.command,
            target: params.target,
            buffer,
            socket_kind: SocketKind::Client,
            sent: 1,
            retries: 0,
            cycle_emitted: false,
            deadline: now + deadline_timeout,
            timestamp: now,
            timeout,
            ttl: params.ttl.filter(|ttl| *ttl > 0),
        });

        Some(tid)
    }

    /// Inject reply bytes received on a non-`Io`-owned socket (puncher
    /// socket) into the response-matching path. The actor calls this when
    /// a `DhtCommand::InboundReplyBytes` arrives from the puncher-socket
    /// demux task.
    pub fn handle_inbound_reply_bytes(
        &mut self,
        addr: SocketAddr,
        data: Vec<u8>,
    ) -> Option<IoEvent> {
        self.wire
            .bytes_received
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.process_datagram(Datagram { data, addr }, SocketKind::Client, false)
    }

    /// Send a reply to an incoming request.
    pub fn send_reply(&mut self, req: &IncomingRequest, error: u64, value: Option<&[u8]>) {
        let socket_kind = req.reply_ctx.socket_kind;
        let include_token = error == 0;
        self.send_reply_internal(
            &req.from,
            ReplyInternalParams {
                socket_kind,
                #[cfg(windows)]
                sender: req.reply_ctx.sender.clone(),
                socket_override: Some(req.reply_ctx.socket.clone()),
                tid: req.tid,
                target: req.target,
                error,
                include_token,
                include_closer_nodes: true,
                value: value.map(|v| v.to_vec()),
            },
        );
    }

    /// Send a reply using explicit parameters (for deferred/delayed replies).
    /// Unlike `send_reply`, this does not require an `IncomingRequest` reference.
    #[expect(
        clippy::too_many_arguments,
        reason = "deferred reply mirrors the wire reply fields without allocating an options object"
    )]
    pub(crate) fn send_reply_deferred(
        &mut self,
        to: &Ipv4Peer,
        ctx: ReplyContext,
        tid: u16,
        target: Option<NodeId>,
        error: u64,
        value: Option<&[u8]>,
        include_token: bool,
        include_closer_nodes: bool,
        socket_override: Option<&UdxSocket>,
    ) {
        let socket = socket_override
            .cloned()
            .unwrap_or_else(|| ctx.socket.clone());
        self.send_reply_internal(
            to,
            ReplyInternalParams {
                socket_kind: ctx.socket_kind,
                #[cfg(windows)]
                sender: if socket_override.is_some() {
                    ReplySender::External
                } else {
                    ctx.sender
                },
                socket_override: Some(socket),
                tid,
                target,
                error,
                include_token,
                include_closer_nodes,
                value: value.map(|v| v.to_vec()),
            },
        );
    }

    /// Generate a token for the given host using `secret[secret_index]`.
    pub fn token(&mut self, host: &str, secret_index: usize) -> [u8; 32] {
        self.init_secrets_if_needed();
        let secrets = match self.secrets.as_ref() {
            Some(s) => *s,
            None => return [0u8; 32],
        };
        let key = &secrets[secret_index % 2];
        match Blake2bMac256::new_from_slice(key) {
            Ok(mut mac) => {
                mac.update(host.as_bytes());
                let hash = mac.finalize().into_bytes();
                let mut token = [0u8; 32];
                token.copy_from_slice(&hash);
                token
            }
            Err(_) => [0u8; 32],
        }
    }

    /// Validate an incoming token against both secrets.
    pub fn validate_token(&mut self, host: &str, token: &[u8; 32]) -> bool {
        let t0 = self.token(host, 0);
        let t1 = self.token(host, 1);
        &t0 == token || &t1 == token
    }

    /// Send a fire-and-forget relay request (no inflight tracking, no response).
    /// Used by the Router to forward PEER_HANDSHAKE/PEER_HOLEPUNCH messages
    /// to relay targets.
    ///
    /// When `preserve_tid` is `Some(t)`, the outgoing packet uses tid `t`
    /// instead of allocating a fresh one. This is required for relay-back
    /// semantics that mirror Node `dht-rpc::Request.relay`: the inbound
    /// request's tid is propagated end-to-end so the eventual REPLY matches
    /// the original requester's inflight entry. Without tid preservation,
    /// relayed responses are silently dropped at intermediate hops.
    pub fn relay(
        &mut self,
        command: u64,
        target: Option<NodeId>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
        preserve_tid: Option<u16>,
    ) -> bool {
        self.relay_with_socket(command, target, value, to, preserve_tid, None)
    }

    pub(crate) fn relay_with_socket(
        &mut self,
        command: u64,
        target: Option<NodeId>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
        preserve_tid: Option<u16>,
        socket_override: Option<&UdxSocket>,
    ) -> bool {
        if self.destroying {
            return false;
        }

        let addr: SocketAddr = match format!("{}:{}", to.host, to.port).parse() {
            Ok(a) => a,
            Err(_) => return false,
        };

        let tid = match preserve_tid {
            Some(t) => t,
            None => {
                let t = self.tid;
                self.tid = self.tid.wrapping_add(1);
                t
            }
        };

        let socket_kind = if self.firewalled {
            SocketKind::Client
        } else {
            SocketKind::Server
        };

        let include_id = !self.ephemeral
            && match socket_override {
                Some(socket) => socket.is_same_socket(&self.server_socket),
                None => socket_kind == SocketKind::Server,
            };
        let id = if include_id {
            self.table.lock().ok().map(|t| *t.id())
        } else {
            None
        };

        let request = messages::Request {
            tid,
            to: to.clone(),
            id,
            token: None,
            internal: false,
            command,
            target,
            value,
        };

        let buffer = match messages::encode_request_to_bytes(&request) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(err = %e, "relay: encode failed");
                return false;
            }
        };
        if buffer.len() > MAX_DHT_DATAGRAM_SIZE {
            tracing::warn!(
                len = buffer.len(),
                "relay: encoded datagram exceeds protocol budget"
            );
            return false;
        }

        let socket = match socket_override {
            Some(socket) => socket,
            None => match socket_kind {
                SocketKind::Client => &self.client_socket,
                SocketKind::Server => &self.server_socket,
            },
        };

        let buffer_len = buffer.len() as u64;
        #[cfg(windows)]
        let result = self
            .reply_sender(socket_kind, socket_override.is_none())
            .send(socket, &buffer, addr);
        #[cfg(not(windows))]
        let result = socket.send_to(&buffer, addr);
        if let Err(e) = result {
            tracing::warn!(err = %e, "relay: send_to failed");
            return false;
        }
        self.wire
            .bytes_sent
            .fetch_add(buffer_len, Ordering::Relaxed);

        true
    }

    /// Send a fire-and-forget REPLY (Response packet) to a specific address,
    /// using the provided tid. Mirrors Node `dht-rpc::Request.reply(value,
    /// { to })`: the tid is taken from an inbound request whose tid was
    /// preserved end-to-end through a relay chain, so the eventual REPLY
    /// matches the original requester's inflight entry at the chain's
    /// destination.
    ///
    /// Used by the handshake router's FROM_SERVER case (FE-holder finalising
    /// the tid-preserved chain by replying directly to the original client).
    /// Unlike [`Self::send_reply`], the destination address is independent
    /// of any inbound request; unlike the internal `send_reply_deferred`
    /// helper, the socket kind is derived from current firewall state rather
    /// than passed in via a `ReplyContext`.
    pub fn reply_to(
        &mut self,
        tid: u16,
        target: Option<NodeId>,
        to: &Ipv4Peer,
        value: Option<Vec<u8>>,
    ) -> bool {
        self.reply_to_with_metadata(tid, target, to, value, true, true)
    }

    pub(crate) fn reply_to_with_metadata(
        &mut self,
        tid: u16,
        target: Option<NodeId>,
        to: &Ipv4Peer,
        value: Option<Vec<u8>>,
        include_token: bool,
        include_closer_nodes: bool,
    ) -> bool {
        self.reply_to_with_metadata_on_socket(
            tid,
            target,
            to,
            value,
            include_token,
            include_closer_nodes,
            None,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reply helper keeps wire metadata explicit on the packet hot path"
    )]
    pub(crate) fn reply_to_with_metadata_on_socket(
        &mut self,
        tid: u16,
        target: Option<NodeId>,
        to: &Ipv4Peer,
        value: Option<Vec<u8>>,
        include_token: bool,
        include_closer_nodes: bool,
        socket: Option<&UdxSocket>,
    ) -> bool {
        if self.destroying {
            return false;
        }

        let socket_kind = if self.firewalled {
            SocketKind::Client
        } else {
            SocketKind::Server
        };

        self.send_reply_internal(
            to,
            ReplyInternalParams {
                socket_kind,
                #[cfg(windows)]
                sender: self.reply_sender(socket_kind, socket.is_none()),
                socket_override: socket.cloned(),
                tid,
                target,
                error: 0,
                include_token,
                include_closer_nodes,
                value,
            },
        );

        true
    }

    /// Destroy the IO layer, closing both sockets.
    pub async fn destroy(mut self) -> IoResult<()> {
        #[cfg(windows)]
        {
            drop(self.actor_epoch.take());
            self.originals.send_replace(None);
        }
        self.listener_owner.revoke();
        self.destroying = true;
        for entry in self.inflight.drain(..) {
            self.congestion.recv();
            self.stats.active = self.stats.active.saturating_sub(1);
            tracing::debug!(tid = entry.tid, "destroy: dropping inflight request");
        }
        self.client_socket.close().await?;
        self.server_socket.close().await?;
        Ok(())
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn init_secrets_if_needed(&mut self) {
        if self.secrets.is_none() {
            let s0: [u8; 32] = rand::random();
            let s1: [u8; 32] = rand::random();
            self.secrets = Some([s0, s1]);
        }
    }

    /// Encode and send a response message.
    fn send_reply_internal(&mut self, to: &Ipv4Peer, params: ReplyInternalParams) {
        let include_id = !self.ephemeral
            && match params.socket_override.as_ref() {
                Some(socket) => socket.is_same_socket(&self.server_socket),
                None => params.socket_kind == SocketKind::Server,
            };

        let (id, closer_nodes) = match self.table.lock() {
            Ok(table) => {
                let id = if include_id { Some(*table.id()) } else { None };
                let closer_nodes: Vec<Ipv4Peer> = if params.include_closer_nodes {
                    params
                        .target
                        .as_ref()
                        .map(|target| {
                            table
                                .closest(target, K)
                                .into_iter()
                                .map(|node| Ipv4Peer {
                                    host: node.host.clone(),
                                    port: node.port,
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (id, closer_nodes)
            }
            Err(_) => (None, Vec::new()),
        };

        let token = if params.include_token {
            Some(self.token(&to.host, 1))
        } else {
            None
        };

        let response = Response {
            tid: params.tid,
            to: to.clone(),
            id,
            token,
            closer_nodes,
            error: params.error,
            value: params.value,
        };

        let bytes = match messages::encode_response_to_bytes(&response) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(err = %e, "send_reply_internal: encode failed");
                return;
            }
        };
        if bytes.len() > MAX_DHT_DATAGRAM_SIZE {
            tracing::warn!(
                len = bytes.len(),
                "send_reply_internal: encoded datagram exceeds protocol budget"
            );
            return;
        }

        let addr_str = format!("{}:{}", to.host, to.port);
        let addr: SocketAddr = match addr_str.parse() {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(err = %e, "send_reply_internal: invalid address");
                return;
            }
        };

        let socket = match params.socket_override.as_ref() {
            Some(socket) => socket,
            None => match params.socket_kind {
                SocketKind::Client => &self.client_socket,
                SocketKind::Server => &self.server_socket,
            },
        };

        let bytes_len = bytes.len() as u64;
        #[cfg(windows)]
        let result = params.sender.send(socket, &bytes, addr);
        #[cfg(not(windows))]
        let result = socket.send_to(&bytes, addr);
        if let Err(e) = result {
            tracing::warn!(err = %e, "send_reply_internal: send_to failed");
        } else {
            self.wire.bytes_sent.fetch_add(bytes_len, Ordering::Relaxed);
        }
    }

    /// Actually send the inflight entry at index `idx`.
    fn send_inflight_at(&mut self, idx: usize) {
        let (buffer, addr, socket_kind, key, sent, explicit_timeout, ttl) = {
            let entry = &mut self.inflight[idx];
            entry.sent += 1;
            (
                entry.buffer.clone(),
                entry.addr,
                entry.socket_kind,
                format!("{}:{}", entry.to.host, entry.to.port),
                entry.sent,
                entry.timeout,
                entry.ttl,
            )
        };

        let timeout = explicit_timeout.unwrap_or_else(|| {
            self.adaptive_timeout
                .as_mut()
                .map(|adaptive| adaptive.get(&key, sent))
                .unwrap_or(Duration::from_millis(DEFAULT_TIMEOUT_MS))
        });
        self.inflight[idx].deadline = Instant::now() + timeout;

        self.congestion.send();

        #[cfg(not(windows))]
        let socket = match socket_kind {
            SocketKind::Client => &self.client_socket,
            SocketKind::Server => &self.server_socket,
        };

        let buffer_len = buffer.len() as u64;
        #[cfg(not(windows))]
        let send_result = match ttl {
            Some(ttl) => socket.send_to_with_ttl(&buffer, addr, ttl),
            None => socket.send_to(&buffer, addr),
        };
        #[cfg(windows)]
        let send_result = self.inflight[idx]
            .actor_original
            .as_ref()
            .ok_or_else(|| {
                libudx::UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "external one-shot socket cannot retry",
                ))
            })
            .and_then(|source| source.enqueue(&buffer, addr, ttl));
        #[cfg(windows)]
        let _ = socket_kind;
        if let Err(e) = send_result {
            tracing::warn!(err = %e, "send_inflight_at: send_to failed");
        } else {
            self.wire
                .bytes_sent
                .fetch_add(buffer_len, Ordering::Relaxed);
        }
    }

    #[cfg(windows)]
    fn reply_sender(&self, kind: SocketKind, owned: bool) -> ReplySender {
        if !owned {
            return ReplySender::External;
        }
        let Some(epoch) = self.actor_epoch.as_ref() else {
            return ReplySender::Revoked;
        };
        let original = match kind {
            SocketKind::Client => &self.client_socket,
            SocketKind::Server => &self.server_socket,
        };
        ReplySender::Actor(epoch.sender(original))
    }

    /// Decode and dispatch a datagram from either socket.
    fn process_datagram(
        &mut self,
        datagram: Datagram,
        socket_kind: SocketKind,
        _actor_ingress: bool,
    ) -> Option<IoEvent> {
        if datagram.data.len() < 2 || datagram.data.len() > MAX_DHT_DATAGRAM_SIZE {
            return None;
        }

        let (host, port) = match datagram.addr {
            SocketAddr::V4(v4) => (v4.ip().to_string(), v4.port()),
            SocketAddr::V6(_) => return None,
        };

        if port == 0 {
            return None;
        }

        let from = Ipv4Peer { host, port };

        match messages::decode_message(&datagram.data) {
            Err(ref e) => {
                tracing::debug!(
                    from = %format!("{}:{}", from.host, from.port),
                    len = datagram.data.len(),
                    first_byte = datagram.data.first().copied().unwrap_or(0),
                    err = %e,
                    "process_datagram: decode failed"
                );
                None
            }
            Ok(messages::Message::Request(req)) => {
                if req.internal
                    && let Some(stats) = self.stats.commands.get_mut(req.command as usize)
                {
                    stats.rx += 1;
                }

                // Validate token if present.
                if req.token.is_some() {
                    let token_val = req
                        .token
                        .as_ref()
                        .map(|t| self.validate_token(&from.host, t));
                    if token_val == Some(false) {
                        let tid = req.tid;
                        let target = req.target;
                        let from_clone = from.clone();
                        self.send_reply_internal(
                            &from_clone,
                            ReplyInternalParams {
                                socket_kind,
                                #[cfg(windows)]
                                sender: self.reply_sender(socket_kind, _actor_ingress),
                                socket_override: None,
                                tid,
                                target,
                                error: ERROR_INVALID_TOKEN,
                                include_token: true,
                                include_closer_nodes: true,
                                value: None,
                            },
                        );
                        return None;
                    }
                }

                // Validate incoming ID.
                let validated_id = req.id.and_then(|id| {
                    let expected = peer::peer_id(&from.host, from.port);
                    if expected == id { Some(expected) } else { None }
                });

                let socket = match socket_kind {
                    SocketKind::Client => self.client_socket.clone(),
                    SocketKind::Server => self.server_socket.clone(),
                };
                Some(IoEvent::IncomingRequest(IncomingRequest {
                    tid: req.tid,
                    from: from.clone(),
                    to: req.to,
                    id: validated_id,
                    token: req.token,
                    internal: req.internal,
                    command: req.command,
                    target: req.target,
                    value: req.value,
                    reply_ctx: ReplyContext {
                        #[cfg(windows)]
                        sender: self.reply_sender(socket_kind, _actor_ingress),
                        socket_kind,
                        socket,
                    },
                }))
            }

            Ok(messages::Message::Response(res)) => {
                // Find the matching inflight entry by TID.
                let pos = match self.inflight.iter().position(|e| e.tid == res.tid) {
                    Some(p) => p,
                    None => {
                        tracing::debug!(
                            tid = res.tid,
                            from = %format!("{}:{}", from.host, from.port),
                            "response TID not found in inflight"
                        );
                        return None;
                    }
                };
                let entry = self.inflight.swap_remove(pos);

                let rtt = entry.timestamp.elapsed();

                if entry.sent <= 2
                    && let Some(adaptive) = self.adaptive_timeout.as_mut()
                {
                    let key = format!("{}:{}", entry.to.host, entry.to.port);
                    let rtt_ms = rtt.as_millis().min(i64::MAX as u128) as i64;
                    adaptive.put(key, rtt_ms);
                }

                self.congestion.recv();
                self.stats.active = self.stats.active.saturating_sub(1);
                self.stats.responses += 1;

                // Validate incoming ID.
                let validated_id = res.id.and_then(|id| {
                    let expected = peer::peer_id(&from.host, from.port);
                    if expected == id { Some(expected) } else { None }
                });

                let request = ResolvedRequest {
                    tid: entry.tid,
                    to: entry.to,
                    command: entry.command,
                    internal: entry.internal,
                    target: entry.target,
                };

                Some(IoEvent::Response {
                    tid: res.tid,
                    from,
                    to: res.to,
                    id: validated_id,
                    token: res.token,
                    closer_nodes: res.closer_nodes,
                    error: res.error,
                    value: res.value,
                    rtt,
                    request,
                })
            }
        }
    }
}

async fn bind_server_socket(
    socket: &UdxSocket,
    config: &IoConfig,
    previous_port: Option<u16>,
) -> IoResult<()> {
    let mut candidates = Vec::new();
    if let Some(port) = previous_port.filter(|port| *port != 0) {
        candidates.push(port);
    }

    if let Some((start, end)) = config.port_range {
        for port in start..end {
            if !candidates.contains(&port) {
                candidates.push(port);
            }
        }
    } else if config.port != 0 {
        let end = config.port.saturating_add(5);
        for port in config.port..end {
            if !candidates.contains(&port) {
                candidates.push(port);
            }
        }
    }

    let mut last_error = None;
    for port in candidates {
        match socket.bind(bind_addr(&config.host, port)?).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                if !config.any_port {
                    return Err(err.into());
                }
                last_error = Some(err);
            }
        }
    }

    match socket.bind(bind_addr(&config.host, 0)?).await {
        Ok(()) => Ok(()),
        Err(err) => Err(last_error.unwrap_or(err).into()),
    }
}

async fn bind_client_socket(
    socket: &UdxSocket,
    host: &str,
    previous_port: Option<u16>,
) -> IoResult<()> {
    if let Some(port) = previous_port.filter(|port| *port != 0)
        && socket.bind(bind_addr(host, port)?).await.is_ok()
    {
        return Ok(());
    }
    socket
        .bind(bind_addr(host, 0)?)
        .await
        .map_err(IoError::from)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dht_datagram_budget_matches_protocol_mtu() {
        assert_eq!(MAX_DHT_DATAGRAM_SIZE, 1200);
        const { assert!(MAX_DHT_DATAGRAM_SIZE > crate::hyperdht::MAX_DHT_VALUE_SIZE) };
    }

    #[test]
    fn bind_address_supports_ipv6_hosts() {
        assert_eq!(
            bind_addr("::1", 4242).expect("IPv6 loopback should parse"),
            "[::1]:4242".parse().unwrap()
        );
        assert_eq!(
            bind_addr("::", 0).expect("IPv6 wildcard should parse"),
            "[::]:0".parse().unwrap()
        );
    }

    #[test]
    fn adaptive_timeout_matches_reference_estimator_and_fallback() {
        let config = AdaptiveTimeoutConfig {
            jitter: Duration::ZERO,
            ..AdaptiveTimeoutConfig::default()
        };
        let mut timeout = AdaptiveTimeout::new(config);
        let peer = "203.0.113.10:49737";

        assert_eq!(timeout.get(peer, 1), Duration::from_millis(250));
        assert_eq!(timeout.get(peer, 2), Duration::from_millis(500));
        assert_eq!(timeout.get(peer, 9), Duration::from_millis(4_000));

        let first = timeout.put(peer.to_string(), 1_000);
        assert_eq!(
            first,
            AdaptiveTimeoutSample {
                avg_ms: 1_000,
                variance_ms: 500,
            }
        );
        assert_eq!(timeout.get(peer, 1), Duration::from_millis(2_000));

        let second = timeout.put(peer.to_string(), 1_200);
        assert_eq!(
            second,
            AdaptiveTimeoutSample {
                avg_ms: 1_025,
                variance_ms: 425,
            }
        );
        assert_eq!(timeout.get(peer, 1), Duration::from_millis(1_875));
        assert_eq!(timeout.get(peer, 2), Duration::from_millis(3_750));
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_timeout_cache_expires_like_xache_generations() {
        let config = AdaptiveTimeoutConfig {
            max_age: Duration::from_millis(900),
            jitter: Duration::ZERO,
            ..AdaptiveTimeoutConfig::default()
        };
        let mut timeout = AdaptiveTimeout::new(config);
        let peer = "198.51.100.20:49737";

        timeout.put(peer.to_string(), 1_000);
        assert_eq!(timeout.get(peer, 1), Duration::from_millis(2_000));

        // xache rotates at 2/3 maxAge. Two untouched generations are enough
        // to discard the entry.
        tokio::time::advance(Duration::from_millis(1_200)).await;
        assert_eq!(timeout.get(peer, 1), Duration::from_millis(250));
    }

    // ── CongestionWindow tests ────────────────────────────────────────────────

    #[test]
    fn congestion_window_basic() {
        let mut cw = CongestionWindow::new(10);
        assert!(!cw.is_full());

        for _ in 0..10 {
            cw.send();
        }
        // window[0] == 10 == max_window → full
        assert!(cw.is_full());

        cw.recv();
        assert!(!cw.is_full());
    }

    #[test]
    fn congestion_window_drain_clears_oldest() {
        let mut cw = CongestionWindow::new(80);
        // Send 5 in quarter 0.
        for _ in 0..5 {
            cw.send();
        }
        assert_eq!(cw.total, 5);

        // Drain advances to quarter 1, clears quarter 1 (which is 0).
        cw.drain();
        assert_eq!(cw.total, 5); // nothing cleared yet (quarter 1 was 0)

        // Advance through all 4 quarters; original quarter 0 becomes the "oldest".
        cw.drain(); // → quarter 2
        cw.drain(); // → quarter 3
        cw.drain(); // → quarter 0 again; clears window[0] = 5
        assert_eq!(cw.total, 0);
        assert_eq!(cw.window[0], 0);
    }

    #[test]
    fn congestion_window_full_condition_total() {
        // total >= 2 * max_window triggers full
        let mut cw = CongestionWindow::new(5);
        // Send across two quarters so no single quarter hits max.
        for _ in 0..5 {
            cw.send();
        }
        cw.drain(); // advance to quarter 1
        for _ in 0..5 {
            cw.send();
        }
        // total = 10 = 2 * 5 → full
        assert!(cw.is_full());
    }

    #[test]
    fn congestion_window_full_condition_single_quarter() {
        let mut cw = CongestionWindow::new(3);
        cw.send();
        cw.send();
        cw.send();
        // window[0] == 3 == max_window → full
        assert!(cw.is_full());
    }

    #[test]
    fn congestion_window_clear() {
        let mut cw = CongestionWindow::new(10);
        for _ in 0..5 {
            cw.send();
        }
        cw.clear();
        assert_eq!(cw.total, 0);
        assert!(!cw.is_full());
    }

    #[test]
    fn congestion_window_large_public_limit_does_not_wrap_signed() {
        let cw = CongestionWindow::new(i32::MAX as usize + 1);
        assert!(!cw.is_full());
        assert_eq!(cw.max_window, i32::MAX as usize + 1);
    }

    // ── TID wrap test ─────────────────────────────────────────────────────────

    #[test]
    fn tid_wraps() {
        // u16 wrapping: 65535 + 1 = 0
        let tid: u16 = 65535;
        let next = tid.wrapping_add(1);
        assert_eq!(next, 0);
    }

    // ── Token tests ───────────────────────────────────────────────────────────

    fn compute_token(host: &str, secret: &[u8; 32]) -> [u8; 32] {
        let mut mac = Blake2bMac256::new_from_slice(secret).unwrap();
        mac.update(host.as_bytes());
        let hash = mac.finalize().into_bytes();
        let mut token = [0u8; 32];
        token.copy_from_slice(&hash);
        token
    }

    #[test]
    fn token_generation_deterministic() {
        let secret = [0xABu8; 32];
        let host = "192.168.1.1";
        let t1 = compute_token(host, &secret);
        let t2 = compute_token(host, &secret);
        assert_eq!(t1, t2);
    }

    #[test]
    fn token_generation_different_host() {
        let secret = [0xABu8; 32];
        let t1 = compute_token("192.168.1.1", &secret);
        let t2 = compute_token("192.168.1.2", &secret);
        assert_ne!(t1, t2);
    }

    #[test]
    fn token_generation_different_secret() {
        let s1 = [0xABu8; 32];
        let s2 = [0xCDu8; 32];
        let host = "10.0.0.1";
        let t1 = compute_token(host, &s1);
        let t2 = compute_token(host, &s2);
        assert_ne!(t1, t2);
    }

    #[test]
    fn token_validation_both_secrets() {
        let secrets = [[0x11u8; 32], [0x22u8; 32]];
        let host = "10.0.0.1";

        let t0 = compute_token(host, &secrets[0]);
        let t1 = compute_token(host, &secrets[1]);

        // Simulate validate_token logic: token matches either secret[0] or secret[1].
        let validate = |token: &[u8; 32]| -> bool {
            let v0 = compute_token(host, &secrets[0]);
            let v1 = compute_token(host, &secrets[1]);
            &v0 == token || &v1 == token
        };

        assert!(validate(&t0));
        assert!(validate(&t1));
    }

    #[test]
    fn token_validation_wrong_host_fails() {
        let secrets = [[0x11u8; 32], [0x22u8; 32]];
        let host = "10.0.0.1";
        let wrong_host = "10.0.0.2";

        let token = compute_token(host, &secrets[0]);

        let validate_wrong = |token: &[u8; 32]| -> bool {
            let v0 = compute_token(wrong_host, &secrets[0]);
            let v1 = compute_token(wrong_host, &secrets[1]);
            &v0 == token || &v1 == token
        };

        assert!(!validate_wrong(&token));
    }
}
