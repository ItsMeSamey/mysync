#![deny(clippy::all)]

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::{Instant, interval};

use libudx::{UdxRuntime, UdxSocket};

use crate::io::{
    AdaptiveTimeoutConfig, Io, IoConfig, IoEvent, IoStats, ReplyContext, RequestParams,
    TimeoutEvent,
};
use crate::messages::{Command, Ipv4Peer};
use crate::nat::Nat;
#[cfg(test)]
use crate::peer::peer_id;
use crate::peer::{NodeId, try_peer_id};
use crate::query::{
    IoResponseData, Query, QueryReply, QueryRequest, QueryResult, parse_bootstrap_str,
    resolve_bootstrap_nodes_with_fallbacks_on_runtime,
};
use crate::routing_table::{Node, RoutingTable, TableEvent};

const TICK_INTERVAL_MS: u64 = 5_000;
const DRAIN_INTERVAL_MS: u64 = 750;
const SLEEPING_INTERVAL_MS: u64 = 3 * TICK_INTERVAL_MS;
const REFRESH_TICKS: u64 = 60;
const STABLE_TICKS: u64 = 240;
const MORE_STABLE_TICKS: u64 = 3 * STABLE_TICKS;
const RECENT_NODE: u64 = 12;
const OLD_NODE: u64 = 360;
const MAX_REPINGING: u32 = 3;
const MAX_CHECKS: u32 = 10;
const DOWN_HINTS_RATE_LIMIT: u32 = 50;
const MAX_INFLIGHT_USER_REQUESTS: usize = 2048;
const MAX_ADDRESS_SAMPLES: usize = 256;
const MAX_INFLIGHT_DELAYED_PINGS: usize = 256;
const MAX_DEFERRED_REPLIES: usize = 512;
const MAX_FORWARDED_REPLY_DATAGRAMS: usize = 256;
const DELAYED_PING_NETWORK_OVERHEAD_MS: u64 = 1_000;

const CMD_PING: u64 = Command::Ping as u64;
const CMD_PING_NAT: u64 = Command::PingNat as u64;
const CMD_FIND_NODE: u64 = Command::FindNode as u64;
const CMD_DOWN_HINT: u64 = Command::DownHint as u64;
const CMD_DELAYED_PING: u64 = Command::DelayedPing as u64;

const ERR_UNKNOWN_COMMAND: u64 = 1;

type UserReply = (
    u64,
    Option<Vec<u8>>,
    bool,
    bool,
    Option<Ipv4Peer>,
    Option<UdxSocket>,
);

/// Internal sentinel sent on `UserRequest::reply_tx` by [`UserRequest::release`]
/// to instruct the deferred-reply pipeline to suppress the auto-emitted REPLY
/// packet (the relay-forwarding paths consume the inbound REQUEST without
/// responding; the original requester's REPLY arrives via the tid-preserved
/// chain instead).
const SUPPRESS_REPLY_SENTINEL: u64 = u64::MAX;

// ── Error ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
/// Errors returned by [`DhtHandle`] and [`spawn`].
#[non_exhaustive]
pub enum DhtError {
    /// Underlying I/O failed.
    #[error("IO error: {0}")]
    Io(#[from] crate::io::IoError),
    /// The DHT node has been destroyed.
    #[error("node destroyed")]
    Destroyed,
    /// The DHT node is temporarily suspended.
    #[error("node suspended")]
    Suspended,
    /// The internal command channel is closed.
    #[error("command channel closed")]
    ChannelClosed,
    /// Bootstrapping did not complete successfully.
    #[error("bootstrap failed")]
    BootstrapFailed,
    /// A request failed with the given message.
    #[error("request failed: {0}")]
    RequestFailed(String),
    /// A configured peer or bind host was not a valid IPv4 address.
    #[error("invalid IPv4 address: {0}")]
    InvalidAddress(String),
}

pub(crate) struct HandshakeRequestCompletion {
    pub(crate) response: Result<ResponseData, DhtError>,
    // True only before dispatch or after receiving the actor's terminal reply.
    pub(crate) settled: bool,
    pub(crate) followup_allowed: bool,
}

impl HandshakeRequestCompletion {
    fn observed(response: Result<ResponseData, DhtError>) -> Self {
        let followup_allowed = !matches!(
            &response,
            Err(DhtError::Destroyed
                | DhtError::Suspended
                | DhtError::ChannelClosed
                | DhtError::InvalidAddress(_))
        );
        Self {
            response,
            settled: true,
            followup_allowed,
        }
    }

    fn reply_lost() -> Self {
        Self {
            response: Err(DhtError::ChannelClosed),
            settled: false,
            followup_allowed: false,
        }
    }
}

// ── Public config / request / response types ──────────────────────────────────

/// Configuration for creating a DHT node.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DhtConfig {
    /// Bootstrap node addresses.
    pub bootstrap: Vec<String>,
    /// Explicit initial DHT nodes, matching dht-rpc's `nodes` option.
    pub nodes: Vec<Ipv4Peer>,
    /// Local port to bind.
    pub port: u16,
    /// Optional half-open server-port range `[start, end)`.
    pub port_range: Option<(u16, u16)>,
    /// Fall back to another/ephemeral port when the preferred port is busy.
    pub any_port: bool,
    /// Local host to bind.
    pub host: String,
    /// Whether to force ephemeral mode.
    pub ephemeral: Option<bool>,
    /// Enable dht-rpc's adaptive ephemeral-to-persistent transition when
    /// [`Self::ephemeral`] is not explicitly set.
    pub adaptive: bool,
    /// Probe server-socket reachability during bootstrap before the full
    /// adaptive stability interval elapses.
    pub quick_firewall: bool,
    /// Whether to advertise as firewalled.
    pub firewalled: bool,
    /// Query concurrency limit.
    pub concurrency: usize,
    /// Maximum query window size.
    pub max_window: usize,
    /// Maximum accepted DELAYED_PING delay. Zero uses the reference default.
    pub max_ping_delay: Duration,
    /// Emit down-hint requests during query maintenance.
    pub send_down_hints: bool,
    /// Maximum down-hint requests emitted per maintenance tick. `-1` in JS is
    /// represented by `u32::MAX` here.
    pub down_hints_rate_limit: u32,
    /// Optional routing-table admission filter.
    pub filter_node: Option<fn(&Ipv4Peer) -> bool>,
    /// Optional adaptive per-peer request timeout estimator.
    pub adaptive_timeout: Option<AdaptiveTimeoutConfig>,
}

impl Default for DhtConfig {
    fn default() -> Self {
        Self {
            bootstrap: vec![],
            nodes: vec![],
            port: 0,
            port_range: None,
            any_port: true,
            host: "0.0.0.0".to_string(),
            ephemeral: None,
            adaptive: true,
            quick_firewall: true,
            firewalled: true,
            concurrency: 10,
            max_window: 80,
            max_ping_delay: Duration::from_secs(10),
            send_down_hints: true,
            down_hints_rate_limit: DOWN_HINTS_RATE_LIMIT,
            filter_node: None,
            adaptive_timeout: None,
        }
    }
}

#[derive(Debug, Clone)]
/// Response to a ping request.
#[non_exhaustive]
pub struct PingResponse {
    /// Remote peer that replied.
    pub from: Ipv4Peer,
    /// Optional peer id reported by the remote node.
    pub id: Option<NodeId>,
    /// Round-trip time for the ping.
    pub rtt: Duration,
    /// Reflexive address: our address as seen by the remote node.
    pub to: Option<Ipv4Peer>,
    /// Nodes returned by the remote peer (closer nodes from its routing table).
    pub closer_nodes: Vec<Ipv4Peer>,
}

/// Options for [`DhtHandle::ping_with_options`] and
/// [`DhtHandle::delayed_ping_with_options`].
///
/// These mirror the packet-affecting dht-rpc ping options. Session ownership
/// is represented by Rust task/handle lifetimes rather than a JavaScript
/// `Session` object.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PingOptions {
    /// Optional zero-filled PING payload size.
    pub size: usize,
    /// Optional UDP TTL override. `None` or zero uses the socket default.
    pub ttl: Option<u32>,
    /// Whether normal request retries are enabled.
    pub retry: bool,
}

impl Default for PingOptions {
    fn default() -> Self {
        Self {
            size: 0,
            ttl: None,
            retry: true,
        }
    }
}

#[derive(Debug, Clone)]
/// Data returned from a DHT request.
#[non_exhaustive]
pub struct ResponseData {
    /// Remote peer that replied.
    pub from: Ipv4Peer,
    /// Reflexive address: our address as observed by the remote node.
    pub to: Ipv4Peer,
    /// Optional peer id reported by the remote node.
    pub id: Option<NodeId>,
    /// Optional response token.
    pub token: Option<[u8; 32]>,
    /// Nodes returned by the remote peer.
    pub closer_nodes: Vec<Ipv4Peer>,
    /// Response error code.
    pub error: u64,
    /// Optional response value.
    pub value: Option<Vec<u8>>,
    /// Round-trip time for the request.
    pub rtt: Duration,
}

#[derive(Debug, Clone)]
/// Parameters for a user-driven DHT query.
#[non_exhaustive]
pub struct UserQueryParams {
    /// Query target node id.
    pub target: NodeId,
    /// RPC command to send.
    pub command: u64,
    /// Optional query payload.
    pub value: Option<Vec<u8>>,
    /// Whether the query is a commit.
    pub commit: bool,
    /// Optional per-query concurrency override.
    pub concurrency: Option<usize>,
    /// Optional explicit starting nodes, preserving caller order.
    pub nodes: Vec<Ipv4Peer>,
    /// Optional prior replies to seed a closest-node query.
    pub replies: Vec<QueryReply>,
    /// Do not expand beyond explicit seed nodes/replies.
    pub only_closest_nodes: bool,
    /// Bypass congestion for the initial query requests.
    pub force: bool,
    /// Optional retry override for phase-one requests.
    pub retries: Option<u32>,
}

/// dht-rpc query counters, matching `dht.stats.queries`.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct DhtQueryStats {
    /// Queries that are currently active.
    pub active: u64,
    /// Queries created since this DHT instance started.
    pub total: u64,
}

/// Snapshot of dht-rpc request and query statistics.
///
/// `requests.commands` contains the four internal command counters in the
/// JavaScript order: PING, PING_NAT, FIND_NODE and DOWN_HINT.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct DhtRpcStats {
    /// Query lifecycle counters.
    pub queries: DhtQueryStats,
    /// Request lifecycle and per-command counters.
    pub requests: IoStats,
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
/// Parameters for a user-driven DHT request.
pub struct UserRequestParams {
    /// Optional request token.
    pub token: Option<[u8; 32]>,
    /// RPC command to send.
    pub command: u64,
    /// Optional target node id.
    pub target: Option<NodeId>,
    /// Optional request payload.
    pub value: Option<Vec<u8>>,
    /// Optional per-request timeout override (ms). Defaults to the dht-rpc DEFAULT_TIMEOUT_MS.
    pub timeout_ms: Option<u64>,
    /// Optional per-request retries override. Defaults to the dht-rpc DEFAULT_RETRIES.
    pub retries: Option<u32>,
    /// Optional IPv4 packet TTL for the request and retries.
    pub ttl: Option<u32>,
}

/// Options for replying to an incoming user request.
///
/// Mirrors Node `dht-rpc::Request.reply(value, opts)` / `error(code, opts)`:
/// `to` and `socket` default to the inbound request's origin/socket;
/// `closer_nodes` defaults to enabled; `token` defaults to enabled for
/// successful replies and disabled for error replies.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ReplyOptions {
    /// Override the reply destination. Defaults to the request's `from` peer.
    pub to: Option<Ipv4Peer>,
    /// Override the socket used to send the reply. Defaults to the socket on
    /// which the request arrived.
    pub socket: Option<UdxSocket>,
    /// Override token emission. `None` uses the Node dht-rpc default for the
    /// selected operation (`true` for `reply`, `false` for `error`).
    pub token: Option<bool>,
    /// Override closer-node emission. `None` defaults to `true`.
    pub closer_nodes: Option<bool>,
}

impl ReplyOptions {
    /// Creates reply options using the Node dht-rpc defaults.
    pub fn new() -> Self {
        Self::default()
    }
}

/// An incoming user-facing request forwarded from the DHT.
#[non_exhaustive]
pub struct UserRequest {
    /// Origin peer for the request.
    pub from: Ipv4Peer,
    /// Optional origin peer id.
    pub id: Option<NodeId>,
    /// Transaction id from the inbound request, preserved end-to-end through
    /// any relay hops so the eventual REPLY matches the originator's inflight
    /// entry. Mirrors Node `dht-rpc/lib/io.js` Request.tid semantics.
    pub tid: u16,
    /// Optional request token.
    pub token: Option<[u8; 32]>,
    /// RPC command received.
    pub command: u64,
    /// Optional target node id.
    pub target: Option<NodeId>,
    /// Optional request payload.
    pub value: Option<Vec<u8>>,
    pub(crate) inbound_socket: Option<UdxSocket>,
    reply_tx: Option<oneshot::Sender<UserReply>>,
}

impl UserRequest {
    /// Replies to the request with a value and success code.
    pub fn reply(&mut self, value: Option<Vec<u8>>) {
        self.reply_with_options(value, ReplyOptions::default());
    }

    /// Replies to the request using explicit dht-rpc reply options.
    pub fn reply_with_options(&mut self, value: Option<Vec<u8>>, options: ReplyOptions) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send((
                0,
                value,
                options.token.unwrap_or(true),
                options.closer_nodes.unwrap_or(true),
                options.to,
                options.socket,
            ));
        }
    }

    /// Replies to the request with an error code.
    pub fn error(&mut self, code: u64) {
        self.error_with_options(code, ReplyOptions::default());
    }

    /// Replies to the request with an error code and explicit dht-rpc options.
    pub fn error_with_options(&mut self, code: u64, options: ReplyOptions) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send((
                code,
                None,
                options.token.unwrap_or(false),
                options.closer_nodes.unwrap_or(true),
                options.to,
                options.socket,
            ));
        }
    }

    /// Reply without adding a token or closer-node list.
    pub(crate) fn reply_without_metadata(&mut self, value: Option<Vec<u8>>) {
        self.reply_with_options(
            value,
            ReplyOptions {
                token: Some(false),
                closer_nodes: Some(false),
                ..ReplyOptions::default()
            },
        );
    }

    /// Reply with closer nodes but without generating a token.
    pub(crate) fn reply_with_closer_nodes_only(&mut self, value: Option<Vec<u8>>) {
        self.reply_with_options(
            value,
            ReplyOptions {
                token: Some(false),
                closer_nodes: Some(true),
                ..ReplyOptions::default()
            },
        );
    }

    /// Consume the request without emitting any reply. The deferred-reply
    /// pipeline that normally fires `ERR_UNKNOWN_COMMAND` on a dropped
    /// `reply_tx` is suppressed via an internal sentinel error code
    /// (`SUPPRESS_REPLY_SENTINEL`).
    ///
    /// Used by relay-forwarding paths that consume the inbound REQUEST
    /// without responding — the original requester's REPLY arrives via the
    /// tid-preserved relay chain, not via this hop. Mirrors Node behaviour:
    /// `dht-rpc::Request.relay(value, to)` does not also call
    /// `req.reply(...)`. Without this, the inbound `req` would auto-emit a
    /// REPLY using the preserved tid (= original client's tid), racing
    /// against the genuine REPLY arriving via the chain's tail and causing
    /// the client to match on the first arrival (typically an error).
    pub fn release(&mut self) {
        if let Some(tx) = self.reply_tx.take() {
            let _ = tx.send((SUPPRESS_REPLY_SENTINEL, None, false, false, None, None));
        }
    }
}

