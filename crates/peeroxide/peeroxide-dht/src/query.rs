//! Iterative DHT query engine.
//!
//! Faithful Rust port of `dht-rpc/lib/query.js`.
//! A `Query` is a state machine driven by the DHT node event loop.

#![allow(missing_docs)]
#![deny(clippy::all)]

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::io::RequestParams;
use crate::messages::{Command, Ipv4Peer};
#[cfg(test)]
use crate::peer::peer_id;
use crate::peer::{NodeId, try_peer_id};
use crate::routing_table::{K, RoutingTable};

// ── Constants ─────────────────────────────────────────────────────────────────

const DOWN_HINT_CMD: u64 = Command::DownHint as u64;
const MAX_QUERY_NODES: usize = 4096;

// ── Public types ──────────────────────────────────────────────────────────────

/// A node entry in the query's pending list.
#[derive(Debug, Clone)]
pub(crate) struct QueryNode {
    pub id: NodeId,
    pub host: String,
    pub port: u16,
}

/// A reply from a node that made it into the `closest_replies` set.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QueryReply {
    /// The peer that replied.
    pub from: Ipv4Peer,
    /// Reflexive address: our address as observed by that peer.
    pub to: Ipv4Peer,
    /// Validated node ID (non-`None` only if the peer proved its address).
    pub from_id: Option<NodeId>,
    /// Round-trip token the peer echoed back (for commit operations).
    pub token: Option<[u8; 32]>,
    /// Closer nodes suggested by the responder.
    pub closer_nodes: Vec<Ipv4Peer>,
    /// Error code (0 = success).
    pub error: u64,
    /// Response value payload.
    pub value: Option<Vec<u8>>,
    /// Measured round-trip time for this reply.
    pub rtt: Duration,
}

/// The final result of a completed query.
#[derive(Debug)]
#[non_exhaustive]
pub struct QueryResult {
    /// Every successful phase-one reply, in arrival order. This is the data
    /// dht-rpc exposes through the Query readable stream.
    pub replies: Vec<QueryReply>,
    /// Up to K closest nodes found, sorted by XOR distance to target.
    pub closest_replies: Vec<QueryReply>,
    /// For commit queries, whether at least one phase-2 commit completed
    /// successfully. Always true for non-commit queries.
    pub commit_ok: bool,
}

/// Response data forwarded from the IO layer to the query engine.
#[derive(Debug)]
pub(crate) struct IoResponseData {
    pub from: Ipv4Peer,
    pub to: Ipv4Peer,
    pub from_id: Option<NodeId>,
    pub token: Option<[u8; 32]>,
    pub closer_nodes: Vec<Ipv4Peer>,
    pub error: u64,
    pub value: Option<Vec<u8>>,
    pub rtt: Duration,
}

/// A request produced by the query engine for the [`crate::rpc::DhtNode`] to send.
#[derive(Debug)]
pub(crate) enum QueryRequest {
    /// Phase-1 iterative query request — the DhtNode must map the resulting TID
    /// back to this query so responses are routed here.
    Query(RequestParams),
    /// Phase-2 commit request — route response/timeout completion back via
    /// [`Query::on_commit_done`].
    Commit(RequestParams),
    /// DOWN_HINT fire-and-forget — do **not** map the TID to this query.
    DownHint(RequestParams),
}

// ── Private types ─────────────────────────────────────────────────────────────

#[derive(Debug)]
enum SeenState {
    /// Node is in the pending list; the `Vec` holds referrers.
    Pending(Vec<Ipv4Peer>),
    /// Node responded successfully (or with an application error).
    Done,
    /// Node timed out — considered unreachable.
    Down,
}

// ── Query ─────────────────────────────────────────────────────────────────────

/// Iterative Kademlia query state machine.
///
/// Driven externally by [`crate::rpc::DhtNode`]:
/// - Call [`Query::poll_requests`] after creation (and after adding nodes) to
///   get the initial set of requests to send.
/// - Call [`Query::on_response`] / [`Query::on_timeout`] as IO events arrive.
/// - Call [`Query::on_commit_done`] when a commit-phase TID is resolved.
/// - Check [`Query::is_finished`] after each call; if true, the result has been
///   sent via the oneshot channel and the query may be dropped.
pub(crate) struct Query {
    /// Query target (32-byte hash).
    pub target: NodeId,
    internal: bool,
    command: u64,
    value: Option<Vec<u8>>,
    k: usize,
    /// Concurrency limit (mutable — callers may lower/raise it).
    pub concurrency: usize,
    commit: bool,
    retries: u32,
    force: bool,
    only_closest_nodes: bool,
    filter_node: Option<fn(&Ipv4Peer) -> bool>,

    inflight: usize,
    slow: usize,
    slowdown: bool,
    /// Successful replies received.
    pub successes: u32,
    /// Error / timeout replies received.
    pub errors: u32,
    from_table: bool,
    committing: bool,
    commit_inflight: usize,
    commit_successes: usize,

    seen: HashMap<String, SeenState>,
    pending: Vec<QueryNode>,
    /// Closest replies sorted by XOR distance; at most K entries.
    pub closest_replies: Vec<QueryReply>,
    /// Every successful phase-one reply, matching dht-rpc's streamed values.
    replies: Vec<QueryReply>,

    finished: bool,
    result_tx: Option<oneshot::Sender<QueryResult>>,
    table: Arc<Mutex<RoutingTable>>,
    own_id: NodeId,
}