// ── Internal command channel ──────────────────────────────────────────────────

enum DhtCommand {
    Bootstrapped {
        reply_tx: oneshot::Sender<Result<(), DhtError>>,
    },
    Ping {
        host: String,
        port: u16,
        options: PingOptions,
        reply_tx: oneshot::Sender<Result<PingResponse, DhtError>>,
    },
    DelayedPing {
        host: String,
        port: u16,
        delay: Duration,
        options: PingOptions,
        reply_tx: oneshot::Sender<Result<ResponseData, DhtError>>,
    },
    FindNode {
        target: NodeId,
        reply_tx: oneshot::Sender<Result<QueryResult, DhtError>>,
    },
    Query {
        params: UserQueryParams,
        reply_tx: oneshot::Sender<Result<QueryResult, DhtError>>,
    },
    Request {
        params: UserRequestParams,
        host: String,
        port: u16,
        socket: Option<UdxSocket>,
        reply_tx: oneshot::Sender<Result<ResponseData, DhtError>>,
    },
    Relay {
        command: u64,
        target: Option<NodeId>,
        value: Option<Vec<u8>>,
        to: Ipv4Peer,
        preserve_tid: Option<u16>,
        socket: Option<UdxSocket>,
    },
    SendReplyTo {
        tid: u16,
        target: Option<NodeId>,
        to: Ipv4Peer,
        value: Option<Vec<u8>>,
        include_token: bool,
        include_closer_nodes: bool,
        socket: Option<UdxSocket>,
    },
    SubscribeRequests {
        reply_tx: oneshot::Sender<mpsc::UnboundedReceiver<UserRequest>>,
    },
    TableSize {
        reply_tx: oneshot::Sender<usize>,
    },
    Stats {
        reply_tx: oneshot::Sender<DhtRpcStats>,
    },
    Suspend {
        reply_tx: oneshot::Sender<Result<(), DhtError>>,
    },
    Resume {
        reply_tx: oneshot::Sender<Result<(), DhtError>>,
    },
    NetworkChanged {
        reply_tx: oneshot::Sender<Result<(), DhtError>>,
    },
    Destroy {
        reply_tx: oneshot::Sender<Result<(), DhtError>>,
    },
    LocalPort {
        reply_tx: oneshot::Sender<Result<u16, DhtError>>,
    },
    TableId {
        reply_tx: oneshot::Sender<Option<NodeId>>,
    },
    ServerSocket {
        reply_tx: oneshot::Sender<Option<UdxSocket>>,
    },
    ListenSocket {
        reply_tx: oneshot::Sender<(UdxSocket, crate::io::ListenerLease)>,
    },
    RemoteAddress {
        reply_tx: oneshot::Sender<(Option<Ipv4Peer>, u64)>,
    },
    PingViaSocket {
        target: Ipv4Peer,
        socket: UdxSocket,
        reply_tx: oneshot::Sender<Result<PingResponse, DhtError>>,
    },
}

// ── Standalone (non-query) inflight tracking ──────────────────────────────────

enum StandaloneRequest {
    Ping(oneshot::Sender<Result<PingResponse, DhtError>>),
    UserRequest(oneshot::Sender<Result<ResponseData, DhtError>>),
    Reping {
        new_node: Node,
        old_node_id: NodeId,
        last_seen_tick: u64,
    },
    Check {
        node_id: NodeId,
        last_seen_tick: u64,
    },
    AdaptiveProbe {
        generation: u64,
    },
}

struct AdaptiveProbeState {
    generation: u64,
    only_firewall: bool,
    pending: usize,
    total: usize,
    responses: Vec<Ipv4Peer>,
}

struct DeferredReply {
    to: Ipv4Peer,
    reply_ctx: ReplyContext,
    socket_override: Option<UdxSocket>,
    tid: u16,
    target: Option<NodeId>,
    error: u64,
    value: Option<Vec<u8>>,
    include_token: bool,
    include_closer_nodes: bool,
}

// ── DhtHandle (user-facing, Send + Sync + Clone) ──────────────────────────────

/// Handle for interacting with a running DHT node.
#[derive(Clone)]
pub struct DhtHandle {
    #[cfg(windows)]
    originals: crate::io::DhtOriginalPair,
    cmd_tx: mpsc::UnboundedSender<DhtCommand>,
    inbound_reply_tx: mpsc::Sender<(SocketAddr, Vec<u8>)>,
    wire: crate::io::WireCounters,
    table: Arc<Mutex<RoutingTable>>,
    max_ping_delay: Duration,
}

impl DhtHandle {
    /// Returns the original socket pair retained by this DHT actor.
    #[cfg(windows)]
    pub fn original_pair(&self) -> crate::io::DhtOriginalPair {
        self.originals.clone()
    }

    /// Snapshot of cumulative wire bytes (sent, received) since the DHT
    /// started. Counts every UDP datagram exchanged by this node, including
    /// retries, queries, replies, and relays.
    pub fn wire_stats(&self) -> (u64, u64) {
        self.wire.snapshot()
    }

    /// Borrow the shared wire-counter handle. Useful when you want a long-
    /// lived reference (e.g. for periodic sampling from a UI thread) without
    /// going through `wire_stats()` repeatedly.
    pub fn wire_counters(&self) -> crate::io::WireCounters {
        self.wire.clone()
    }

    /// Return up to `limit` recently-responsive DHT nodes from the local
    /// routing table, ordered by `seen_tick` descending. Used by
    /// [`crate::nat::Nat::auto_sample`] to pick ping targets that are
    /// likely to respond. Applies Node's skip-5-if-cache≥8 rule so the
    /// freshest nodes (probably engaged in current traffic) are not
    /// re-used as NAT-sample targets.
    pub(crate) fn recent_nodes(&self, limit: usize) -> Vec<Ipv4Peer> {
        let table = match self.table.lock() {
            Ok(t) => t,
            Err(_) => return Vec::new(),
        };
        table
            .recent(limit)
            .into_iter()
            .map(|n| Ipv4Peer {
                host: n.host.clone(),
                port: n.port,
            })
            .collect()
    }

    /// Forward inbound reply bytes from a non-`Io` socket (puncher socket)
    /// to the actor for TID matching. Used by the auto_sample forwarder
    /// task. Fire-and-forget; the actor is the source of truth for TID
    /// resolution.
    pub(crate) fn forward_inbound_reply_bytes(&self, addr: SocketAddr, data: Vec<u8>) {
        let _ = self.inbound_reply_tx.try_send((addr, data));
    }

    /// Insert a node directly into the local routing table, bypassing the
    /// normal discovery/query path. Used only by unit tests that need
    /// deterministic `recent_nodes()` candidates (e.g. `Nat::auto_sample`
    /// tests) without a live bootstrap round-trip.
    #[cfg(test)]
    pub(crate) fn insert_node_for_test(&self, node: crate::routing_table::Node) {
        if let Ok(mut table) = self.table.lock() {
            table.add(node);
        }
    }
}

impl DhtHandle {
    /// Waits until the node has finished bootstrapping.
    pub async fn bootstrapped(&self) -> Result<(), DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Bootstrapped { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Sends a ping to `host:port`.
    pub async fn ping(&self, host: &str, port: u16) -> Result<PingResponse, DhtError> {
        self.ping_with_options(host, port, PingOptions::default())
            .await
    }

    /// Sends a ping with dht-rpc-compatible payload, TTL, and retry options.
    pub async fn ping_with_options(
        &self,
        host: &str,
        port: u16,
        options: PingOptions,
    ) -> Result<PingResponse, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Ping {
                host: host.to_string(),
                port,
                options,
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Sends a delayed ping to `host:port`.
    ///
    /// The sender adds one second of network overhead to the request timeout,
    /// matching dht-rpc. Delays above the node's configured
    /// [`DhtConfig::max_ping_delay`] are rejected locally.
    pub async fn delayed_ping(
        &self,
        host: &str,
        port: u16,
        delay: Duration,
    ) -> Result<ResponseData, DhtError> {
        self.delayed_ping_with_options(host, port, delay, PingOptions::default())
            .await
    }

    /// Sends a delayed ping with dht-rpc-compatible TTL/retry options.
    /// `PingOptions::size` is ignored because DELAYED_PING's value is the
    /// encoded delay, matching the JavaScript implementation.
    pub async fn delayed_ping_with_options(
        &self,
        host: &str,
        port: u16,
        delay: Duration,
        options: PingOptions,
    ) -> Result<ResponseData, DhtError> {
        if delay > self.max_ping_delay {
            return Err(DhtError::RequestFailed(format!(
                "delay exceeds max delay: {}ms",
                self.max_ping_delay.as_millis()
            )));
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::DelayedPing {
                host: host.to_string(),
                port,
                delay,
                options,
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Send a one-shot ping out via the supplied `socket` (typically a
    /// puncher socket) and resolve with the reply. Used by
    /// [`crate::nat::Nat::auto_sample`] to seed reflexive NAT samples
    /// from the puncher socket's own UDP binding, since the reflexive
    /// observation must reflect that socket's NAT mapping — not the
    /// main DHT socket's. No automatic retry.
    pub(crate) async fn ping_via_socket(
        &self,
        target: Ipv4Peer,
        socket: UdxSocket,
    ) -> Result<PingResponse, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::PingViaSocket {
                target,
                socket,
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Runs a `find_node` query for `target`.
    pub async fn find_node(&self, target: NodeId) -> Result<Vec<QueryReply>, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::FindNode {
                target,
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;
        Ok(rx
            .await
            .map_err(|_| DhtError::ChannelClosed)??
            .closest_replies)
    }

    /// Runs a custom DHT query.
    pub async fn query(&self, params: UserQueryParams) -> Result<Vec<QueryReply>, DhtError> {
        Ok(self.query_full(params).await?.replies)
    }

    pub(crate) async fn query_closest(
        &self,
        params: UserQueryParams,
    ) -> Result<Vec<QueryReply>, DhtError> {
        Ok(self.query_full(params).await?.closest_replies)
    }

    pub(crate) async fn query_full(
        &self,
        params: UserQueryParams,
    ) -> Result<QueryResult, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Query {
                params,
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Sends a request to a remote peer.
    pub async fn request(
        &self,
        params: UserRequestParams,
        host: &str,
        port: u16,
    ) -> Result<ResponseData, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Request {
                params,
                host: host.to_string(),
                port,
                socket: None,
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    pub(crate) async fn request_via_socket(
        &self,
        params: UserRequestParams,
        host: &str,
        port: u16,
        socket: UdxSocket,
    ) -> Result<ResponseData, DhtError> {
        // Keep a socket handle alive on the caller side for the full pending
        // request. The actor only needs ownership long enough to queue the
        // datagram, and a freshly-created caller socket would otherwise be
        // destroyed before its reply receiver sees the response.
        let _socket_guard = socket.clone();
        let mut datagrams = socket
            .recv_start_bounded()
            .map_err(|err| DhtError::RequestFailed(err.to_string()))?;
        let (tx, mut rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Request {
                params,
                host: host.to_string(),
                port,
                socket: Some(socket),
                reply_tx: tx,
            })
            .map_err(|_| DhtError::ChannelClosed)?;

        loop {
            tokio::select! {
                result = &mut rx => return result.map_err(|_| DhtError::ChannelClosed)?,
                datagram = datagrams.recv() => {
                    let Some(datagram) = datagram else {
                        return Err(DhtError::RequestFailed("route socket closed".into()));
                    };
                    if datagram.data.len() > 1 {
                        self.forward_inbound_reply_bytes(datagram.addr, datagram.data);
                    }
                }
            }
        }
    }

    /// Used only by retained connection-setup owners. Socket subscription loss
    /// does not end ownership of the actor request's reply receiver.
    pub(crate) async fn request_handshake_settled(
        &self,
        params: UserRequestParams,
        host: &str,
        port: u16,
        socket: Option<UdxSocket>,
    ) -> HandshakeRequestCompletion {
        let _socket_guard = socket.clone();
        let datagrams = match socket.as_ref() {
            Some(socket) => match socket.recv_start_bounded() {
                Ok(receiver) => Some(receiver),
                Err(error) => {
                    return HandshakeRequestCompletion::observed(Err(DhtError::RequestFailed(
                        error.to_string(),
                    )));
                }
            },
            None => None,
        };
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(DhtCommand::Request {
                params,
                host: host.to_string(),
                port,
                socket,
                reply_tx: tx,
            })
            .is_err()
        {
            return HandshakeRequestCompletion::observed(Err(DhtError::ChannelClosed));
        }
        self.wait_handshake_completion(rx, datagrams).await
    }

    async fn wait_handshake_completion(
        &self,
        mut rx: oneshot::Receiver<Result<ResponseData, DhtError>>,
        mut datagrams: Option<mpsc::Receiver<libudx::Datagram>>,
    ) -> HandshakeRequestCompletion {
        let Some(datagrams) = datagrams.as_mut() else {
            return match rx.await {
                Ok(response) => HandshakeRequestCompletion::observed(response),
                Err(_) => HandshakeRequestCompletion::reply_lost(),
            };
        };
        loop {
            tokio::select! {
                reply = &mut rx => return match reply {
                    Ok(response) => HandshakeRequestCompletion::observed(response),
                    Err(_) => HandshakeRequestCompletion::reply_lost(),
                },
                datagram = datagrams.recv() => {
                    let Some(datagram) = datagram else {
                        let mut completion = match rx.await {
                            Ok(response) => HandshakeRequestCompletion::observed(response),
                            Err(_) => HandshakeRequestCompletion::reply_lost(),
                        };
                        completion.response = Err(DhtError::RequestFailed("route socket closed".into()));
                        return completion;
                    };
                    if datagram.data.len() > 1 {
                        self.forward_inbound_reply_bytes(datagram.addr, datagram.data);
                    }
                }
            }
        }
    }

    /// Fire-and-forget relay send (no response tracking).
    /// Relays an RPC command to `to` without waiting for a reply.
    pub fn relay(
        &self,
        command: u64,
        target: Option<NodeId>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
    ) -> Result<(), DhtError> {
        self.cmd_tx
            .send(DhtCommand::Relay {
                command,
                target,
                value,
                to: to.clone(),
                preserve_tid: None,
                socket: None,
            })
            .map_err(|_| DhtError::ChannelClosed)
    }

    /// Fire-and-forget relay send that PRESERVES the inbound request's tid.
    ///
    /// Used by handshake-routing logic when forwarding a response back through
    /// a relay chain (mode FROM_SERVER). Mirrors Node `dht-rpc::Request.relay`:
    /// the tid is kept end-to-end so the original requester's inflight entry
    /// matches when the eventual REPLY arrives. Without this, the response is
    /// silently dropped at the relay hop.
    pub fn relay_with_tid(
        &self,
        command: u64,
        target: Option<NodeId>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
        tid: u16,
    ) -> Result<(), DhtError> {
        self.cmd_tx
            .send(DhtCommand::Relay {
                command,
                target,
                value,
                to: to.clone(),
                preserve_tid: Some(tid),
                socket: None,
            })
            .map_err(|_| DhtError::ChannelClosed)
    }

    pub(crate) fn relay_with_tid_on_socket(
        &self,
        command: u64,
        target: Option<NodeId>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
        tid: u16,
        socket: &UdxSocket,
    ) -> Result<(), DhtError> {
        self.cmd_tx
            .send(DhtCommand::Relay {
                command,
                target,
                value,
                to: to.clone(),
                preserve_tid: Some(tid),
                socket: Some(socket.clone()),
            })
            .map_err(|_| DhtError::ChannelClosed)
    }

    /// Fire-and-forget REPLY send to an arbitrary address using the supplied
    /// tid. Mirrors Node `dht-rpc::Request.reply(value, { to })`.
    ///
    /// Used by handshake routing when an FE-holder finalises the tid-preserved
    /// relay chain by sending the REPLY directly to the original client
    /// (FROM_SERVER → REPLY transition). The `tid` must be the inbound
    /// request's tid (= the original client's inflight tid, propagated end-to-end
    /// via [`Self::relay_with_tid`] at the previous hop).
    pub fn send_reply_to(
        &self,
        tid: u16,
        target: Option<NodeId>,
        to: &Ipv4Peer,
        value: Option<Vec<u8>>,
    ) -> Result<(), DhtError> {
        self.cmd_tx
            .send(DhtCommand::SendReplyTo {
                tid,
                target,
                to: to.clone(),
                value,
                include_token: true,
                include_closer_nodes: true,
                socket: None,
            })
            .map_err(|_| DhtError::ChannelClosed)
    }

    pub(crate) fn send_reply_to_without_metadata(
        &self,
        tid: u16,
        target: Option<NodeId>,
        to: &Ipv4Peer,
        value: Option<Vec<u8>>,
    ) -> Result<(), DhtError> {
        self.cmd_tx
            .send(DhtCommand::SendReplyTo {
                tid,
                target,
                to: to.clone(),
                value,
                include_token: false,
                include_closer_nodes: false,
                socket: None,
            })
            .map_err(|_| DhtError::ChannelClosed)
    }

    pub(crate) fn send_reply_to_without_metadata_on_socket(
        &self,
        tid: u16,
        target: Option<NodeId>,
        to: &Ipv4Peer,
        value: Option<Vec<u8>>,
        socket: &UdxSocket,
    ) -> Result<(), DhtError> {
        self.cmd_tx
            .send(DhtCommand::SendReplyTo {
                tid,
                target,
                to: to.clone(),
                value,
                include_token: false,
                include_closer_nodes: false,
                socket: Some(socket.clone()),
            })
            .map_err(|_| DhtError::ChannelClosed)
    }

    /// Subscribes to forwarded user requests.
    pub async fn subscribe_requests(&self) -> Option<mpsc::UnboundedReceiver<UserRequest>> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::SubscribeRequests { reply_tx: tx })
            .ok()?;
        rx.await.ok()
    }

    /// Returns the current routing table size.
    pub async fn table_size(&self) -> Result<usize, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::TableSize { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)
    }

    /// Return a dht-rpc-compatible statistics snapshot.
    pub async fn stats(&self) -> Result<DhtRpcStats, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Stats { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)
    }

    /// Destroys the running DHT node.
    pub async fn destroy(&self) -> Result<(), DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Destroy { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Suspend DHT network I/O while retaining the routing table and handle.
    pub async fn suspend(&self) -> Result<(), DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Suspend { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Rebind network I/O after [`Self::suspend`].
    pub async fn resume(&self) -> Result<(), DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::Resume { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Refresh network-dependent DHT state without closing live UDP sockets.
    pub async fn network_changed(&self) -> Result<(), DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::NetworkChanged { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Returns the local bound port.
    pub async fn local_port(&self) -> Result<u16, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::LocalPort { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)?
    }

    /// Returns the node's current routing table ID, or None if not yet assigned.
    pub async fn table_id(&self) -> Result<Option<NodeId>, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::TableId { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)
    }

    /// Returns a shared reference to the DHT server socket for UDX stream multiplexing.
    pub async fn server_socket(&self) -> Result<Option<UdxSocket>, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::ServerSocket { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)
    }

    /// Returns the actual listen socket (the socket bound to the advertised port).
    pub async fn listen_socket(&self) -> Result<Option<UdxSocket>, DhtError> {
        self.leased_listener().await.map(|(socket, _)| Some(socket))
    }

    pub(crate) async fn leased_listener(
        &self,
    ) -> Result<(UdxSocket, crate::io::ListenerLease), DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::ListenSocket { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        rx.await.map_err(|_| DhtError::ChannelClosed)
    }

    /// Returns the externally-observed IPv4 address of this node, as inferred
    /// from the `to` field of inbound DHT messages (NAT consensus).
    ///
    /// Returns `None` if the NAT analysis hasn't yet settled — typically until
    /// at least 3 responses have been processed when running firewalled, or
    /// 1 response when running unfirewalled. Mirrors Node Hyperswarm's
    /// `dht.remoteAddress()`.
    pub async fn remote_address(&self) -> Result<Option<Ipv4Peer>, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::RemoteAddress { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        let (addr, _firewall) = rx.await.map_err(|_| DhtError::ChannelClosed)?;
        Ok(addr)
    }

    /// Returns the current firewall classification (one of `FIREWALL_OPEN`,
    /// `FIREWALL_UNKNOWN`, `FIREWALL_CONSISTENT`, `FIREWALL_RANDOM` constants
    /// from [`crate::hyperdht_messages`]).
    ///
    /// Mirrors Node Hyperswarm's `dht.firewalled`.
    pub async fn firewalled(&self) -> Result<u64, DhtError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DhtCommand::RemoteAddress { reply_tx: tx })
            .map_err(|_| DhtError::ChannelClosed)?;
        let (_addr, firewall) = rx.await.map_err(|_| DhtError::ChannelClosed)?;
        Ok(firewall)
    }
}

// ── DhtNode (internal background actor) ──────────────────────────────────────

struct DhtNode {
    io: Io,
    table: Arc<Mutex<RoutingTable>>,
    config: DhtConfig,
    local_port: u16,
    tick: u64,
    refresh_ticks: u64,
    repinging: u32,
    checks: u32,
    bootstrapped: bool,
    bootstrap_waiters: Vec<oneshot::Sender<Result<(), DhtError>>>,

    active_queries: HashMap<u64, Query>,
    query_total: u64,
    tid_to_query: HashMap<u16, (u64, bool)>,
    slow_query_tids: HashSet<u16>,
    standalone_tids: HashMap<u16, StandaloneRequest>,
    next_query_id: u64,

    cmd_rx: mpsc::UnboundedReceiver<DhtCommand>,
    inbound_reply_rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    request_subscribers: Vec<mpsc::UnboundedSender<UserRequest>>,
    request_admission: Arc<Semaphore>,
    delayed_ping_admission: Arc<Semaphore>,

    destroyed: bool,
    suspended: bool,
    last_tick_time: Instant,
    down_hints_per_tick: u32,
    bootstrap_query_id: Option<u64>,
    bootstrap_fallbacks: HashMap<(String, u16), (String, u16)>,
    deferred_reply_tx: mpsc::Sender<DeferredReply>,
    deferred_reply_rx: mpsc::Receiver<DeferredReply>,

    needs_id_update: bool,
    addr_samples: std::collections::VecDeque<Ipv4Peer>,
    nat: Nat,
    adaptive: bool,
    stable_ticks: u64,
    last_stable_host: Option<String>,
    quick_firewall_done: bool,
    adaptive_probe: Option<AdaptiveProbeState>,
    next_adaptive_probe_generation: u64,
}

fn public_remote_address(
    firewalled: bool,
    server_port: u16,
    observed: Option<&Ipv4Peer>,
) -> Option<Ipv4Peer> {
    if firewalled {
        return None;
    }
    observed
        .filter(|external| external.port == server_port)
        .cloned()
}

impl DhtNode {
    async fn run(mut self) -> Result<(), DhtError> {
        let own_id = {
            let t = self.table.lock().map_err(|_| DhtError::ChannelClosed)?;
            *t.id()
        };

        self.start_bootstrap(own_id);

        let mut drain_interval = interval(Duration::from_millis(DRAIN_INTERVAL_MS));
        let mut tick_interval = interval(Duration::from_millis(TICK_INTERVAL_MS));

        loop {
            if self.destroyed {
                break;
            }

            let timeout_at = self.io.next_timeout_deadline();

            tokio::select! {
                biased;

                Some(event) = self.io.recv(), if !self.suspended => {
                    self.handle_io_event(event);
                },

                _ = drain_interval.tick(), if !self.suspended => {
                    self.io.drain();
                },

                _ = tokio::time::sleep_until(timeout_at), if !self.suspended => {
                    let timeouts = self.io.check_timeouts();
                    for tid in self.io.take_cycle_events() {
                        self.handle_request_cycle(tid);
                    }
                    for evt in timeouts {
                        self.handle_timeout(evt);
                    }
                },

                _ = tick_interval.tick(), if !self.suspended => {
                    self.handle_tick();
                },

                Some(reply) = self.deferred_reply_rx.recv() => {
                    self.handle_deferred_reply(reply);
                },

                Some((addr, data)) = self.inbound_reply_rx.recv() => {
                    if let Some(event) = self.io.handle_inbound_reply_bytes(addr, data) {
                        self.handle_io_event(event);
                    }
                },

                Some(cmd) = self.cmd_rx.recv() => {
                    if self.handle_command(cmd).await {
                        break;
                    }
                },
            }
        }

        self.io.destroy().await?;
        Ok(())
    }

    fn start_bootstrap(&mut self, own_id: NodeId) {
        let bootstrap_nodes: Vec<(String, u16)> = self
            .config
            .bootstrap
            .iter()
            .filter_map(|s| parse_bootstrap_str(s))
            .collect();

        let (result_tx, _result_rx) = oneshot::channel::<QueryResult>();
        let query_id = self.next_query_id;
        self.next_query_id += 1;
        self.bootstrap_query_id = Some(query_id);

        let mut q = Query::new(
            own_id,
            true,
            CMD_FIND_NODE,
            None,
            self.config.concurrency,
            false,
            result_tx,
            Arc::clone(&self.table),
            own_id,
        );
        self.query_total = self.query_total.saturating_add(1);

        q.add_from_table();
        q.add_nodes(&bootstrap_nodes);

        let requests = q.poll_requests();
        if q.is_finished() {
            self.on_query_removed(query_id);
        } else {
            self.active_queries.insert(query_id, q);
            self.dispatch_query_requests(query_id, requests);
        }

        tracing::debug!(query_id, "bootstrap query started");
    }

    fn handle_io_event(&mut self, event: IoEvent) {
        match event {
            IoEvent::IncomingRequest(req) => {
                let accepted_node = self.accepts_node(&req.from);
                if accepted_node
                    && req.id.is_some()
                    && req.to.port != 0
                    && !req.to.host.is_empty()
                    && req.reply_ctx.socket_kind
                        == if self.config.firewalled {
                            crate::io::SocketKind::Client
                        } else {
                            crate::io::SocketKind::Server
                        }
                {
                    if self.needs_id_update {
                        self.record_address_sample(req.to.clone());
                    }
                    self.nat.add(&req.to, &req.from);
                }
                if accepted_node {
                    self.add_node_from_network(req.from.clone(), req.id);
                }
                self.handle_incoming_request(req);
            }
            IoEvent::Response {
                tid,
                from,
                id,
                token,
                closer_nodes,
                error,
                value,
                rtt,
                request,
                to,
            } => {
                let accepted_node = self.accepts_node(&from);
                if accepted_node {
                    self.add_node_from_network(from.clone(), id);
                }

                if accepted_node
                    && request.command != CMD_PING_NAT
                    && to.port != 0
                    && !to.host.is_empty()
                {
                    if self.needs_id_update {
                        self.record_address_sample(to.clone());
                    }
                    self.nat.add(&to, &from);
                }

                let data = IoResponseData {
                    from: from.clone(),
                    to: to.clone(),
                    from_id: id,
                    token,
                    closer_nodes: closer_nodes.clone(),
                    error,
                    value: value.clone(),
                    rtt,
                };

                if let Some((query_id, is_commit)) = self.tid_to_query.remove(&tid) {
                    if !is_commit
                        && self.slow_query_tids.remove(&tid)
                        && let Some(query) = self.active_queries.get_mut(&query_id)
                    {
                        query.on_slow_done();
                    }
                    if is_commit {
                        let finished = self
                            .active_queries
                            .get_mut(&query_id)
                            .map(|q| q.on_commit_done(error == 0))
                            .unwrap_or(true);
                        if finished {
                            self.active_queries.remove(&query_id);
                            self.on_query_removed(query_id);
                        }
                    } else {
                        let reqs = self
                            .active_queries
                            .get_mut(&query_id)
                            .map(|q| q.on_response(data))
                            .unwrap_or_default();
                        self.dispatch_query_requests(query_id, reqs);
                        if self
                            .active_queries
                            .get(&query_id)
                            .map(|q| q.is_finished())
                            .unwrap_or(false)
                        {
                            self.active_queries.remove(&query_id);
                            self.on_query_removed(query_id);
                        }
                    }
                } else if let Some(standalone) = self.standalone_tids.remove(&tid) {
                    self.handle_standalone_response(
                        standalone,
                        ResponseData {
                            from,
                            to: to.clone(),
                            id,
                            token,
                            closer_nodes,
                            error,
                            value,
                            rtt,
                        },
                        to,
                    );
                }
            }
        }
    }

    fn accepts_node(&self, peer: &Ipv4Peer) -> bool {
        self.config.filter_node.is_none_or(|filter| filter(peer))
    }

    fn handle_incoming_request(&mut self, req: crate::io::IncomingRequest) {
        if req.internal {
            match req.command {
                CMD_PING => {
                    self.send_internal_reply(&req, 0, false, false);
                }
                CMD_DELAYED_PING => {
                    self.handle_delayed_ping(req);
                }
                CMD_PING_NAT => {
                    let mut req = req;
                    if let Some(ref val) = req.value
                        && val.len() >= 2
                    {
                        let port = u16::from_le_bytes([val[0], val[1]]);
                        if port != 0 {
                            req.from.port = port;
                            self.send_internal_reply(&req, 0, false, false);
                        }
                    }
                }
                CMD_FIND_NODE => {
                    if req.target.is_some() {
                        self.send_internal_reply(&req, 0, false, true);
                    }
                }
                CMD_DOWN_HINT => {
                    self.handle_down_hint_request(&req);
                    self.send_internal_reply(&req, 0, false, false);
                }
                _ => {
                    self.send_internal_reply(&req, ERR_UNKNOWN_COMMAND, false, true);
                }
            }
        } else {
            self.forward_user_request(req);
        }
    }

    fn send_internal_reply(
        &mut self,
        req: &crate::io::IncomingRequest,
        error: u64,
        include_token: bool,
        include_closer_nodes: bool,
    ) {
        self.io.send_reply_deferred(
            &req.from,
            req.reply_ctx.clone(),
            req.tid,
            req.target,
            error,
            None,
            include_token,
            include_closer_nodes,
            None,
        );
    }

    fn handle_delayed_ping(&mut self, req: crate::io::IncomingRequest) {
        let delay_ms = match &req.value {
            Some(v) if v.len() >= 4 => u32::from_le_bytes([v[0], v[1], v[2], v[3]]),
            _ => return,
        };

        let max_delay = if self.config.max_ping_delay.is_zero() {
            DhtConfig::default().max_ping_delay
        } else {
            self.config.max_ping_delay
        };
        if Duration::from_millis(u64::from(delay_ms)) > max_delay {
            return;
        }
        let Ok(admission) = Arc::clone(&self.delayed_ping_admission).try_acquire_owned() else {
            return;
        };

        let duration = Duration::from_millis(delay_ms as u64);
        let tx = self.deferred_reply_tx.clone();
        let reply = DeferredReply {
            to: req.from,
            reply_ctx: req.reply_ctx,
            socket_override: None,
            tid: req.tid,
            target: req.target,
            error: 0,
            value: None,
            include_token: false,
            include_closer_nodes: false,
        };
        tokio::spawn(async move {
            let _admission = admission;
            tokio::time::sleep(duration).await;
            let _ = tx.send(reply).await;
        });
    }

    fn handle_down_hint_request(&mut self, req: &crate::io::IncomingRequest) {
        let val = match &req.value {
            Some(v) if v.len() >= 6 => v.clone(),
            _ => return,
        };

        let ip_bytes: [u8; 4] = [val[0], val[1], val[2], val[3]];
        let port = u16::from_le_bytes([val[4], val[5]]);
        let host = Ipv4Addr::from(ip_bytes).to_string();
        let Ok(node_id) = try_peer_id(&host, port) else {
            return;
        };

        let (found_id, found_host, found_port, seen_tick, pinged_tick) = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            if let Some(node) = table.get(&node_id) {
                (
                    node.id,
                    node.host.clone(),
                    node.port,
                    node.seen_tick,
                    node.pinged_tick,
                )
            } else {
                return;
            }
        };

        if self.checks < MAX_CHECKS
            && (pinged_tick < self.tick || {
                let table = match self.table.lock() {
                    Ok(t) => t,
                    Err(_) => return,
                };
                table
                    .get(&found_id)
                    .is_some_and(|node| node.down_hints == 0)
            })
        {
            if let Ok(mut table) = self.table.lock()
                && let Some(node) = table.get_mut(&found_id)
            {
                node.down_hints = node.down_hints.saturating_add(1);
                node.pinged_tick = self.tick;
            }

            let params = RequestParams {
                to: Ipv4Peer {
                    host: found_host,
                    port: found_port,
                },
                token: None,
                internal: true,
                command: CMD_PING,
                target: None,
                value: None,
                timeout_ms: None,
                retries: None,
                ttl: None,
                force: false,
            };

            if let Some(tid) = self.io.create_request(params) {
                self.checks += 1;
                self.standalone_tids.insert(
                    tid,
                    StandaloneRequest::Check {
                        node_id: found_id,
                        last_seen_tick: seen_tick,
                    },
                );
            }
        }
    }

    fn forward_user_request(&mut self, req: crate::io::IncomingRequest) {
        let Ok(admission) = Arc::clone(&self.request_admission).try_acquire_owned() else {
            self.io.send_reply(&req, ERR_UNKNOWN_COMMAND, None);
            return;
        };
        let (reply_tx, reply_rx) = oneshot::channel::<UserReply>();

        let user_req = UserRequest {
            from: req.from.clone(),
            id: req.id,
            tid: req.tid,
            token: req.token,
            command: req.command,
            target: req.target,
            value: req.value.clone(),
            inbound_socket: Some(req.reply_ctx.socket.clone()),
            reply_tx: Some(reply_tx),
        };

        let mut maybe_req = Some(user_req);
        self.request_subscribers.retain(|tx| {
            if let Some(ur) = maybe_req.take() {
                match tx.send(ur) {
                    Ok(()) => true,
                    Err(e) => {
                        maybe_req = Some(e.0);
                        false
                    }
                }
            } else {
                !tx.is_closed()
            }
        });

        if maybe_req.is_some() {
            self.io.send_reply(&req, ERR_UNKNOWN_COMMAND, None);
        } else {
            let deferred_tx = self.deferred_reply_tx.clone();
            let from = req.from.clone();
            let reply_ctx = req.reply_ctx.clone();
            let tid = req.tid;
            let target = req.target;
            tokio::spawn(async move {
                let _admission = admission;
                let outcome = match reply_rx.await {
                    Ok((SUPPRESS_REPLY_SENTINEL, _, _, _, _, _)) => None,
                    Ok((
                        error,
                        value,
                        include_token,
                        include_closer_nodes,
                        to,
                        socket_override,
                    )) => Some((
                        error,
                        value,
                        include_token,
                        include_closer_nodes,
                        to.unwrap_or_else(|| from.clone()),
                        socket_override,
                    )),
                    Err(_) => Some((ERR_UNKNOWN_COMMAND, None, false, true, from.clone(), None)),
                };
                if let Some((
                    error,
                    value,
                    include_token,
                    include_closer_nodes,
                    to,
                    socket_override,
                )) = outcome
                {
                    let _ = deferred_tx
                        .send(DeferredReply {
                            to,
                            reply_ctx,
                            socket_override,
                            tid,
                            target,
                            error,
                            value,
                            include_token,
                            include_closer_nodes,
                        })
                        .await;
                }
            });
        }
    }

    fn handle_standalone_response(
        &mut self,
        standalone: StandaloneRequest,
        resp: ResponseData,
        reflexive_addr: Ipv4Peer,
    ) {
        match standalone {
            StandaloneRequest::Ping(reply_tx) => {
                let to = if reflexive_addr.port != 0 && !reflexive_addr.host.is_empty() {
                    Some(reflexive_addr)
                } else {
                    None
                };
                let _ = reply_tx.send(Ok(PingResponse {
                    from: resp.from,
                    id: resp.id,
                    rtt: resp.rtt,
                    to,
                    closer_nodes: resp.closer_nodes,
                }));
            }
            StandaloneRequest::UserRequest(reply_tx) => {
                let _ = reply_tx.send(Ok(resp));
            }
            StandaloneRequest::Reping {
                new_node,
                old_node_id,
                last_seen_tick,
            } => {
                self.repinging = self.repinging.saturating_sub(1);
                let stale = {
                    let table = self.table.lock().ok();
                    table
                        .and_then(|t| t.get(&old_node_id).map(|n| n.seen_tick <= last_seen_tick))
                        .unwrap_or(true)
                };
                if stale && let Ok(mut table) = self.table.lock() {
                    table.remove(&old_node_id);
                    table.add(new_node);
                }
            }
            StandaloneRequest::Check {
                node_id,
                last_seen_tick,
            } => {
                self.checks = self.checks.saturating_sub(1);
                let stale = {
                    let table = self.table.lock().ok();
                    table
                        .and_then(|t| t.get(&node_id).map(|n| n.seen_tick <= last_seen_tick))
                        .unwrap_or(false)
                };
                if stale && let Ok(mut table) = self.table.lock() {
                    table.remove(&node_id);
                }
            }
            StandaloneRequest::AdaptiveProbe { generation } => {
                let observation =
                    (resp.error == 0 && resp.to.port != 0 && !resp.to.host.is_empty())
                        .then_some(resp.to);
                self.finish_adaptive_probe_request(generation, observation);
            }
        }
    }

    fn handle_timeout(&mut self, evt: TimeoutEvent) {
        if let Some((query_id, is_commit)) = self.tid_to_query.remove(&evt.tid) {
            if !is_commit
                && self.slow_query_tids.remove(&evt.tid)
                && let Some(query) = self.active_queries.get_mut(&query_id)
            {
                query.on_slow_done();
            }
            if is_commit {
                let finished = self
                    .active_queries
                    .get_mut(&query_id)
                    .map(|q| q.on_commit_done(false))
                    .unwrap_or(true);
                if finished {
                    self.active_queries.remove(&query_id);
                    self.on_query_removed(query_id);
                }
            } else {
                // dht-rpc phase-1 query requests carry an identified peer and
                // `_ontimeout` evicts that peer from the routing table. Commit
                // requests use the public request path (`id: null`) and must
                // not trigger this eviction.
                if let Ok(timed_out_id) = try_peer_id(&evt.to.host, evt.to.port)
                    && let Ok(mut table) = self.table.lock()
                {
                    table.remove(&timed_out_id);
                }
                if self.bootstrap_query_id == Some(query_id) {
                    let key = (evt.to.host.clone(), evt.to.port);
                    if let Some(fallback) = self.bootstrap_fallbacks.remove(&key)
                        && let Some(query) = self.active_queries.get_mut(&query_id)
                    {
                        query.add_nodes(std::slice::from_ref(&fallback));
                    }
                }
                let reqs = self
                    .active_queries
                    .get_mut(&query_id)
                    .map(|q| q.on_timeout(&evt.to))
                    .unwrap_or_default();
                self.dispatch_query_requests(query_id, reqs);
                if self
                    .active_queries
                    .get(&query_id)
                    .map(|q| q.is_finished())
                    .unwrap_or(false)
                {
                    self.active_queries.remove(&query_id);
                    self.on_query_removed(query_id);
                }
            }
        } else if let Some(standalone) = self.standalone_tids.remove(&evt.tid) {
            self.handle_standalone_timeout(standalone);
        }
    }

    fn handle_request_cycle(&mut self, tid: u16) {
        let Some(&(query_id, is_commit)) = self.tid_to_query.get(&tid) else {
            return;
        };
        if is_commit || !self.slow_query_tids.insert(tid) {
            return;
        }
        let requests = self
            .active_queries
            .get_mut(&query_id)
            .map(Query::on_cycle)
            .unwrap_or_default();
        self.dispatch_query_requests(query_id, requests);
        if self
            .active_queries
            .get(&query_id)
            .is_some_and(Query::is_finished)
        {
            self.active_queries.remove(&query_id);
            self.on_query_removed(query_id);
        }
    }

    fn handle_standalone_timeout(&mut self, standalone: StandaloneRequest) {
        match standalone {
            StandaloneRequest::Ping(reply_tx) => {
                let _ = reply_tx.send(Err(DhtError::RequestFailed("timeout".into())));
            }
            StandaloneRequest::UserRequest(reply_tx) => {
                let _ = reply_tx.send(Err(DhtError::RequestFailed("timeout".into())));
            }
            StandaloneRequest::Reping {
                new_node,
                old_node_id,
                ..
            } => {
                self.repinging = self.repinging.saturating_sub(1);
                if let Ok(mut table) = self.table.lock() {
                    table.remove(&old_node_id);
                    table.add(new_node);
                }
            }
            StandaloneRequest::Check { node_id, .. } => {
                self.checks = self.checks.saturating_sub(1);
                if let Ok(mut table) = self.table.lock() {
                    table.remove(&node_id);
                }
            }
            StandaloneRequest::AdaptiveProbe { generation } => {
                self.finish_adaptive_probe_request(generation, None);
            }
        }
    }

    fn current_nat_address(&self) -> Option<Ipv4Peer> {
        self.nat
            .addresses
            .as_ref()
            .and_then(|addresses| addresses.first().cloned())
            .filter(|address| address.port != 0 && !address.host.is_empty())
    }

    fn reset_adaptive_after_network_change(&mut self) {
        self.stable_ticks = MORE_STABLE_TICKS;
        self.last_stable_host = None;
        self.adaptive_probe = None;
        if self.adaptive && !self.io.ephemeral {
            self.io.ephemeral = true;
        }
    }

    fn start_adaptive_probe(&mut self, only_firewall: bool) {
        if self.adaptive_probe.is_some() || !self.io.ephemeral {
            return;
        }
        if only_firewall && !self.io.is_firewalled() {
            return;
        }

        let Some(current) = self.current_nat_address() else {
            if !only_firewall {
                self.last_stable_host = None;
                self.stable_ticks = MORE_STABLE_TICKS;
            }
            return;
        };

        if !only_firewall {
            self.last_stable_host = Some(current.host.clone());
            self.stable_ticks = MORE_STABLE_TICKS;
        }

        // Once the primary server socket is already known open, dht-rpc can
        // promote directly from the stable NAT sample without another probe.
        if !self.io.is_firewalled() {
            if !only_firewall && current.port == self.local_port {
                self.promote_persistent(current);
            }
            return;
        }

        let mut peers = {
            let table = match self.table.lock() {
                Ok(table) => table,
                Err(_) => return,
            };
            table
                .closest(table.id(), 5)
                .into_iter()
                .map(|node| Ipv4Peer {
                    host: node.host.clone(),
                    port: node.port,
                })
                .collect::<Vec<_>>()
        };

        if peers.len() < 5 {
            for bootstrap in &self.config.bootstrap {
                let Some((host, port)) = parse_bootstrap_str(bootstrap) else {
                    continue;
                };
                if peers
                    .iter()
                    .any(|peer| peer.host == host && peer.port == port)
                {
                    continue;
                }
                peers.push(Ipv4Peer { host, port });
                if peers.len() == 5 {
                    break;
                }
            }
        }

        if peers.is_empty() {
            return;
        }

        let generation = self.next_adaptive_probe_generation;
        self.next_adaptive_probe_generation = self.next_adaptive_probe_generation.wrapping_add(1);
        let total = peers.len();
        self.adaptive_probe = Some(AdaptiveProbeState {
            generation,
            only_firewall,
            pending: 0,
            total,
            responses: Vec::new(),
        });

        let value = self.local_port.to_le_bytes().to_vec();
        // Probe from the client socket, like dht-rpc. Sending from the
        // server socket would open its NAT mapping and mistake solicited
        // replies for proof that the server accepts unsolicited traffic.
        for peer in peers {
            let params = RequestParams {
                to: peer,
                token: None,
                internal: true,
                command: CMD_PING_NAT,
                target: None,
                value: Some(value.clone()),
                timeout_ms: None,
                retries: Some(0),
                ttl: None,
                force: false,
            };
            if let Some(tid) = self.io.create_request(params) {
                if let Some(probe) = self.adaptive_probe.as_mut() {
                    probe.pending += 1;
                }
                self.standalone_tids
                    .insert(tid, StandaloneRequest::AdaptiveProbe { generation });
            }
        }

        if self
            .adaptive_probe
            .as_ref()
            .is_some_and(|probe| probe.pending == 0)
        {
            self.adaptive_probe = None;
        }
    }

    fn finish_adaptive_probe_request(&mut self, generation: u64, observation: Option<Ipv4Peer>) {
        let Some(probe) = self.adaptive_probe.as_mut() else {
            return;
        };
        if probe.generation != generation {
            return;
        }
        if let Some(observation) = observation {
            probe.responses.push(observation);
        }
        probe.pending = probe.pending.saturating_sub(1);
        if probe.pending != 0 {
            return;
        }

        let Some(probe) = self.adaptive_probe.take() else {
            return;
        };
        let threshold = if probe.total >= 5 { 3 } else { 1 };
        let client_host = self.current_nat_address().map(|address| address.host);
        let mut counts: HashMap<(String, u16), usize> = HashMap::new();
        for response in probe.responses {
            *counts.entry((response.host, response.port)).or_default() += 1;
        }
        let candidate = counts
            .into_iter()
            .max_by_key(|(_, count)| *count)
            .filter(|(_, count)| *count >= threshold)
            .map(|((host, port), _)| Ipv4Peer { host, port })
            .filter(|candidate| candidate.port == self.local_port)
            .filter(|candidate| client_host.as_ref() == Some(&candidate.host));

        let Some(candidate) = candidate else {
            if !probe.only_firewall {
                self.last_stable_host = client_host;
                self.stable_ticks = MORE_STABLE_TICKS;
            }
            return;
        };

        self.config.firewalled = false;
        self.io.set_firewalled(false);
        self.nat.mark_open(Some(candidate.clone()));
        if !probe.only_firewall && self.adaptive && self.io.ephemeral {
            self.promote_persistent(candidate);
        }
    }

    fn promote_persistent(&mut self, address: Ipv4Peer) {
        if !self.io.ephemeral {
            return;
        }
        let Ok(new_id) = try_peer_id(&address.host, address.port) else {
            return;
        };
        self.io.ephemeral = false;
        if let Ok(mut table) = self.table.lock() {
            table.rebuild_with_id(new_id);
        }
        self.last_stable_host = Some(address.host);
        self.stable_ticks = MORE_STABLE_TICKS;
        if self.bootstrapped {
            self.run_refresh();
        }
    }

    fn handle_tick(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_tick_time).as_millis() as u64;

        if elapsed > SLEEPING_INTERVAL_MS {
            self.tick = tick_after_wakeup(self.tick);
            self.refresh_ticks = 1;
            self.reset_adaptive_after_network_change();
        } else {
            self.tick = self.tick.saturating_add(1);
        }

        self.last_tick_time = now;
        self.down_hints_per_tick = 0;

        if !self.bootstrapped {
            return;
        }

        if self.adaptive && self.io.ephemeral {
            self.stable_ticks = self.stable_ticks.saturating_sub(1);
            if self.stable_ticks == 0 && self.adaptive_probe.is_none() {
                let current_host = self.current_nat_address().map(|address| address.host);
                if self.last_stable_host.is_some() && self.last_stable_host == current_host {
                    self.stable_ticks = MORE_STABLE_TICKS;
                } else {
                    self.start_adaptive_probe(false);
                    if self.stable_ticks == 0 {
                        self.stable_ticks = MORE_STABLE_TICKS;
                    }
                }
            }
        }

        if (self.tick & 7) == 0 {
            self.ping_some();
        }

        self.refresh_ticks = self.refresh_ticks.saturating_sub(1);
        if self.refresh_ticks == 0 {
            self.refresh_ticks = REFRESH_TICKS;
            self.run_refresh();
        }
    }

    fn ping_some(&mut self) {
        let base_cnt = if self.io.inflight_len() > 2 {
            3usize
        } else {
            5
        };

        let nodes: Vec<(NodeId, String, u16, u64)> = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            if table.is_empty() {
                drop(table);
                self.run_refresh();
                return;
            }
            let all = table.closest(table.id(), table.len().min(50));
            let cnt = all
                .iter()
                .min_by_key(|n| n.seen_tick)
                .map(|oldest| maintenance_ping_limit(base_cnt, self.tick, oldest.pinged_tick))
                .unwrap_or(base_cnt);
            let mut v: Vec<_> = all
                .iter()
                .filter(|n| n.pinged_tick < self.tick)
                .map(|n| (n.id, n.host.clone(), n.port, n.seen_tick))
                .collect();
            v.sort_by_key(|(_, _, _, seen)| *seen);
            v.truncate(cnt);
            v
        };

        for (node_id, host, port, last_seen) in nodes {
            if let Ok(mut table) = self.table.lock()
                && let Some(node) = table.get_mut(&node_id)
            {
                node.pinged_tick = self.tick;
            }
            let params = RequestParams {
                to: Ipv4Peer { host, port },
                token: None,
                internal: true,
                command: CMD_PING,
                target: None,
                value: None,
                timeout_ms: None,
                retries: None,
                ttl: None,
                force: false,
            };
            if let Some(tid) = self.io.create_request(params) {
                self.checks += 1;
                self.standalone_tids.insert(
                    tid,
                    StandaloneRequest::Check {
                        node_id,
                        last_seen_tick: last_seen,
                    },
                );
            }
        }
    }

    fn run_refresh(&mut self) {
        self.refresh_ticks = REFRESH_TICKS;

        let target = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            table.random().map(|n| n.id).unwrap_or_else(|| *table.id())
        };

        let own_id = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            *table.id()
        };