impl Query {
    /// Create a new iterative query.
    ///
    /// Pass `retries = u32::MAX` to use the default (5 for queries, 3 for
    /// DOWN_HINT).  The routing table reference is used for the fallback
    /// `add_from_table` path.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        target: NodeId,
        internal: bool,
        command: u64,
        value: Option<Vec<u8>>,
        concurrency: usize,
        commit: bool,
        result_tx: oneshot::Sender<QueryResult>,
        table: Arc<Mutex<RoutingTable>>,
        own_id: NodeId,
    ) -> Self {
        Self {
            target,
            internal,
            command,
            value,
            k: K,
            concurrency,
            commit,
            retries: if internal && command == DOWN_HINT_CMD {
                3
            } else {
                5
            },
            force: false,
            only_closest_nodes: false,
            filter_node: None,
            inflight: 0,
            slow: 0,
            slowdown: false,
            successes: 0,
            errors: 0,
            from_table: false,
            committing: false,
            commit_inflight: 0,
            commit_successes: 0,
            seen: HashMap::new(),
            pending: Vec::new(),
            closest_replies: Vec::new(),
            replies: Vec::new(),
            finished: false,
            result_tx: Some(result_tx),
            table,
            own_id,
        }
    }

    /// Populate the pending list from the routing table's closest nodes.
    pub(crate) fn add_from_table(&mut self) {
        if self.only_closest_nodes {
            return;
        }
        if self.pending.len() >= self.k {
            return;
        }
        self.from_table = true;
        let need = self.k.saturating_sub(self.pending.len());
        let nodes = {
            let table = match self.table.lock() {
                Ok(t) => t,
                Err(_) => return,
            };
            table
                .closest(&self.target, need)
                .into_iter()
                .map(|n| QueryNode {
                    id: n.id,
                    host: n.host.clone(),
                    port: n.port,
                })
                .collect::<Vec<_>>()
        };
        for node in nodes {
            self.add_pending_impl(node, None);
        }
    }

    /// Add explicit nodes (e.g., bootstrap or user-supplied nodes) to pending.
    pub(crate) fn add_nodes(&mut self, nodes: &[(String, u16)]) {
        for (host, port) in nodes {
            let Ok(id) = try_peer_id(host, *port) else {
                continue;
            };
            if id == self.own_id {
                continue;
            }
            self.add_pending_impl(
                QueryNode {
                    id,
                    host: host.clone(),
                    port: *port,
                },
                None,
            );
        }
    }

    /// Fill any remaining Kademlia query slots from configured bootstrap nodes.
    ///
    /// dht-rpc does this when opening every normal query, not only during the
    /// process-wide bootstrap. This lets a node recover after maintenance has
    /// evicted every routing-table entry during a prolonged outage.
    pub(crate) fn add_bootstrap_nodes(&mut self, nodes: &[(String, u16)]) {
        if self.only_closest_nodes {
            return;
        }
        for (host, port) in nodes {
            if self.pending.len() >= self.k {
                break;
            }
            let Ok(id) = try_peer_id(host, *port) else {
                continue;
            };
            if id == self.own_id {
                continue;
            }
            self.add_pending_impl(
                QueryNode {
                    id,
                    host: host.clone(),
                    port: *port,
                },
                None,
            );
        }
    }

    /// Add explicit starting nodes in caller order. Pending is a LIFO stack,
    /// so seed in reverse to match dht-rpc Query constructor semantics.
    pub(crate) fn add_seed_nodes(&mut self, nodes: &[(String, u16)]) {
        for (host, port) in nodes.iter().rev() {
            let Ok(id) = try_peer_id(host, *port) else {
                continue;
            };
            if id != self.own_id {
                self.add_pending_impl(
                    QueryNode {
                        id,
                        host: host.clone(),
                        port: *port,
                    },
                    None,
                );
            }
        }
    }

    /// Seed a query from prior replies, preserving reply order.
    pub(crate) fn add_replies(&mut self, replies: &[QueryReply]) {
        for reply in replies.iter().rev() {
            let id = match reply.from_id {
                Some(id) => id,
                None => {
                    let Ok(id) = try_peer_id(&reply.from.host, reply.from.port) else {
                        continue;
                    };
                    id
                }
            };
            if id != self.own_id {
                self.add_pending_impl(
                    QueryNode {
                        id,
                        host: reply.from.host.clone(),
                        port: reply.from.port,
                    },
                    None,
                );
            }
        }
    }

    pub(crate) fn set_force(&mut self, force: bool) {
        self.force = force;
    }
    pub(crate) fn set_retries(&mut self, retries: u32) {
        self.retries = retries;
    }
    pub(crate) fn set_only_closest_nodes(&mut self, enabled: bool) {
        self.only_closest_nodes = enabled;
    }
    pub(crate) fn set_filter_node(&mut self, filter: Option<fn(&Ipv4Peer) -> bool>) {
        self.filter_node = filter;
    }

    /// Generate the initial set of requests to send.
    /// Call once after [`Query::add_from_table`] / [`Query::add_nodes`].
    pub(crate) fn poll_requests(&mut self) -> Vec<QueryRequest> {
        self.read_more()
    }

    /// Handle an IO response for a phase-1 TID belonging to this query.
    /// Returns additional requests to send (phase-1 or commit, plus DOWN_HINTs).
    pub(crate) fn on_response(&mut self, data: IoResponseData) -> Vec<QueryRequest> {
        if self.inflight > 0 {
            self.inflight -= 1;
        }

        let addr = format!("{}:{}", data.from.host, data.from.port);
        self.seen.insert(addr, SeenState::Done);

        if self.committing {
            return vec![];
        }

        if data.error == 0 {
            self.successes = self.successes.saturating_add(1);
        } else {
            self.errors = self.errors.saturating_add(1);
        }

        // dht-rpc streams every successful phase-one reply to the caller,
        // while only ID-proven K-closest replies participate in commit.
        if data.error == 0 {
            let reply = QueryReply {
                from: data.from.clone(),
                to: data.to.clone(),
                from_id: data.from_id,
                token: data.token,
                closer_nodes: data.closer_nodes.clone(),
                error: data.error,
                value: data.value,
                rtt: data.rtt,
            };
            if let Some(id) = data.from_id
                && self.is_closer(&id)
            {
                self.push_closest(reply.clone());
            }
            self.replies.push(reply);
        }

        // Add suggested closer nodes.  Stop when one is not closer (JS break).
        let mut extra: Vec<QueryRequest> = Vec::new();
        for node in &data.closer_nodes {
            if self.filter_node.is_some_and(|filter| !filter(node)) {
                continue;
            }
            let Ok(node_id) = try_peer_id(&node.host, node.port) else {
                continue;
            };
            if node_id == self.own_id {
                continue;
            }
            let qn = QueryNode {
                id: node_id,
                host: node.host.clone(),
                port: node.port,
            };
            let (should_break, hint) = self.add_pending_returning(qn, Some(data.from.clone()));
            if let Some(h) = hint {
                extra.push(h);
            }
            if should_break {
                break;
            }
        }

        // End initial slowdown once we have enough results.
        if !self.from_table
            && (self.successes as usize).saturating_add(self.errors as usize) >= self.concurrency
        {
            self.slowdown = false;
        }

        extra.extend(self.read_more());
        extra
    }

    /// Handle a timeout for a phase-1 TID belonging to this query.
    /// Returns DOWN_HINT requests plus next phase-1 requests.
    pub(crate) fn on_timeout(&mut self, to: &Ipv4Peer) -> Vec<QueryRequest> {
        let addr = format!("{}:{}", to.host, to.port);

        // Collect referrers before overwriting the state.
        let refs: Vec<Ipv4Peer> = match self.seen.get(&addr) {
            Some(SeenState::Pending(refs)) => refs.clone(),
            _ => vec![],
        };

        self.seen.insert(addr, SeenState::Down);

        // Build DOWN_HINT requests to each referrer.
        let mut requests: Vec<QueryRequest> = refs
            .iter()
            .filter_map(|referrer| make_down_hint(referrer, to))
            .collect();

        if self.inflight > 0 {
            self.inflight -= 1;
        }
        self.errors = self.errors.saturating_add(1);

        if !self.committing {
            requests.extend(self.read_more());
        }

        requests
    }

    /// Called when a commit-phase request completes (response or timeout).
    /// Returns `true` if the query is now fully finished.
    pub(crate) fn on_commit_done(&mut self, success: bool) -> bool {
        if success {
            self.commit_successes = self.commit_successes.saturating_add(1);
        }
        if self.commit_inflight > 0 {
            self.commit_inflight -= 1;
        }
        if self.commit_inflight == 0 {
            self.finish_internal();
            return true;
        }
        false
    }

    /// Mark one inflight phase-1 request as having entered its first retry
    /// cycle. Mirrors dht-rpc Query._oncycle().
    pub(crate) fn on_cycle(&mut self) -> Vec<QueryRequest> {
        if self.finished || self.committing {
            return vec![];
        }
        self.slow = self.slow.saturating_add(1);
        self.read_more()
    }

    /// Remove a previously slow request from the slow-tail count when it
    /// finally responds or times out.
    pub(crate) fn on_slow_done(&mut self) {
        self.slow = self.slow.saturating_sub(1);
    }

    /// Returns `true` if this query has completed and the result was sent.
    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Core "read more" driver — mirrors JS `_readMore()`.
    fn read_more(&mut self) -> Vec<QueryRequest> {
        if self.finished || self.committing {
            return vec![];
        }

        // Effective concurrency: slow down to 3 when in slowdown mode.
        let effective_concurrency =
            if self.slowdown { 3 } else { self.concurrency }.saturating_add(self.slow);

        let mut requests = Vec::new();

        while self.inflight < effective_concurrency && !self.pending.is_empty() {
            let next = match self.pending.pop() {
                Some(n) => n,
                None => break,
            };
            // Skip nodes that are no longer in the closer set.
            if !self.is_closer(&next.id) {
                continue;
            }
            self.inflight += 1;
            requests.push(QueryRequest::Query(RequestParams {
                to: Ipv4Peer {
                    host: next.host,
                    port: next.port,
                },
                token: None,
                internal: self.internal,
                command: self.command,
                target: Some(self.target),
                value: self.value.clone(),
                timeout_ms: None,
                retries: Some(self.retries),
                ttl: None,
                force: self.force,
            }));
        }

        // Start initial slowdown: wait for some results before going broad.
        if !self.from_table && self.successes == 0 && self.errors == 0 {
            self.slowdown = true;
        }

        if !self.pending.is_empty() {
            return requests;
        }

        // All pending drained — check finish condition.
        if self.inflight == 0
            || (self.slow == self.inflight && self.closest_replies.len() >= self.k)
        {
            // Fallback: if we got very few successes and haven't queried the
            // routing table yet, try populating from it.
            if !self.from_table && (self.successes as usize) < self.k / 4 {
                self.add_from_table();
                if !self.pending.is_empty() {
                    requests.extend(self.read_more());
                    return requests;
                }
            }
            let flush_reqs = self.flush();
            requests.extend(flush_reqs);
        }

        requests
    }

    /// Transition to the flush / commit phase.  Mirrors JS `_flush()`.
    fn flush(&mut self) -> Vec<QueryRequest> {
        if self.committing {
            return vec![];
        }
        self.committing = true;

        if !self.commit {
            self.finish_internal();
            return vec![];
        }

        // Phase-2: re-request the closest nodes that have a valid token.
        let commit_params: Vec<RequestParams> = self
            .closest_replies
            .iter()
            .filter_map(|reply| {
                reply.token.map(|token| RequestParams {
                    to: reply.from.clone(),
                    token: Some(token),
                    internal: self.internal,
                    command: self.command,
                    target: Some(self.target),
                    value: self.value.clone(),
                    timeout_ms: None,
                    retries: None,
                    ttl: None,
                    force: false,
                })
            })
            .collect();

        self.commit_inflight = commit_params.len();

        if self.commit_inflight == 0 {
            // No closest nodes had tokens — finish immediately.
            self.finish_internal();
            return vec![];
        }

        commit_params
            .into_iter()
            .map(QueryRequest::Commit)
            .collect()
    }

    /// Mark the query as done and deliver the result via the oneshot channel.
    fn finish_internal(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(tx) = self.result_tx.take() {
            let _ = tx.send(QueryResult {
                replies: self.replies.clone(),
                closest_replies: self.closest_replies.clone(),
                commit_ok: !self.commit || self.commit_successes > 0,
            });
        }
    }

    /// Returns `true` if `id` is closer to `target` than the farthest entry in
    /// `closest_replies`, or if the set is not yet full.
    fn is_closer(&self, id: &NodeId) -> bool {
        if self.closest_replies.len() < self.k {
            return true;
        }
        let last = &self.closest_replies[self.closest_replies.len() - 1];
        match last.from_id {
            Some(last_id) => self.compare(id, &last_id) < 0,
            None => true,
        }
    }

    /// Signed XOR-distance comparison relative to `self.target`.
    ///
    /// Returns a negative number if `a` is closer, positive if `b` is closer,
    /// zero if equidistant.  Matches JS `_compare`.
    pub(crate) fn compare(&self, a: &NodeId, b: &NodeId) -> i32 {
        for i in 0..32 {
            if a[i] == b[i] {
                continue;
            }
            let t = self.target[i];
            return (t ^ a[i]) as i32 - (t ^ b[i]) as i32;
        }
        0
    }

    /// Insertion-sort `reply` into `closest_replies`, cap at K, dedup on
    /// distance==0.  Matches JS `_pushClosest`.
    fn push_closest(&mut self, reply: QueryReply) {
        let m_id = match reply.from_id {
            Some(id) => id,
            None => return,
        };
        self.closest_replies.push(reply);
        let len = self.closest_replies.len();
        let mut i = len as isize - 2;
        while i >= 0 {
            let prev_id = match self.closest_replies[i as usize].from_id {
                Some(id) => id,
                None => break,
            };
            let cmp = self.compare(&prev_id, &m_id);
            if cmp < 0 {
                // prev is closer → m is already in the right position.
                break;
            }
            if cmp == 0 {
                // Duplicate distance — remove the newly appended copy.
                self.closest_replies.remove(i as usize + 1);
                return;
            }
            // prev is farther — bubble m up one more position.
            self.closest_replies.swap(i as usize, i as usize + 1);
            i -= 1;
        }
        if self.closest_replies.len() > self.k {
            self.closest_replies.pop();
        }
    }

    /// Add `node` to `pending`.
    ///
    /// Returns `(should_break, Option<DOWN_HINT request>)`.
    /// `should_break = true` means the node was not closer and the caller
    /// should stop processing more nodes from this response's closer_nodes list.
    fn add_pending_returning(
        &mut self,
        node: QueryNode,
        referrer: Option<Ipv4Peer>,
    ) -> (bool, Option<QueryRequest>) {
        if self.only_closest_nodes {
            return (true, None);
        }
        let addr = format!("{}:{}", node.host, node.port);
        let is_closer = self.is_closer(&node.id);

        match self.seen.get(&addr) {
            Some(SeenState::Done) => {
                return (!is_closer, None);
            }
            Some(SeenState::Down) => {
                let hint = if let Some(ref ref_node) = referrer {
                    make_down_hint(
                        ref_node,
                        &Ipv4Peer {
                            host: node.host,
                            port: node.port,
                        },
                    )
                } else {
                    None
                };
                return (!is_closer, hint);
            }
            Some(SeenState::Pending(_)) => {
                if let Some(ref_node) = referrer
                    && let Some(SeenState::Pending(refs)) = self.seen.get_mut(&addr)
                {
                    let already_tracked = refs
                        .iter()
                        .any(|peer| peer.host == ref_node.host && peer.port == ref_node.port);
                    if !already_tracked && refs.len() < self.k {
                        refs.push(ref_node);
                    }
                }
                return (!is_closer, None);
            }
            None => {}
        }

        if !is_closer {
            return (true, None);
        }
        if self.seen.len() >= MAX_QUERY_NODES {
            return (true, None);
        }

        let refs = match referrer {
            Some(r) => vec![r],
            None => vec![],
        };
        self.seen.insert(addr, SeenState::Pending(refs));
        self.pending.push(node);
        (false, None)
    }

    /// Convenience wrapper that discards the `should_break` signal.
    fn add_pending_impl(&mut self, node: QueryNode, referrer: Option<Ipv4Peer>) {
        let _ = self.add_pending_returning(node, referrer);
    }
}