        let (result_tx, result_rx) = oneshot::channel::<QueryResult>();
        let query_id = self.next_query_id;
        self.next_query_id += 1;

        let concurrency = (self.config.concurrency / 8).max(2);

        let mut q = Query::new(
            target,
            true,
            CMD_FIND_NODE,
            None,
            concurrency,
            false,
            result_tx,
            Arc::clone(&self.table),
            own_id,
        );
        self.query_total = self.query_total.saturating_add(1);
        q.add_from_table();
        let bootstrap_nodes = self
            .config
            .bootstrap
            .iter()
            .filter_map(|node| parse_bootstrap_str(node))
            .collect::<Vec<_>>();
        q.add_bootstrap_nodes(&bootstrap_nodes);

        let reqs = q.poll_requests();
        if !q.is_finished() {
            self.active_queries.insert(query_id, q);
            self.dispatch_query_requests(query_id, reqs);
        }

        tokio::spawn(async move {
            let _ = result_rx.await;
        });
    }

    async fn handle_command(&mut self, cmd: DhtCommand) -> bool {
        match cmd {
            DhtCommand::Bootstrapped { reply_tx } => {
                if self.bootstrapped {
                    let _ = reply_tx.send(Ok(()));
                } else {
                    self.bootstrap_waiters.push(reply_tx);
                }
            }

            DhtCommand::Ping {
                host,
                port,
                options,
                reply_tx,
            } => {
                if self.suspended {
                    let _ = reply_tx.send(Err(DhtError::Suspended));
                    return false;
                }
                let params = RequestParams {
                    to: Ipv4Peer { host, port },
                    token: None,
                    internal: true,
                    command: CMD_PING,
                    target: None,
                    value: (options.size > 0).then(|| vec![0; options.size]),
                    timeout_ms: None,
                    retries: (!options.retry).then_some(0),
                    ttl: options.ttl,
                    force: false,
                };
                if let Some(tid) = self.io.create_request(params) {
                    self.standalone_tids
                        .insert(tid, StandaloneRequest::Ping(reply_tx));
                } else {
                    let _ = reply_tx.send(Err(DhtError::Destroyed));
                }
            }

            DhtCommand::DelayedPing {
                host,
                port,
                delay,
                options,
                reply_tx,
            } => {
                if self.suspended {
                    let _ = reply_tx.send(Err(DhtError::Suspended));
                    return false;
                }
                if delay > self.config.max_ping_delay {
                    let _ = reply_tx.send(Err(DhtError::RequestFailed(format!(
                        "delay exceeds max delay: {}ms",
                        self.config.max_ping_delay.as_millis()
                    ))));
                    return false;
                }
                let delay_ms = match u32::try_from(delay.as_millis()) {
                    Ok(delay_ms) => delay_ms,
                    Err(_) => {
                        let _ = reply_tx.send(Err(DhtError::RequestFailed(
                            "delay exceeds uint32 wire range".into(),
                        )));
                        return false;
                    }
                };
                let params = RequestParams {
                    to: Ipv4Peer { host, port },
                    token: None,
                    internal: true,
                    command: CMD_DELAYED_PING,
                    target: None,
                    value: Some(delay_ms.to_le_bytes().to_vec()),
                    timeout_ms: Some(
                        u64::from(delay_ms).saturating_add(DELAYED_PING_NETWORK_OVERHEAD_MS),
                    ),
                    retries: (!options.retry).then_some(0),
                    ttl: options.ttl,
                    force: false,
                };
                if let Some(tid) = self.io.create_request(params) {
                    self.standalone_tids
                        .insert(tid, StandaloneRequest::UserRequest(reply_tx));
                } else {
                    let _ = reply_tx.send(Err(DhtError::Destroyed));
                }
            }

            DhtCommand::FindNode { target, reply_tx } => {
                if self.suspended {
                    let _ = reply_tx.send(Err(DhtError::Suspended));
                    return false;
                }
                self.start_query(
                    target,
                    true,
                    CMD_FIND_NODE,
                    None,
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    false,
                    false,
                    None,
                    reply_tx,
                );
            }

            DhtCommand::Query { params, reply_tx } => {
                if self.suspended {
                    let _ = reply_tx.send(Err(DhtError::Suspended));
                    return false;
                }
                self.start_query(
                    params.target,
                    false,
                    params.command,
                    params.value,
                    params.commit,
                    params.concurrency,
                    params.nodes,
                    params.replies,
                    params.only_closest_nodes,
                    params.force,
                    params.retries,
                    reply_tx,
                );
            }

            DhtCommand::Request {
                params,
                host,
                port,
                socket,
                reply_tx,
            } => {
                if self.suspended {
                    let _ = reply_tx.send(Err(DhtError::Suspended));
                    return false;
                }
                let rparams = RequestParams {
                    to: Ipv4Peer { host, port },
                    token: params.token,
                    internal: false,
                    command: params.command,
                    target: params.target,
                    value: params.value,
                    timeout_ms: params.timeout_ms,
                    retries: params.retries,
                    ttl: params.ttl,
                    force: false,
                };
                let tid = match socket.as_ref() {
                    Some(socket) => self.io.send_request_via_socket(rparams, socket),
                    None => self.io.create_request(rparams),
                };
                if let Some(tid) = tid {
                    self.standalone_tids
                        .insert(tid, StandaloneRequest::UserRequest(reply_tx));
                } else {
                    let _ = reply_tx.send(Err(DhtError::Destroyed));
                }
            }

            DhtCommand::Relay {
                command,
                target,
                value,
                to,
                preserve_tid,
                socket,
            } => {
                if self.suspended {
                    return false;
                }
                self.io.relay_with_socket(
                    command,
                    target,
                    value,
                    &to,
                    preserve_tid,
                    socket.as_ref(),
                );
            }

            DhtCommand::SendReplyTo {
                tid,
                target,
                to,
                value,
                include_token,
                include_closer_nodes,
                socket,
            } => {
                if self.suspended {
                    return false;
                }
                self.io.reply_to_with_metadata_on_socket(
                    tid,
                    target,
                    &to,
                    value,
                    include_token,
                    include_closer_nodes,
                    socket.as_ref(),
                );
            }

            DhtCommand::SubscribeRequests { reply_tx } => {
                let (tx, rx) = mpsc::unbounded_channel();
                self.request_subscribers.push(tx);
                let _ = reply_tx.send(rx);
            }

            DhtCommand::TableSize { reply_tx } => {
                let size = self.table.lock().map(|t| t.len()).unwrap_or(0);
                let _ = reply_tx.send(size);
            }

            DhtCommand::Stats { reply_tx } => {
                let _ = reply_tx.send(DhtRpcStats {
                    queries: DhtQueryStats {
                        active: self.active_queries.len() as u64,
                        total: self.query_total,
                    },
                    requests: self.io.stats.clone(),
                });
            }

            DhtCommand::Suspend { reply_tx } => {
                if self.suspended {
                    let _ = reply_tx.send(Ok(()));
                    return false;
                }

                let result = self.io.suspend().await.map_err(DhtError::from);
                // A factory failure leaves both old originals in service. A close
                // error after swapping the pair still commits actor retirement.
                if !self.io.is_suspended() {
                    let _ = reply_tx.send(result);
                    return false;
                }
                self.suspended = true;
                self.bootstrap_query_id = None;
                self.active_queries.clear();
                self.tid_to_query.clear();
                self.slow_query_tids.clear();
                for (_, request) in self.standalone_tids.drain() {
                    match request {
                        StandaloneRequest::Ping(tx) => {
                            let _ = tx.send(Err(DhtError::Suspended));
                        }
                        StandaloneRequest::UserRequest(tx) => {
                            let _ = tx.send(Err(DhtError::Suspended));
                        }
                        StandaloneRequest::Reping { .. }
                        | StandaloneRequest::Check { .. }
                        | StandaloneRequest::AdaptiveProbe { .. } => {}
                    }
                }
                self.adaptive_probe = None;
                let _ = reply_tx.send(result);
            }

            DhtCommand::Resume { reply_tx } => {
                if !self.suspended {
                    let _ = reply_tx.send(Ok(()));
                    return false;
                }
                let result = self.io.resume().await.map_err(DhtError::from);
                if result.is_ok() {
                    self.local_port = self
                        .io
                        .server_local_addr()
                        .await
                        .map(|addr| addr.port())
                        .unwrap_or(self.local_port);
                    self.suspended = false;
                    self.tick = tick_after_wakeup(self.tick);
                    self.refresh_ticks = 0;
                    self.last_tick_time = Instant::now();
                    self.reset_adaptive_after_network_change();
                    if !self.bootstrapped {
                        let own_id = { self.table.lock().ok().map(|table| *table.id()) };
                        if let Some(own_id) = own_id {
                            self.start_bootstrap(own_id);
                        }
                    }
                }
                let _ = reply_tx.send(result);
            }

            DhtCommand::NetworkChanged { reply_tx } => {
                // dht-rpc treats an interface change as an event, not a second
                // bootstrap. Preserve the live routing table and let HyperDHT
                // server/discovery refreshes reuse it on the new network.
                // Starting another bootstrap here can race those refreshes and
                // transiently replace a usable route set with an empty result.
                self.addr_samples.clear();
                self.nat = Nat::new(self.config.firewalled);
                self.refresh_ticks = 0;
                self.tick = tick_after_wakeup(self.tick);
                self.last_tick_time = Instant::now();
                self.reset_adaptive_after_network_change();
                let _ = reply_tx.send(Ok(()));
            }

            DhtCommand::Destroy { reply_tx } => {
                self.io.revoke_listener();
                self.destroyed = true;
                let _ = reply_tx.send(Ok(()));
                return true;
            }

            DhtCommand::LocalPort { reply_tx } => {
                let _ = reply_tx.send(Ok(self.local_port));
            }

            DhtCommand::TableId { reply_tx } => {
                let id = if self.io.ephemeral {
                    None
                } else {
                    self.table.lock().ok().map(|t| *t.id())
                };
                let _ = reply_tx.send(id);
            }

            DhtCommand::ServerSocket { reply_tx } => {
                let socket = Some(self.io.primary_socket());
                let _ = reply_tx.send(socket);
            }

            DhtCommand::ListenSocket { reply_tx } => {
                let _ = reply_tx.send((self.io.server_socket(), self.io.listener_lease()));
            }

            DhtCommand::RemoteAddress { reply_tx } => {
                // dht-rpc remoteAddress() is deliberately stricter than the
                // NAT sampler's best reflexive observation. It is exposed
                // only after the server socket has been proven reachable and
                // only while its bound port matches the observed external
                // port. A firewalled/port-remapped node returns null.
                let observed = self.nat.addresses.as_ref().and_then(|addrs| addrs.first());
                let addr =
                    public_remote_address(self.io.is_firewalled(), self.local_port, observed);
                let firewall = self.nat.firewall;
                let _ = reply_tx.send((addr, firewall));
            }
            DhtCommand::PingViaSocket {
                target,
                socket,
                reply_tx,
            } => {
                let params = RequestParams {
                    to: target,
                    token: None,
                    internal: true,
                    command: CMD_PING,
                    target: None,
                    value: None,
                    timeout_ms: None,
                    retries: None,
                    ttl: None,
                    force: false,
                };
                if let Some(tid) = self.io.send_request_via_socket(params, &socket) {
                    self.standalone_tids
                        .insert(tid, StandaloneRequest::Ping(reply_tx));
                } else {
                    let _ = reply_tx.send(Err(DhtError::Destroyed));
                }
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn start_query(
        &mut self,
        target: NodeId,
        internal: bool,
        command: u64,
        value: Option<Vec<u8>>,
        commit: bool,
        concurrency: Option<usize>,
        nodes: Vec<Ipv4Peer>,
        closest_replies: Vec<QueryReply>,
        only_closest_nodes: bool,
        force: bool,
        retries: Option<u32>,
        reply_tx: oneshot::Sender<Result<QueryResult, DhtError>>,
    ) {
        let own_id = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => {
                    let _ = reply_tx.send(Err(DhtError::ChannelClosed));
                    return;
                }
            };
            *table.id()
        };

        // dht-rpc treats `0` as unset because JavaScript's `||` falls back to
        // the configured concurrency. Taking zero literally leaves a query
        // with pending nodes but no possible request slots, so it never
        // finishes.
        let concurrency = concurrency
            .filter(|&value| value != 0)
            .unwrap_or(self.config.concurrency);
        let (result_tx, result_rx) = oneshot::channel::<QueryResult>();
        let query_id = self.next_query_id;
        self.next_query_id += 1;

        let mut q = Query::new(
            target,
            internal,
            command,
            value,
            concurrency,
            commit,
            result_tx,
            Arc::clone(&self.table),
            own_id,
        );
        self.query_total = self.query_total.saturating_add(1);

        q.set_force(force);
        q.set_filter_node(self.config.filter_node);
        if let Some(retries) = retries {
            q.set_retries(retries);
        }
        if !nodes.is_empty() {
            let seeds = nodes
                .iter()
                .map(|node| (node.host.clone(), node.port))
                .collect::<Vec<_>>();
            q.add_seed_nodes(&seeds);
        } else if !closest_replies.is_empty() {
            q.add_replies(&closest_replies);
        }
        q.set_only_closest_nodes(only_closest_nodes);
        if !only_closest_nodes {
            // Query::_open in dht-rpc always supplements explicit seeds with
            // the live routing table and, if fewer than k candidates remain,
            // configured bootstrap nodes. This is also the recovery path when
            // a long outage has drained the routing table completely.
            q.add_from_table();
            let bootstrap_nodes = self
                .config
                .bootstrap
                .iter()
                .filter_map(|node| parse_bootstrap_str(node))
                .collect::<Vec<_>>();
            q.add_bootstrap_nodes(&bootstrap_nodes);
        }

        let reqs = q.poll_requests();
        if !q.is_finished() {
            self.active_queries.insert(query_id, q);
            self.dispatch_query_requests(query_id, reqs);
        }

        tokio::spawn(async move {
            match result_rx.await {
                Ok(result) => {
                    if commit && !result.commit_ok {
                        let _ = reply_tx.send(Err(DhtError::RequestFailed(
                            "commit failed: no closest node accepted the update".into(),
                        )));
                    } else {
                        let _ = reply_tx.send(Ok(result));
                    }
                }
                Err(_) => {
                    let _ = reply_tx.send(Err(DhtError::ChannelClosed));
                }
            }
        });
    }

    fn dispatch_query_requests(&mut self, query_id: u64, requests: Vec<QueryRequest>) {
        let mut requests = std::collections::VecDeque::from(requests);
        while let Some(req) = requests.pop_front() {
            match req {
                QueryRequest::Query(params) => {
                    let to = params.to.clone();
                    if let Some(tid) = self.io.create_request(params) {
                        self.tid_to_query.insert(tid, (query_id, false));
                    } else if let Some(query) = self.active_queries.get_mut(&query_id) {
                        requests.extend(query.on_timeout(&to));
                    }
                }
                QueryRequest::Commit(params) => {
                    if let Some(tid) = self.io.create_request(params) {
                        self.tid_to_query.insert(tid, (query_id, true));
                    } else if let Some(query) = self.active_queries.get_mut(&query_id) {
                        query.on_commit_done(false);
                    }
                }
                QueryRequest::DownHint(params) => {
                    if self.config.send_down_hints
                        && (self.config.down_hints_rate_limit == u32::MAX
                            || self.down_hints_per_tick < self.config.down_hints_rate_limit)
                    {
                        self.down_hints_per_tick += 1;
                        let _ = self.io.create_request(params);
                    }
                }
            }

            if self
                .active_queries
                .get(&query_id)
                .is_some_and(Query::is_finished)
            {
                self.active_queries.remove(&query_id);
                self.on_query_removed(query_id);
                break;
            }
        }
    }

    fn add_node_from_network(&mut self, from: Ipv4Peer, from_id: Option<NodeId>) {
        let id = match from_id {
            Some(id) => id,
            None => return,
        };

        let own_id = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            *table.id()
        };

        if id == own_id {
            return;
        }

        {
            let mut table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            if let Some(node) = table.get_mut(&id) {
                node.seen_tick = self.tick;
                node.pinged_tick = self.tick;
                return;
            }
        }

        let new_node = Node {
            id,
            host: from.host,
            port: from.port,
            token: None,
            added_tick: self.tick,
            seen_tick: self.tick,
            pinged_tick: self.tick,
            down_hints: 0,
        };

        let added = {
            let mut table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            table.add(new_node.clone())
        };

        if !added {
            self.handle_bucket_full(new_node);
        }
    }

    fn handle_bucket_full(&mut self, new_node: Node) {
        if !self.bootstrapped || self.repinging >= MAX_REPINGING {
            return;
        }

        let events: Vec<TableEvent> = {
            let mut table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            table.drain_events()
        };

        for evt in events {
            let TableEvent::BucketFull {
                new_node: evt_new_node,
                bucket_index: _,
            } = evt;
            {
                let oldest = {
                    let table = match self.table.lock() {
                        Ok(t) => t,
                        Err(_) => return,
                    };
                    let close = table.closest(&evt_new_node.id, 20);
                    close
                        .iter()
                        .filter(|n| n.pinged_tick < self.tick)
                        .min_by(|a, b| {
                            a.pinged_tick
                                .cmp(&b.pinged_tick)
                                .then(a.added_tick.cmp(&b.added_tick))
                        })
                        .map(|n| {
                            (
                                n.id,
                                n.host.clone(),
                                n.port,
                                n.seen_tick,
                                n.pinged_tick,
                                n.added_tick,
                            )
                        })
                };

                if let Some((old_id, old_host, old_port, last_seen, last_pinged, added)) = oldest {
                    if self.tick.saturating_sub(last_pinged) < RECENT_NODE
                        && self.tick.saturating_sub(added) > OLD_NODE
                    {
                        return;
                    }

                    if let Ok(mut table) = self.table.lock()
                        && let Some(node) = table.get_mut(&old_id)
                    {
                        node.pinged_tick = self.tick;
                    }

                    let params = RequestParams {
                        to: Ipv4Peer {
                            host: old_host,
                            port: old_port,
                        },
                        token: None,
                        internal: true,
                        command: CMD_PING,
                        target: None,
                        value: None,
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                        force: false,
                    };
                    if let Some(tid) = self.io.create_request(params) {
                        self.repinging += 1;
                        self.standalone_tids.insert(
                            tid,
                            StandaloneRequest::Reping {
                                new_node: evt_new_node,
                                old_node_id: old_id,
                                last_seen_tick: last_seen,
                            },
                        );
                    }
                }
            }
        }

        let _ = new_node;
    }

    fn on_query_removed(&mut self, query_id: u64) {
        let tids: Vec<u16> = self
            .tid_to_query
            .iter()
            .filter_map(|(tid, (owner, _))| (*owner == query_id).then_some(*tid))
            .collect();
        for tid in tids {
            self.tid_to_query.remove(&tid);
            self.slow_query_tids.remove(&tid);
            self.io.cancel_request(tid);
        }

        if self.bootstrap_query_id == Some(query_id) {
            self.bootstrap_query_id = None;
            self.mark_bootstrapped();
        }
    }

    fn handle_deferred_reply(&mut self, reply: DeferredReply) {
        self.io.send_reply_deferred(
            &reply.to,
            reply.reply_ctx,
            reply.tid,
            reply.target,
            reply.error,
            reply.value.as_deref(),
            reply.include_token,
            reply.include_closer_nodes,
            reply.socket_override.as_ref(),
        );
    }

    fn mark_bootstrapped(&mut self) {
        if self.bootstrapped {
            return;
        }

        if self.needs_id_update {
            if let Some(addr) = self.determine_address_from_samples()
                && let Ok(new_id) = try_peer_id(&addr.host, addr.port)
            {
                if let Ok(mut table) = self.table.lock() {
                    table.rebuild_with_id(new_id);
                }
                tracing::debug!(host = %addr.host, port = addr.port, "updated node ID from NAT samples");
            }
            self.needs_id_update = false;
        }

        self.bootstrapped = true;
        tracing::info!(
            target: "peeroxide::_events::dht::bootstrapped",
            "DHT node bootstrapped"
        );
        for tx in self.bootstrap_waiters.drain(..) {
            let _ = tx.send(Ok(()));
        }
        if self.config.quick_firewall && self.io.ephemeral && self.io.is_firewalled() {
            self.quick_firewall_done = true;
            self.start_adaptive_probe(true);
        }
    }

    fn record_address_sample(&mut self, sample: Ipv4Peer) {
        if self.addr_samples.len() >= MAX_ADDRESS_SAMPLES {
            self.addr_samples.pop_front();
        }
        self.addr_samples.push_back(sample);
    }

    fn determine_address_from_samples(&self) -> Option<Ipv4Peer> {
        if self.addr_samples.is_empty() {
            return None;
        }

        let mut counts: HashMap<String, usize> = HashMap::new();
        for sample in &self.addr_samples {
            let key = format!("{}:{}", sample.host, sample.port);
            *counts.entry(key).or_default() += 1;
        }

        let best = counts.into_iter().max_by_key(|(_, count)| *count)?;
        let (host_port, _) = best;
        let parts: Vec<&str> = host_port.rsplitn(2, ':').collect();
        if parts.len() == 2 {
            let port: u16 = parts[0].parse().ok()?;
            let host = parts[1].to_string();
            Some(Ipv4Peer { host, port })
        } else {
            None
        }
    }
}

fn tick_after_wakeup(tick: u64) -> u64 {
    // dht-rpc `_onwakeup()` first makes all existing nodes old, then aligns
    // the tick to low bits `110`. That makes the normal `(tick & 7) === 0`
    // maintenance ping happen two ticks later while the refresh counter is
    // still forced to run immediately on the wakeup tick.
    let aged = tick.saturating_add(2 * OLD_NODE);
    (aged & !7).saturating_add(6)
}

fn maintenance_ping_limit(base: usize, tick: u64, oldest_pinged: u64) -> usize {
    if tick.saturating_sub(oldest_pinged) < RECENT_NODE {
        2
    } else {
        base
    }
}

// ── Spawn ─────────────────────────────────────────────────────────────────────

/// Spawns a DHT node and returns its join handle and public handle.
pub async fn spawn(
    runtime: &UdxRuntime,
    mut config: DhtConfig,
) -> Result<(tokio::task::JoinHandle<Result<(), DhtError>>, DhtHandle), DhtError> {
    // Mirrors `opts.concurrency || 10` in dht-rpc. A configured zero must not
    // become a permanent zero-slot scheduler.
    if config.concurrency == 0 {
        config.concurrency = DhtConfig::default().concurrency;
    }
    if config.max_ping_delay.is_zero() {
        config.max_ping_delay = DhtConfig::default().max_ping_delay;
    }
    for peer in &config.nodes {
        if config.filter_node.is_some_and(|filter| !filter(peer)) {
            continue;
        }
        try_peer_id(&peer.host, peer.port)
            .map_err(|_| DhtError::InvalidAddress(peer.host.clone()))?;
    }

    // Resolve before binding: failed protected DNS must not leave a partially
    // started DHT or fall back to an unmanaged system resolver.
    let (resolved_bootstrap, bootstrap_fallbacks) =
        resolve_bootstrap_nodes_with_fallbacks_on_runtime(&config.bootstrap, runtime)
            .await
            .map_err(|error| DhtError::Io(crate::io::IoError::Udx(error)))?;
    config.bootstrap = resolved_bootstrap;

    let table_id: NodeId = rand::random();
    let table = Arc::new(Mutex::new(RoutingTable::new(table_id)));
    let table_for_handle = Arc::clone(&table);

    // Adaptive dht-rpc nodes begin ephemeral and promote only after the
    // network has proved stable. Explicit `ephemeral: false` remains the
    // fixed persistent/bootstrap-node mode.
    let ephemeral = config.ephemeral.unwrap_or(true);
    let adaptive = config.ephemeral.is_none() && config.adaptive;
    let io_config = IoConfig {
        max_window: config.max_window,
        port: config.port,
        port_range: config.port_range,
        any_port: config.any_port,
        host: config.host.clone(),
        firewalled: config.firewalled,
        ephemeral,
        adaptive_timeout: config.adaptive_timeout.clone(),
    };

    let io = Io::bind(runtime, Arc::clone(&table), io_config).await?;
    let local_port = io
        .server_local_addr()
        .await
        .map(|a| a.port())
        .unwrap_or(config.port);

    let is_wildcard = config.host == "0.0.0.0" || config.host == "::";
    let needs_id_update = !ephemeral && is_wildcard;

    if !ephemeral && !is_wildcard {
        let deterministic_id = try_peer_id(&config.host, local_port)
            .map_err(|_| DhtError::InvalidAddress(config.host.clone()))?;
        if let Ok(mut t) = table.lock() {
            t.rebuild_with_id(deterministic_id);
        }
    }

    if !config.nodes.is_empty() {
        let own_id = table.lock().ok().map(|table| *table.id());
        if let Some(own_id) = own_id {
            for peer in &config.nodes {
                if config.filter_node.is_some_and(|filter| !filter(peer)) {
                    continue;
                }
                let id = try_peer_id(&peer.host, peer.port)
                    .map_err(|_| DhtError::InvalidAddress(peer.host.clone()))?;
                if id == own_id {
                    continue;
                }
                if let Ok(mut table) = table.lock() {
                    table.add(Node {
                        id,
                        host: peer.host.clone(),
                        port: peer.port,
                        token: None,
                        added_tick: 0,
                        seen_tick: 0,
                        pinged_tick: 0,
                        down_hints: 0,
                    });
                }
            }
        }
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (inbound_reply_tx, inbound_reply_rx) = mpsc::channel(MAX_FORWARDED_REPLY_DATAGRAMS);
    let (deferred_reply_tx, deferred_reply_rx) = mpsc::channel(MAX_DEFERRED_REPLIES);

    let firewalled = config.firewalled;
    let max_ping_delay = config.max_ping_delay;

    let node = DhtNode {
        io,
        table,
        config,
        local_port,
        tick: 0,
        refresh_ticks: REFRESH_TICKS,
        repinging: 0,
        checks: 0,
        bootstrapped: false,
        bootstrap_waiters: Vec::new(),
        active_queries: HashMap::new(),
        query_total: 0,
        tid_to_query: HashMap::new(),
        slow_query_tids: HashSet::new(),
        standalone_tids: HashMap::new(),
        next_query_id: 0,
        cmd_rx,
        inbound_reply_rx,
        request_subscribers: Vec::new(),
        request_admission: Arc::new(Semaphore::new(MAX_INFLIGHT_USER_REQUESTS)),
        delayed_ping_admission: Arc::new(Semaphore::new(MAX_INFLIGHT_DELAYED_PINGS)),
        destroyed: false,
        suspended: false,
        last_tick_time: Instant::now(),
        down_hints_per_tick: 0,
        bootstrap_query_id: None,
        bootstrap_fallbacks,
        deferred_reply_tx,
        deferred_reply_rx,
        needs_id_update,
        addr_samples: std::collections::VecDeque::new(),
        nat: Nat::new(firewalled),
        adaptive,
        stable_ticks: if adaptive { STABLE_TICKS } else { 0 },
        last_stable_host: None,
        quick_firewall_done: false,
        adaptive_probe: None,
        next_adaptive_probe_generation: 0,
    };

    #[cfg(windows)]
    let originals = node.io.watch_originals();
    let wire = node.io.wire_counters();
    let handle = tokio::spawn(node.run());
    let dht_handle = DhtHandle {
        #[cfg(windows)]
        originals,
        cmd_tx,
        inbound_reply_tx,
        wire,
        table: Arc::clone(&table_for_handle),
        max_ping_delay,
    };

    Ok((handle, dht_handle))
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "handshake_completion_tests.rs"]
mod handshake_completion_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_rejects_invalid_explicit_node_address() {
        let runtime = UdxRuntime::new().expect("runtime");
        let result = spawn(
            &runtime,
            DhtConfig {
                host: "127.0.0.1".into(),
                bootstrap: Vec::new(),
                nodes: vec![Ipv4Peer {
                    host: "not-an-ip".into(),
                    port: 49737,
                }],
                ..DhtConfig::default()
            },
        )
        .await;
        let Err(error) = result else {
            panic!("invalid explicit node must be rejected");
        };
        assert!(matches!(error, DhtError::InvalidAddress(host) if host == "not-an-ip"));
    }

    #[tokio::test]
    async fn spawn_ignores_invalid_explicit_node_rejected_by_filter() {
        fn reject_all(_: &Ipv4Peer) -> bool {
            false
        }

        let runtime = UdxRuntime::new().expect("runtime");
        let result = spawn(
            &runtime,
            DhtConfig {
                host: "127.0.0.1".into(),
                bootstrap: Vec::new(),
                nodes: vec![Ipv4Peer {
                    host: "not-an-ip".into(),
                    port: 49737,
                }],
                filter_node: Some(reject_all),
                ..DhtConfig::default()
            },
        )
        .await;
        let Ok((task, handle)) = result else {
            panic!("filtered invalid node must not affect spawn");
        };
        handle.destroy().await.expect("destroy");
        task.await.expect("task join").expect("task result");
    }

    fn make_user_request(reply_tx: oneshot::Sender<UserReply>) -> UserRequest {
        UserRequest {
            from: Ipv4Peer {
                host: "127.0.0.1".to_string(),
                port: 1,
            },
            id: None,
            tid: 1,
            token: None,
            command: 0,
            target: Some([0x11; 32]),
            value: None,
            inbound_socket: None,
            reply_tx: Some(reply_tx),
        }
    }

    #[tokio::test]
    async fn user_request_reply_metadata_options_are_preserved() {
        let (tx, rx) = oneshot::channel();
        let mut req = make_user_request(tx);
        req.reply_without_metadata(Some(vec![1]));
        let (error, value, token, closer_nodes, to, socket) = rx.await.expect("reply");
        assert_eq!(error, 0);
        assert_eq!(value, Some(vec![1]));
        assert!(!token);
        assert!(!closer_nodes);
        assert!(to.is_none());
        assert!(socket.is_none());

        let (tx, rx) = oneshot::channel();
        let mut req = make_user_request(tx);
        req.reply_with_closer_nodes_only(None);
        let (error, value, token, closer_nodes, to, socket) = rx.await.expect("reply");
        assert_eq!(error, 0);
        assert!(value.is_none());
        assert!(!token);
        assert!(closer_nodes);
        assert!(to.is_none());
        assert!(socket.is_none());
    }

    #[tokio::test]
    async fn stats_match_dht_rpc_request_command_and_query_semantics() {
        let runtime = UdxRuntime::new().expect("runtime");
        let responder_config = DhtConfig {
            host: "127.0.0.1".into(),
            port: 0,
            bootstrap: Vec::new(),
            firewalled: false,
            ephemeral: Some(false),
            ..DhtConfig::default()
        };
        let (responder_task, responder) =
            spawn(&runtime, responder_config).await.expect("responder");
        let responder_port = responder.local_port().await.expect("responder port");

        let sender_config = DhtConfig {
            host: "127.0.0.1".into(),
            port: 0,
            bootstrap: Vec::new(),
            firewalled: false,
            ephemeral: Some(false),
            ..DhtConfig::default()
        };
        let (sender_task, sender) = spawn(&runtime, sender_config).await.expect("sender");

        sender
            .ping("127.0.0.1", responder_port)
            .await
            .expect("ping");
        let _ = sender
            .find_node([0x55; 32])
            .await
            .expect("empty find-node query");

        let sender_stats = sender.stats().await.expect("sender stats");
        assert_eq!(sender_stats.requests.total, 2);
        assert_eq!(sender_stats.requests.responses, 2);
        assert_eq!(sender_stats.requests.active, 0);
        assert_eq!(sender_stats.requests.commands[CMD_PING as usize].tx, 1);
        assert_eq!(sender_stats.requests.commands[CMD_PING as usize].rx, 0);
        assert_eq!(sender_stats.requests.commands[CMD_FIND_NODE as usize].tx, 1);
        // The initial bootstrap query is a real dht-rpc Query even with an
        // empty bootstrap set, so it contributes to the lifetime total.
        assert_eq!(sender_stats.queries.total, 2);
        assert_eq!(sender_stats.queries.active, 0);

        let responder_stats = responder.stats().await.expect("responder stats");
        assert_eq!(responder_stats.requests.commands[CMD_PING as usize].tx, 0);
        assert_eq!(responder_stats.requests.commands[CMD_PING as usize].rx, 1);
        assert_eq!(
            responder_stats.requests.commands[CMD_FIND_NODE as usize].rx,
            1
        );

        sender.destroy().await.expect("destroy sender");
        sender_task
            .await
            .expect("sender join")
            .expect("sender result");
        responder.destroy().await.expect("destroy responder");
        responder_task
            .await
            .expect("responder join")
            .expect("responder result");
    }

    #[tokio::test]
    async fn user_request_reply_options_match_node_defaults_and_overrides() {
        let (tx, rx) = oneshot::channel();
        let mut req = make_user_request(tx);
        req.reply(Some(vec![1, 2]));
        let (error, value, token, closer_nodes, to, socket) = rx.await.expect("reply");
        assert_eq!(error, 0);
        assert_eq!(value, Some(vec![1, 2]));
        assert!(token, "Node Request.reply defaults token=true");
        assert!(closer_nodes, "Node Request.reply defaults closerNodes=true");
        assert!(to.is_none(), "destination defaults to request.from");
        assert!(
            socket.is_none(),
            "socket defaults to inbound request socket"
        );

        let runtime = UdxRuntime::new().expect("runtime");
        let reply_socket = runtime.create_socket().await.expect("socket");
        let expected_socket = reply_socket.clone();
        let destination = Ipv4Peer {
            host: "10.0.0.2".to_string(),
            port: 4242,
        };

        let (tx, rx) = oneshot::channel();
        let mut req = make_user_request(tx);
        req.reply_with_options(
            None,
            ReplyOptions {
                to: Some(destination.clone()),
                socket: Some(reply_socket),
                token: Some(false),
                closer_nodes: Some(false),
            },
        );
        let (error, value, token, closer_nodes, to, socket) = rx.await.expect("reply");
        assert_eq!(error, 0);
        assert!(value.is_none());
        assert!(!token);
        assert!(!closer_nodes);
        assert_eq!(to, Some(destination));
        assert!(
            socket
                .as_ref()
                .is_some_and(|s| s.is_same_socket(&expected_socket)),
            "socket override must preserve the selected UDX socket"
        );
    }

    #[tokio::test]
    async fn user_request_error_options_match_node_defaults() {
        let (tx, rx) = oneshot::channel();
        let mut req = make_user_request(tx);
        req.error(17);
        let (error, value, token, closer_nodes, to, socket) = rx.await.expect("error reply");
        assert_eq!(error, 17);
        assert!(value.is_none());
        assert!(!token, "Node Request.error defaults token=false");
        assert!(closer_nodes, "Node Request.error defaults closerNodes=true");
        assert!(to.is_none());
        assert!(socket.is_none());
    }

    #[tokio::test]
    async fn user_request_release_suppresses_all_reply_metadata() {
        let (tx, rx) = oneshot::channel();
        let mut req = make_user_request(tx);
        req.release();
        let (error, value, token, closer_nodes, to, socket) = rx.await.expect("release sentinel");
        assert_eq!(error, SUPPRESS_REPLY_SENTINEL);
        assert!(value.is_none());
        assert!(!token);
        assert!(!closer_nodes);
        assert!(to.is_none());
        assert!(socket.is_none());
    }

    #[test]
    fn test_dht_config_defaults() {
        let cfg = DhtConfig::default();
        assert_eq!(cfg.port, 0);
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.concurrency, 10);
        assert_eq!(cfg.max_window, 80);
        assert!(cfg.firewalled);
        assert!(cfg.bootstrap.is_empty());
        assert!(cfg.ephemeral.is_none());
    }

    #[test]
    fn test_bootstrap_parse_simple() {
        let (host, port) = parse_bootstrap_str("127.0.0.1:10001").expect("parse");
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 10001);
    }

    #[test]
    fn test_bootstrap_parse_with_at() {
        let (host, port) =
            parse_bootstrap_str("10.0.0.1@bootstrap.example.com:24242").expect("should parse");
        assert_eq!(host, "10.0.0.1");
        assert_eq!(port, 24242);
    }

    #[test]
    fn test_bootstrap_parse_bad_no_colon() {
        assert!(parse_bootstrap_str("localhost").is_none());
    }

    #[test]
    fn test_bootstrap_parse_bad_port() {
        assert!(parse_bootstrap_str("localhost:notaport").is_none());
    }

    #[test]
    fn test_err_display() {
        let e = DhtError::Destroyed;
        assert!(e.to_string().contains("destroyed"));
    }

    #[test]
    fn test_down_hints_rate_limit_constant() {
        assert_eq!(DOWN_HINTS_RATE_LIMIT, 50);
    }

    #[test]
    fn test_tick_constants() {
        assert_eq!(REFRESH_TICKS, 60);
        assert_eq!(RECENT_NODE, 12);
        assert_eq!(OLD_NODE, 360);
    }

    #[test]
    fn wakeup_tick_matches_dht_rpc_two_tick_ping_alignment() {
        for low_bits in 0..8u64 {
            let before = 1_000u64 + low_bits;
            let after = tick_after_wakeup(before);
            assert_eq!(after & 7, 6, "low bits {low_bits}");
            assert!(after >= before + 2 * OLD_NODE - 1);
        }
    }

    #[test]
    fn maintenance_ping_limit_matches_dht_rpc_recent_node_rule() {
        assert_eq!(maintenance_ping_limit(5, 100, 99), 2);
        assert_eq!(maintenance_ping_limit(3, 100, 89), 2);
        assert_eq!(maintenance_ping_limit(5, 100, 88), 5);
        assert_eq!(maintenance_ping_limit(3, 100, 0), 3);
    }

    #[tokio::test]
    async fn ping_nat_replies_to_requested_alternate_port() {
        use std::net::UdpSocket;

        let runtime = UdxRuntime::new().expect("runtime");
        let (task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![],
                host: "127.0.0.1".into(),
                ..DhtConfig::default()
            },
        )
        .await
        .expect("spawn");
        let dht_port = handle.local_port().await.expect("local port");

        let source = UdpSocket::bind("127.0.0.1:0").expect("source");
        let alternate = UdpSocket::bind("127.0.0.1:0").expect("alternate");
        alternate
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let alternate_port = alternate.local_addr().expect("alternate addr").port();

        let request = crate::messages::Request {
            tid: 42,
            to: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: dht_port,
            },
            id: None,
            token: None,
            internal: true,
            command: CMD_PING_NAT,
            target: None,
            value: Some(alternate_port.to_le_bytes().to_vec()),
        };
        let packet = crate::messages::encode_request_to_bytes(&request).expect("encode");
        source
            .send_to(&packet, ("127.0.0.1", dht_port))
            .expect("send");

        let received = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 2048];
            alternate
                .recv_from(&mut buf)
                .map(|(n, _)| buf[..n].to_vec())
        })
        .await
        .expect("join")
        .expect("alternate-port reply");
        let crate::messages::Message::Response(response) =
            crate::messages::decode_message(&received).expect("decode response")
        else {
            panic!("expected response");
        };
        assert_eq!(response.tid, 42);
        assert_eq!(response.to.port, alternate_port);
        assert!(
            response.token.is_none(),
            "PING_NAT replies must not carry tokens"
        );
        assert!(response.closer_nodes.is_empty());

        handle.destroy().await.expect("destroy");
        task.await.expect("task join").expect("task result");
    }

    #[tokio::test]
    async fn inbound_requests_on_primary_socket_update_nat_samples() {
        use std::net::UdpSocket;

        let runtime = UdxRuntime::new().expect("runtime");
        let (task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![],
                host: "127.0.0.1".into(),
                ..DhtConfig::default()
            },
        )
        .await
        .expect("spawn");

        // A firewalled dht-rpc node samples requests received on its primary
        // client socket. Three independent peers reporting the same observed
        // address are enough for HyperDHT's NAT classifier to settle on a
        // consistent mapping.
        let primary = handle
            .server_socket()
            .await
            .expect("primary socket")
            .expect("primary socket present");
        let primary_addr = primary.local_addr().await.expect("primary addr");
        let observed = Ipv4Peer {
            host: "203.0.113.9".into(),
            port: primary_addr.port(),
        };

        for tid in 44..47u16 {
            let source = UdpSocket::bind("127.0.0.1:0").expect("source");
            let source_port = source.local_addr().expect("source addr").port();
            let request = crate::messages::Request {
                tid,
                to: observed.clone(),
                id: Some(peer_id("127.0.0.1", source_port)),
                token: None,
                internal: true,
                command: CMD_PING,
                target: None,
                value: None,
            };
            let packet = crate::messages::encode_request_to_bytes(&request).expect("encode");
            source.send_to(&packet, primary_addr).expect("send");
        }

        let firewall = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let firewall = handle.firewalled().await.expect("firewall state");
                if firewall != crate::hyperdht_messages::FIREWALL_UNKNOWN {
                    break firewall;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("NAT classification");
        assert_eq!(firewall, crate::hyperdht_messages::FIREWALL_CONSISTENT);
        assert!(
            handle
                .remote_address()
                .await
                .expect("remote address")
                .is_none(),
            "dht-rpc remoteAddress() stays hidden until inbound server reachability is proven"
        );

        handle.destroy().await.expect("destroy");
        task.await.expect("task join").expect("task result");
    }

    #[tokio::test]
    async fn delayed_ping_above_node_limit_is_ignored() {
        use std::io::ErrorKind;
        use std::net::UdpSocket;

        let runtime = UdxRuntime::new().expect("runtime");
        let (task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![],
                host: "127.0.0.1".into(),
                ..DhtConfig::default()
            },
        )
        .await
        .expect("spawn");
        let dht_port = handle.local_port().await.expect("local port");

        let source = UdpSocket::bind("127.0.0.1:0").expect("source");
        source
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("timeout");
        let request = crate::messages::Request {
            tid: 43,
            to: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: dht_port,
            },
            id: None,
            token: None,
            internal: true,
            command: CMD_DELAYED_PING,
            target: None,
            value: Some(10_001u32.to_le_bytes().to_vec()),
        };
        let packet = crate::messages::encode_request_to_bytes(&request).expect("encode");
        source
            .send_to(&packet, ("127.0.0.1", dht_port))
            .expect("send");

        let result = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 2048];
            source.recv_from(&mut buf)
        })
        .await
        .expect("join");
        let err = result.expect_err("over-limit delayed ping must not reply");
        assert!(matches!(
            err.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut
        ));

        handle.destroy().await.expect("destroy");
        task.await.expect("task join").expect("task result");
    }

    #[tokio::test]
    async fn delayed_ping_obeys_configured_maximum_and_wire_delay() {
        let runtime = UdxRuntime::new().expect("runtime");
        let config = DhtConfig {
            bootstrap: vec![],
            host: "127.0.0.1".into(),
            max_ping_delay: Duration::from_millis(100),
            ..DhtConfig::default()
        };
        let (receiver_task, receiver) = spawn(&runtime, config.clone()).await.expect("receiver");
        let (sender_task, sender) = spawn(&runtime, config).await.expect("sender");
        let receiver_port = receiver.local_port().await.expect("receiver port");

        let start = Instant::now();
        let response = sender
            .delayed_ping("127.0.0.1", receiver_port, Duration::from_millis(25))
            .await
            .expect("delayed ping");
        assert_eq!(response.from.port, receiver_port);
        assert!(start.elapsed() >= Duration::from_millis(20));

        let err = sender
            .delayed_ping("127.0.0.1", receiver_port, Duration::from_millis(101))
            .await
            .expect_err("over-limit delay must be rejected locally");
        assert!(matches!(err, DhtError::RequestFailed(_)));

        sender.destroy().await.expect("destroy sender");
        receiver.destroy().await.expect("destroy receiver");
        sender_task
            .await
            .expect("sender join")
            .expect("sender task");
        receiver_task
            .await
            .expect("receiver join")
            .expect("receiver task");
    }

    #[test]
    fn remote_address_requires_open_firewall_and_matching_server_port() {
        let observed = Ipv4Peer {
            host: "203.0.113.9".into(),
            port: 49_737,
        };
        assert!(public_remote_address(true, 49_737, Some(&observed)).is_none());
        assert!(public_remote_address(false, 49_738, Some(&observed)).is_none());
        assert_eq!(
            public_remote_address(false, 49_737, Some(&observed)),
            Some(observed)
        );
        assert!(public_remote_address(false, 49_737, None).is_none());
    }

    #[tokio::test]
    async fn firewall_probe_never_opens_the_port_it_is_testing() {
        let (probe_tx, mut probe_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut responders = tokio::task::JoinSet::new();
        let mut bootstrap = Vec::new();
        for _ in 0..4 {
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let address = socket.local_addr().unwrap();
            bootstrap.push(address.to_string());
            let probe_tx = probe_tx.clone();
            responders.spawn(async move {
                let mut buffer = [0; 2048];
                loop {
                    let (length, from) = socket.recv_from(&mut buffer).await.unwrap();
                    let Ok(crate::messages::Message::Request(request)) =
                        crate::messages::decode_message(&buffer[..length])
                    else {
                        continue;
                    };
                    let mut to = from;
                    if request.command == CMD_PING_NAT {
                        let value = request.value.as_ref().unwrap();
                        let server_port = u16::from_le_bytes([value[0], value[1]]);
                        probe_tx.send((from.port(), server_port)).unwrap();
                        to.set_port(server_port);
                    }
                    let response = crate::messages::Response {
                        tid: request.tid,
                        to: Ipv4Peer {
                            host: to.ip().to_string(),
                            port: to.port(),
                        },
                        id: Some(peer_id(&address.ip().to_string(), address.port())),
                        token: None,
                        closer_nodes: Vec::new(),
                        error: 0,
                        value: None,
                    };
                    socket
                        .send_to(
                            &crate::messages::encode_response_to_bytes(&response).unwrap(),
                            to,
                        )
                        .await
                        .unwrap();
                }
            });
        }
        let runtime = UdxRuntime::new().unwrap();
        let (task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap,
                host: "127.0.0.1".into(),
                ephemeral: Some(true),
                ..DhtConfig::default()
            },
        )
        .await
        .unwrap();
        handle.bootstrapped().await.unwrap();
        let (source, destination) = tokio::time::timeout(Duration::from_secs(5), probe_rx.recv())
            .await
            .expect("firewall probe must run")
            .unwrap();
        handle.destroy().await.unwrap();
        task.await.unwrap().unwrap();
        responders.abort_all();
        assert_ne!(
            source, destination,
            "probing from the server port opens a NAT mapping and falsely marks it reachable"
        );
    }

    #[tokio::test]
    async fn normal_query_reseeds_from_bootstrap_after_routing_table_is_empty() {
        let bootstrap_runtime = UdxRuntime::new().unwrap();
        let (bootstrap_task, bootstrap) = spawn(
            &bootstrap_runtime,
            DhtConfig {
                bootstrap: Vec::new(),
                host: "127.0.0.1".into(),
                ephemeral: Some(false),
                firewalled: false,
                ..DhtConfig::default()
            },
        )
        .await
        .unwrap();
        bootstrap.bootstrapped().await.unwrap();
        let bootstrap_addr = format!("127.0.0.1:{}", bootstrap.local_port().await.unwrap());

        let runtime = UdxRuntime::new().unwrap();
        let (task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![bootstrap_addr],
                host: "127.0.0.1".into(),
                ephemeral: Some(true),
                ..DhtConfig::default()
            },
        )
        .await
        .unwrap();
        handle.bootstrapped().await.unwrap();
        {
            let mut table = handle.table.lock().unwrap();
            let id = *table.id();
            *table = RoutingTable::new(id);
            assert!(table.is_empty());
        }

        let replies = tokio::time::timeout(Duration::from_secs(2), handle.find_node([0xA5; 32]))
            .await
            .expect("bootstrap-reseeded query timed out")
            .unwrap();
        assert!(
            !replies.is_empty(),
            "normal queries must recover from an empty routing table via configured bootstrap nodes"
        );

        handle.destroy().await.unwrap();
        task.await.unwrap().unwrap();
        bootstrap.destroy().await.unwrap();
        bootstrap_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn network_change_does_not_start_a_second_bootstrap_query() {
        let runtime = UdxRuntime::new().unwrap();
        let (task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: Vec::new(),
                host: "127.0.0.1".into(),
                ephemeral: Some(false),
                firewalled: false,
                ..DhtConfig::default()
            },
        )
        .await
        .unwrap();
        handle.bootstrapped().await.unwrap();
        let before = handle.stats().await.unwrap().queries.total;
        handle.network_changed().await.unwrap();
        tokio::task::yield_now().await;
        let after = handle.stats().await.unwrap().queries.total;
        assert_eq!(before, after, "network change must reuse routing state");
        handle.destroy().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn remote_address_starts_unsettled() {
        use libudx::UdxRuntime;

        let runtime = UdxRuntime::new().expect("runtime");
        let cfg = DhtConfig {
            bootstrap: vec![],
            ephemeral: Some(true),
            ..DhtConfig::default()
        };
        let (_task, handle) = spawn(&runtime, cfg).await.expect("spawn");

        let addr = handle.remote_address().await.expect("remote_address");
        assert!(
            addr.is_none(),
            "remote_address should be None before any DHT responses arrive"
        );

        let firewall = handle.firewalled().await.expect("firewalled");
        assert_eq!(
            firewall,
            crate::hyperdht_messages::FIREWALL_UNKNOWN,
            "firewalled flag should start as UNKNOWN for a firewalled node"
        );

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn query_does_not_hang_when_request_creation_fails() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                ..DhtConfig::default()
            },
        )
        .await
        .expect("spawn");

        handle.insert_node_for_test(Node {
            id: [0x44; 32],
            host: "not a socket address".into(),
            port: 1234,
            token: None,
            added_tick: 0,
            seen_tick: 0,
            pinged_tick: 0,
            down_hints: 0,
        });

        let replies =
            tokio::time::timeout(Duration::from_millis(250), handle.find_node([0x55; 32]))
                .await
                .expect("query must resolve instead of keeping a phantom inflight request")
                .expect("failed local dispatch is handled like an unreachable peer");
        assert!(replies.is_empty());

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn zero_config_concurrency_falls_back_to_default() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                concurrency: 0,
                ..DhtConfig::default()
            },
        )
        .await
        .expect("spawn");

        handle.insert_node_for_test(Node {
            id: [0x64; 32],
            host: "not a socket address".into(),
            port: 1234,
            token: None,
            added_tick: 0,
            seen_tick: 0,
            pinged_tick: 0,
            down_hints: 0,
        });

        let replies =
            tokio::time::timeout(Duration::from_millis(250), handle.find_node([0x65; 32]))
                .await
                .expect("zero configured concurrency must not stall the query")
                .expect("failed local dispatch is handled like an unreachable peer");
        assert!(replies.is_empty());

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn zero_query_concurrency_falls_back_to_configured_value() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, handle) = spawn(
            &runtime,
            DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                ..DhtConfig::default()
            },
        )
        .await
        .expect("spawn");

        handle.insert_node_for_test(Node {
            id: [0x74; 32],
            host: "not a socket address".into(),
            port: 1234,
            token: None,
            added_tick: 0,
            seen_tick: 0,
            pinged_tick: 0,
            down_hints: 0,
        });

        let replies = tokio::time::timeout(
            Duration::from_millis(250),
            handle.query(UserQueryParams {
                target: [0x75; 32],
                command: CMD_FIND_NODE,
                value: None,
                commit: false,
                concurrency: Some(0),
                nodes: Vec::new(),
                replies: Vec::new(),
                only_closest_nodes: false,
                force: false,
                retries: None,
            }),
        )
        .await
        .expect("zero query concurrency must not stall the query")
        .expect("failed local dispatch is handled like an unreachable peer");
        assert!(replies.is_empty());

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn remote_address_unfirewalled_starts_open() {
        use libudx::UdxRuntime;

        let runtime = UdxRuntime::new().expect("runtime");
        let cfg = DhtConfig {
            bootstrap: vec![],
            firewalled: false,
            ephemeral: Some(true),
            ..DhtConfig::default()
        };
        let (_task, handle) = spawn(&runtime, cfg).await.expect("spawn");

        let firewall = handle.firewalled().await.expect("firewalled");
        assert_eq!(
            firewall,
            crate::hyperdht_messages::FIREWALL_OPEN,
            "unfirewalled node should report FIREWALL_OPEN immediately"
        );

        let _ = handle.destroy().await;
    }
}