// ── Free helpers ──────────────────────────────────────────────────────────────

/// Encode an IPv4 peer as 6 bytes (4 IP + 2 port LE) for DOWN_HINT payloads.
fn encode_ipv4_peer_6(peer: &Ipv4Peer) -> Option<Vec<u8>> {
    let addr = Ipv4Addr::from_str(&peer.host).ok()?;
    let mut out = Vec::with_capacity(6);
    out.extend_from_slice(&addr.octets());
    out.extend_from_slice(&peer.port.to_le_bytes());
    Some(out)
}

/// Build a DOWN_HINT `RequestParams` directed at `to`, encoding `down` as value.
fn make_down_hint(to: &Ipv4Peer, down: &Ipv4Peer) -> Option<QueryRequest> {
    let value = encode_ipv4_peer_6(down)?;
    Some(QueryRequest::DownHint(RequestParams {
        to: to.clone(),
        token: None,
        internal: true,
        command: DOWN_HINT_CMD,
        target: None,
        value: Some(value),
        timeout_ms: None,
        retries: None,
        ttl: None,
        force: false,
    }))
}

pub(crate) fn parse_bootstrap_str(s: &str) -> Option<(String, u16)> {
    let last_colon = s.rfind(':')?;
    let host_part = &s[..last_colon];
    let port: u16 = s[last_colon + 1..].parse().ok()?;
    // Handle "suggestedIP@hostname" format — extract the IP before '@',
    // matching Node.js dht-rpc parseNode() behavior.
    let host = if let Some(at_pos) = host_part.find('@') {
        &host_part[..at_pos]
    } else {
        host_part
    };
    Some((host.to_string(), port))
}

/// Resolve bootstrap nodes while retaining a DNS fallback for entries in
/// `suggestedIP@hostname:port` form. The suggested address remains the first
/// address queried; callers can activate the fallback if that request times
/// out, matching dht-rpc's stale-suggested-IP recovery behavior.
#[cfg(test)]
pub(crate) async fn resolve_bootstrap_nodes_with_fallbacks(
    raw: &[String],
) -> (Vec<String>, HashMap<(String, u16), (String, u16)>) {
    let runtime = libudx::UdxRuntime::new().expect("default resolver runtime");
    resolve_bootstrap_nodes_with_fallbacks_on_runtime(raw, &runtime)
        .await
        .expect("default resolver retains optional DNS failures")
}

/// Bootstrap DNS is admitted by the same runtime as the DHT sockets. Protected
/// resolver failures propagate; the default runtime keeps optional-name behavior.
pub(crate) async fn resolve_bootstrap_nodes_with_fallbacks_on_runtime(
    raw: &[String],
    runtime: &libudx::UdxRuntime,
) -> Result<(Vec<String>, HashMap<(String, u16), (String, u16)>), libudx::UdxError> {
    let mut resolved = Vec::with_capacity(raw.len());
    let mut fallbacks = HashMap::new();
    for entry in raw {
        let Some(last_colon) = entry.rfind(':') else {
            continue;
        };
        let host_part = &entry[..last_colon];
        let Ok(port) = entry[last_colon + 1..].parse::<u16>() else {
            continue;
        };
        let Some(at_pos) = host_part.find('@') else {
            let address = if host_part.parse::<std::net::IpAddr>().is_ok() {
                Some((host_part.to_string(), port))
            } else {
                dns_resolve_on_runtime(runtime, host_part, port).await?
            };
            if let Some((host, port)) = address {
                resolved.push(format!("{host}:{port}"));
            }
            continue;
        };
        let suggested = &host_part[..at_pos];
        let fallback_host = &host_part[at_pos + 1..];
        if suggested.parse::<std::net::IpAddr>().is_err() {
            if let Some((host, port)) = dns_resolve_on_runtime(runtime, fallback_host, port).await?
            {
                resolved.push(format!("{host}:{port}"));
            }
            continue;
        }
        resolved.push(format!("{suggested}:{port}"));
        if let Some((fallback, fallback_port)) =
            dns_resolve_on_runtime(runtime, fallback_host, port)
                .await?
                .filter(|(fallback, _)| fallback != suggested)
        {
            fallbacks.insert((suggested.to_string(), port), (fallback, fallback_port));
        }
    }
    Ok((resolved, fallbacks))
}

async fn dns_resolve_on_runtime(
    runtime: &libudx::UdxRuntime,
    hostname: &str,
    port: u16,
) -> Result<Option<(String, u16)>, libudx::UdxError> {
    match runtime.resolve_underlay(hostname, port).await {
        Ok(addrs) => {
            // HyperDHT's RPC routing table accepts IPv4 bootstrap addresses.
            Ok(addrs
                .into_iter()
                .find(|address| address.is_ipv4())
                .map(|address| (address.ip().to_string(), address.port())))
        }
        Err(error) if bootstrap_dns_must_fail(&error, runtime.underlay_requires_protection()) => {
            Err(error)
        }
        Err(error) => {
            tracing::warn!(%hostname, %error, "DNS resolution failed for bootstrap node");
            Ok(None)
        }
    }
}

// Windows carries the original admission decision in the error. A newer
// operation must not retroactively change an ordinary optional DNS failure.
// Unix still reports its protected resolver failures as I/O errors.
fn bootstrap_dns_must_fail(error: &libudx::UdxError, protection_required: bool) -> bool {
    matches!(error, libudx::UdxError::ProtectedDnsUnavailable)
        || (cfg!(unix) && protection_required)
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[cfg(windows)]
    #[test]
    fn windows_bootstrap_dns_error_uses_original_admission() {
        let ordinary = std::io::Error::new(std::io::ErrorKind::NotFound, "no address").into();
        assert!(!bootstrap_dns_must_fail(&ordinary, true));
        assert!(bootstrap_dns_must_fail(
            &libudx::UdxError::ProtectedDnsUnavailable,
            false
        ));
    }

    fn make_table() -> Arc<Mutex<RoutingTable>> {
        Arc::new(Mutex::new(RoutingTable::new([0u8; 32])))
    }

    fn make_query_with_k(target: NodeId, k: usize) -> (Query, oneshot::Receiver<QueryResult>) {
        let (tx, rx) = oneshot::channel();
        let table = make_table();
        let mut q = Query::new(target, true, 2, None, 3, false, tx, table, [0u8; 32]);
        q.k = k;
        (q, rx)
    }

    fn make_query(target: NodeId) -> (Query, oneshot::Receiver<QueryResult>) {
        make_query_with_k(target, K)
    }

    fn peer(host: &str, port: u16) -> Ipv4Peer {
        Ipv4Peer {
            host: host.into(),
            port,
        }
    }

    fn reply_with_id(id: NodeId, port: u16) -> QueryReply {
        QueryReply {
            from: peer("127.0.0.1", port),
            to: peer("127.0.0.1", 9999),
            from_id: Some(id),
            token: None,
            closer_nodes: vec![],
            error: 0,
            value: None,
            rtt: Duration::from_millis(5),
        }
    }

    // ── compare / XOR distance ────────────────────────────────────────────────

    #[test]
    fn test_compare_identical() {
        let target = [0u8; 32];
        let (q, _) = make_query(target);
        let a = [1u8; 32];
        assert_eq!(q.compare(&a, &a), 0);
    }

    #[test]
    fn test_compare_a_closer() {
        // target = 0x00..., a[0]=0x01 (xor=1), b[0]=0x02 (xor=2) → a closer
        let target = [0u8; 32];
        let (q, _) = make_query(target);
        let mut a = [0u8; 32];
        a[0] = 0x01;
        let mut b = [0u8; 32];
        b[0] = 0x02;
        assert!(q.compare(&a, &b) < 0, "a should be closer than b");
    }

    #[test]
    fn test_compare_b_closer() {
        let target = [0u8; 32];
        let (q, _) = make_query(target);
        let mut a = [0u8; 32];
        a[0] = 0x04;
        let mut b = [0u8; 32];
        b[0] = 0x01;
        assert!(q.compare(&a, &b) > 0, "b should be closer than a");
    }

    #[test]
    fn test_compare_tiebreak_second_byte() {
        // first bytes equal, compare on second byte
        let mut target = [0u8; 32];
        target[0] = 0xFF; // same xor for first byte when a[0]=b[0]=0xFF
        let (q, _) = make_query(target);
        let mut a = [0xFFu8; 32];
        a[1] = 0x01; // xor with target[1]=0 → distance 1
        let mut b = [0xFFu8; 32];
        b[1] = 0x02; // xor → distance 2
        assert!(q.compare(&a, &b) < 0);
    }

    // ── push_closest (insertion sort + cap) ──────────────────────────────────

    #[test]
    fn test_push_closest_sorted_order() {
        let target = [0u8; 32];
        let (mut q, _) = make_query_with_k(target, 20);

        let mut id1 = [0u8; 32];
        id1[0] = 0x01;
        let mut id2 = [0u8; 32];
        id2[0] = 0x02;
        let mut id4 = [0u8; 32];
        id4[0] = 0x04;

        // Insert out of order
        q.push_closest(reply_with_id(id4, 4));
        q.push_closest(reply_with_id(id1, 1));
        q.push_closest(reply_with_id(id2, 2));

        assert_eq!(q.closest_replies.len(), 3);
        assert_eq!(q.closest_replies[0].from_id, Some(id1)); // closest first
        assert_eq!(q.closest_replies[1].from_id, Some(id2));
        assert_eq!(q.closest_replies[2].from_id, Some(id4)); // farthest last
    }

    #[test]
    fn test_push_closest_cap_at_k() {
        let target = [0u8; 32];
        let (mut q, _) = make_query_with_k(target, 3);

        for i in 1u8..=5 {
            let mut id = [0u8; 32];
            id[0] = i * 0x10;
            q.push_closest(reply_with_id(id, i as u16));
        }
        assert_eq!(q.closest_replies.len(), 3, "capped at k=3");
    }

    #[test]
    fn test_push_closest_dedup() {
        let target = [0u8; 32];
        let (mut q, _) = make_query_with_k(target, 20);

        let mut id = [0u8; 32];
        id[0] = 0x10;
        q.push_closest(reply_with_id(id, 1));
        q.push_closest(reply_with_id(id, 2)); // same id → duplicate
        assert_eq!(q.closest_replies.len(), 1, "duplicate should be discarded");
    }

    // ── is_closer ─────────────────────────────────────────────────────────────

    #[test]
    fn test_is_closer_empty_set() {
        let target = [0u8; 32];
        let (q, _) = make_query(target);
        assert!(
            q.is_closer(&[0xFFu8; 32]),
            "anything is closer when set is empty"
        );
    }

    #[test]
    fn test_is_closer_full_set() {
        let target = [0u8; 32];
        let (mut q, _) = make_query_with_k(target, 2);

        let mut id1 = [0u8; 32];
        id1[0] = 0x01;
        let mut id4 = [0u8; 32];
        id4[0] = 0x04;
        q.push_closest(reply_with_id(id1, 1));
        q.push_closest(reply_with_id(id4, 2));

        let mut closer = [0u8; 32];
        closer[0] = 0x02; // xor=2 < xor(0x04)=4 → closer than farthest
        assert!(q.is_closer(&closer));

        let mut farther = [0u8; 32];
        farther[0] = 0x08; // xor=8 > 4
        assert!(!q.is_closer(&farther));
    }

    #[test]
    fn on_response_preserves_reflexive_address() {
        let target = [0u8; 32];
        let (mut q, _) = make_query(target);
        let mut responder_id = [0u8; 32];
        responder_id[0] = 1;
        let reflexive = peer("203.0.113.10", 4242);

        let _ = q.on_response(IoResponseData {
            from: peer("198.51.100.20", 49737),
            to: reflexive.clone(),
            from_id: Some(responder_id),
            token: None,
            closer_nodes: vec![],
            error: 0,
            value: None,
            rtt: Duration::from_millis(5),
        });

        assert_eq!(q.closest_replies.len(), 1);
        assert_eq!(q.closest_replies[0].to, reflexive);
    }

    #[test]
    fn slow_cycle_opens_an_extra_query_slot() {
        let target = [0u8; 32];
        let (mut q, _) = make_query_with_k(target, 20);
        q.add_nodes(&[
            ("127.0.0.1".into(), 10001),
            ("127.0.0.1".into(), 10002),
            ("127.0.0.1".into(), 10003),
            ("127.0.0.1".into(), 10004),
            ("127.0.0.1".into(), 10005),
        ]);

        let initial = q.poll_requests();
        assert_eq!(initial.len(), 3);
        assert_eq!(q.inflight, 3);

        let extra = q.on_cycle();
        assert_eq!(
            extra.len(),
            1,
            "one slow request should open one extra slot"
        );
        assert_eq!(q.inflight, 4);
    }

    #[test]
    fn full_closest_set_finishes_when_all_remaining_requests_are_slow() {
        let target = [0u8; 32];
        let (mut q, _) = make_query_with_k(target, 2);
        let mut id1 = [0u8; 32];
        id1[0] = 1;
        let mut id2 = [0u8; 32];
        id2[0] = 2;
        q.push_closest(reply_with_id(id1, 1));
        q.push_closest(reply_with_id(id2, 2));
        q.inflight = 2;

        assert!(!q.is_finished());
        let _ = q.on_cycle();
        assert!(!q.is_finished());
        let _ = q.on_cycle();
        assert!(
            q.is_finished(),
            "slow tail should not hold a complete K-result query open"
        );
    }

    #[test]
    fn commit_without_any_success_is_reported_as_failed() {
        let target = [0u8; 32];
        let (tx, mut rx) = oneshot::channel();
        let mut q = Query::new(
            target,
            false,
            1,
            Some(vec![1]),
            3,
            true,
            tx,
            make_table(),
            [0u8; 32],
        );
        let mut id = [0u8; 32];
        id[0] = 1;
        let mut reply = reply_with_id(id, 1);
        reply.token = Some([7u8; 32]);
        q.push_closest(reply);

        let commits = q.flush();
        assert_eq!(commits.len(), 1);
        assert!(q.on_commit_done(false));

        let result = rx.try_recv().expect("query result");
        assert!(!result.commit_ok);
    }

    #[test]
    fn one_successful_commit_is_enough() {
        let target = [0u8; 32];
        let (tx, mut rx) = oneshot::channel();
        let mut q = Query::new(
            target,
            false,
            1,
            Some(vec![1]),
            3,
            true,
            tx,
            make_table(),
            [0u8; 32],
        );
        for port in [1u16, 2] {
            let mut id = [0u8; 32];
            id[0] = port as u8;
            let mut reply = reply_with_id(id, port);
            reply.token = Some([port as u8; 32]);
            q.push_closest(reply);
        }

        let commits = q.flush();
        assert_eq!(commits.len(), 2);
        assert!(!q.on_commit_done(false));
        assert!(q.on_commit_done(true));

        let result = rx.try_recv().expect("query result");
        assert!(result.commit_ok);
    }

    #[test]
    fn query_candidate_state_is_capacity_bounded() {
        let (mut q, _rx) = make_query_with_k([0u8; 32], 20);
        let nodes = (0..(MAX_QUERY_NODES + 128))
            .map(|i| ("127.0.0.1".to_string(), 10_000 + i as u16))
            .collect::<Vec<_>>();

        q.add_nodes(&nodes);

        assert_eq!(q.seen.len(), MAX_QUERY_NODES);
        assert_eq!(q.pending.len(), MAX_QUERY_NODES);
    }

    #[test]
    fn pending_node_referrers_are_deduplicated_and_bounded_by_k() {
        let (mut q, _rx) = make_query_with_k([0u8; 32], 3);
        let node = QueryNode {
            id: peer_id("127.0.0.1", 12_345),
            host: "127.0.0.1".to_string(),
            port: 12_345,
        };
        let first_referrer = peer("10.0.0.1", 1001);
        assert!(
            !q.add_pending_returning(node.clone(), Some(first_referrer.clone()))
                .0
        );
        for i in 0..10 {
            let referrer = if i == 0 {
                first_referrer.clone()
            } else {
                peer(&format!("10.0.0.{}", i + 1), 1001 + i as u16)
            };
            let _ = q.add_pending_returning(node.clone(), Some(referrer));
        }

        let SeenState::Pending(refs) = q.seen.get("127.0.0.1:12345").expect("pending node state")
        else {
            panic!("expected pending node state");
        };
        assert_eq!(refs.len(), q.k);
        assert_eq!(
            refs.iter().filter(|peer| **peer == first_referrer).count(),
            1
        );
    }

    // ── DhtConfig defaults ────────────────────────────────────────────────────

    #[test]
    fn test_query_default_k_is_20() {
        let target = [0u8; 32];
        let (q, _) = make_query(target);
        assert_eq!(q.k, 20);
    }

    #[test]
    fn normal_query_requests_use_five_retries_like_dht_rpc() {
        let (mut q, _rx) = make_query([0u8; 32]);
        q.add_nodes(&[("127.0.0.1".into(), 42001)]);
        let requests = q.poll_requests();
        let retries = requests.into_iter().find_map(|req| match req {
            QueryRequest::Query(params) => params.retries,
            _ => None,
        });
        assert_eq!(retries, Some(5));
    }

    #[test]
    fn explicit_seed_nodes_are_visited_in_caller_order() {
        let (mut q, _rx) = make_query_with_k([0u8; 32], 20);
        q.add_seed_nodes(&[
            ("127.0.0.1".into(), 10_001),
            ("127.0.0.1".into(), 10_002),
            ("127.0.0.1".into(), 10_003),
        ]);

        let ports = q
            .poll_requests()
            .into_iter()
            .filter_map(|request| match request {
                QueryRequest::Query(params) => Some(params.to.port),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(ports, vec![10_001, 10_002, 10_003]);
    }

    #[test]
    fn only_closest_nodes_keeps_explicit_seed_but_blocks_expansion() {
        let (mut q, _rx) = make_query_with_k([0u8; 32], 20);
        q.add_seed_nodes(&[("127.0.0.1".into(), 11_001)]);
        q.set_only_closest_nodes(true);

        let initial = q.poll_requests();
        assert_eq!(initial.len(), 1);
        assert!(matches!(
            &initial[0],
            QueryRequest::Query(params) if params.to.port == 11_001
        ));

        let mut responder_id = [0u8; 32];
        responder_id[31] = 1;
        let follow_up = q.on_response(IoResponseData {
            from: peer("127.0.0.1", 11_001),
            to: peer("127.0.0.1", 49_737),
            from_id: Some(responder_id),
            token: None,
            closer_nodes: vec![peer("127.0.0.1", 11_002)],
            error: 0,
            value: None,
            rtt: Duration::from_millis(1),
        });

        assert!(
            follow_up.is_empty(),
            "closer nodes must not expand the query"
        );
        assert!(q.is_finished());
    }

    #[test]
    fn only_closest_nodes_keeps_prior_reply_seed() {
        let (mut q, _rx) = make_query_with_k([0u8; 32], 20);
        let mut id = [0u8; 32];
        id[31] = 2;
        q.add_replies(&[reply_with_id(id, 12_001)]);
        q.set_only_closest_nodes(true);

        let requests = q.poll_requests();
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            &requests[0],
            QueryRequest::Query(params) if params.to.port == 12_001
        ));
    }

    // ── add_from_table ────────────────────────────────────────────────────────

    #[test]
    fn test_add_from_table_populates_pending() {
        let target = [0u8; 32];
        let (tx, _rx) = oneshot::channel();
        let mut table = RoutingTable::new([0u8; 32]);

        let mut nid = [0u8; 32];
        nid[0] = 0x42;
        table.add(crate::routing_table::Node {
            id: nid,
            host: "127.0.0.1".into(),
            port: 8888,
            token: None,
            added_tick: 0,
            seen_tick: 0,
            pinged_tick: 0,
            down_hints: 0,
        });

        let table_arc = Arc::new(Mutex::new(table));
        let mut q = Query::new(target, true, 2, None, 10, false, tx, table_arc, [0u8; 32]);
        assert!(q.pending.is_empty());

        q.add_from_table();

        assert!(q.from_table, "from_table flag should be set");
        assert!(!q.pending.is_empty(), "pending should have the table node");
    }

    // ── Bootstrap node parsing ────────────────────────────────────────────────

    #[test]
    fn test_bootstrap_parse_simple() {
        let (host, port) = parse_bootstrap_str("192.168.1.1:7777").expect("parse");
        assert_eq!(host, "192.168.1.1");
        assert_eq!(port, 7777);
    }

    #[test]
    fn test_bootstrap_parse_with_suggested_ip() {
        let (host, port) =
            parse_bootstrap_str("10.0.0.1@bootstrap.example.com:24242").expect("parse with @");
        assert_eq!(port, 24242);
        assert_eq!(host, "10.0.0.1");
    }

    #[test]
    fn test_bootstrap_parse_bad() {
        assert!(parse_bootstrap_str("nocolon").is_none());
    }

    #[tokio::test]
    async fn suggested_bootstrap_keeps_dns_fallback_for_timeout_recovery() {
        let (resolved, fallbacks) =
            resolve_bootstrap_nodes_with_fallbacks(&["192.0.2.10@localhost:9999".to_string()])
                .await;
        assert_eq!(resolved, vec!["192.0.2.10:9999"]);
        assert_eq!(
            fallbacks.get(&("192.0.2.10".to_string(), 9999)),
            Some(&("127.0.0.1".to_string(), 9999))
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn protected_missing_dns_fails_before_dht_socket_admission() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct NoSocketExpected(Arc<AtomicUsize>);
        impl libudx::UnderlayProtector for NoSocketExpected {
            fn protect(
                &self,
                socket: std::os::fd::OwnedFd,
                _epoch: u64,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = libudx::UnderlayProtectionResult>
                        + Send
                        + 'static,
                >,
            > {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    drop(socket);
                    libudx::UnderlayProtectionResult::Failed {
                        error: std::io::Error::other("unexpected bootstrap socket admission"),
                        pending: None,
                    }
                })
            }
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let runtime = libudx::UdxRuntime::new().unwrap();
            let socket_calls = Arc::new(AtomicUsize::new(0));
            let policy = Arc::new(libudx::UnderlayPolicy::new(
                71,
                Arc::new(NoSocketExpected(socket_calls.clone())),
                None,
            ));
            let (mut lease, incomplete) = match runtime.prepare_underlay(policy).await.unwrap() {
                libudx::UnderlayCoverageAttempt::Incomplete { lease, .. } => (lease, true),
                libudx::UnderlayCoverageAttempt::Ready(lease) => (lease, false),
                _ => panic!("unrecognized coverage outcome"),
            };
            // localhost would resolve through the ordinary OS. A failed policy
            // must not use that path, even with a usable suggested IP present.
            let names = vec!["127.0.0.1@localhost:9999".to_string()];
            assert!(runtime.lookup_any("fe80::1%1").await.is_err());
            let resolution =
                resolve_bootstrap_nodes_with_fallbacks_on_runtime(&names, &runtime).await;
            let config = crate::rpc::DhtConfig {
                bootstrap: names,
                host: "127.0.0.1".into(),
                port: 0,
                ephemeral: Some(false),
                ..crate::rpc::DhtConfig::default()
            };
            let started = crate::rpc::spawn(&runtime, config).await;
            let rejected_before_bind = started.is_err();
            if let Ok((task, handle)) = started {
                let _ = handle.destroy().await;
                let _ = task.await;
            }
            let protection_required = runtime.underlay_requires_protection();
            let incorrectly_ready = lease.is_ready();
            let admitted_sockets = socket_calls.load(Ordering::SeqCst);
            let transmitted = runtime.stats().packets_transmitted;
            // This fixture never installs VPN routes; release only its own
            // incomplete policy, preserving normal resolver/socket defaults.
            let released = lease.release().await.unwrap();
            assert!(released);
            assert!(incomplete && protection_required && !incorrectly_ready);
            assert!(
                resolution.is_err(),
                "protected DNS must not use OS fallback"
            );
            assert!(rejected_before_bind);
            assert_eq!(admitted_sockets, 0, "DNS must fail before Io::bind");
            assert_eq!(transmitted, 0);
            assert!(!runtime.underlay_requires_protection());
        })
        .await
        .expect("owned missing-DNS fixture timed out");
    }
}
