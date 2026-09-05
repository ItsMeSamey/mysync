//! High-level Hypercore 11 request scheduler and peer owner.
//!
//! [`Peer`](super::peer::Peer) owns one channel's wire/proof state. This module
//! owns the cross-peer request lifecycle: a logical request survives peer
//! churn, is assigned to one eligible peer at a time, and is retried without
//! relying on broadcast event replay as the transport scheduler.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use rand::{RngExt, SeedableRng, rngs::StdRng, seq::SliceRandom};

use crate::{Hypercore, HypercoreError, tree::ReorgBatch};

use super::{
    events::PendingRequest,
    peer::{INVALID_REQUEST, NOT_AVAILABLE, Peer, PeerEvent},
    wire::WireMessage,
};
use crate::messages::{RequestUpgrade, WireData, WireHandshake, WireRequest};

/// Default minimum number of locally-owned requests allowed in flight per peer.
pub const DEFAULT_MIN_INFLIGHT: usize = 16;
/// Default maximum number of locally-owned requests allowed in flight per peer.
pub const DEFAULT_MAX_INFLIGHT: usize = 512;
/// Hypercore 11 latency scaling reference, in milliseconds.
pub const SCALE_LATENCY_MS: u64 = 50;
/// Maximum number of peers used by the reference scheduler for upgrade work.
pub const MAX_PEERS_UPGRADE: usize = 3;
/// Number of tail blocks treated specially by the reference scheduler.
pub const LAST_BLOCKS: u64 = 256;
/// Maximum number of coalesced range requests in the reference scheduler.
pub const MAX_RANGES: usize = 64;
/// Invalid-request threshold used by Hypercore 11 peers.
pub const MAX_INVALID_REQUESTS: usize = 64;
/// Maximum scheduler backoff count retained per peer.
pub const MAX_BACKOFFS: usize = 32;

/// Stable identifier for one attached replication peer.
pub type PeerId = u64;

#[derive(Debug, Clone, Copy)]
struct RequestEntry {
    refs: usize,
    forced_refs: usize,
}

#[derive(Debug, Default)]
struct RequestRegistry {
    pending: BTreeMap<PendingRequest, RequestEntry>,
    next_seek_id: u64,
}

#[derive(Debug, Clone)]
struct RangeEntry {
    origin_start: u64,
    origin_end: Option<u64>,
    start: u64,
    end: Option<u64>,
    linear: bool,
    blocks: Option<Arc<[u64]>>,
}

#[derive(Debug, Default)]
pub(crate) struct RangeRegistry {
    next_id: u64,
    ranges: BTreeMap<u64, RangeEntry>,
}

impl RangeRegistry {
    pub(crate) fn attach(
        &mut self,
        start: u64,
        end: Option<u64>,
        linear: bool,
        blocks: Option<Vec<u64>>,
    ) -> u64 {
        let mut id = self.next_id.max(1);
        while self.ranges.contains_key(&id) {
            id = id.checked_add(1).unwrap_or(1);
        }
        self.next_id = id.checked_add(1).unwrap_or(1);
        self.ranges.insert(
            id,
            RangeEntry {
                origin_start: start,
                origin_end: end,
                start,
                end,
                linear,
                blocks: blocks.map(Arc::<[u64]>::from),
            },
        );
        id
    }

    fn detach(&mut self, id: u64) {
        self.ranges.remove(&id);
    }

    fn snapshot(&self) -> Vec<RangeEntry> {
        self.ranges.values().cloned().collect()
    }

    fn clamp(&mut self, core: &Hypercore) -> Result<Vec<RangeEntry>, HypercoreError> {
        let mut resolved = Vec::new();
        for (id, range) in self.ranges.iter_mut() {
            if let Some(blocks) = range.blocks.as_deref() {
                let mut start = usize::try_from(range.start)
                    .unwrap_or(usize::MAX)
                    .min(blocks.len());
                let mut end = range
                    .end
                    .and_then(|end| usize::try_from(end).ok())
                    .unwrap_or(blocks.len())
                    .min(blocks.len());
                while start < end && core.has(blocks[start]) {
                    start += 1;
                }
                while start < end && core.has(blocks[end - 1]) {
                    end -= 1;
                }
                range.start = start as u64;
                range.end = Some(end as u64);
                if start >= end {
                    resolved.push(*id);
                }
                continue;
            }

            // Live/open-ended ranges remain attached across reorgs. Their
            // working cursor may have reached the old head, but a fork can
            // clear blocks behind it; rescan from the caller's original start
            // just as Hypercore JS's live RangeRequest does.
            let scan_start = if range.end.is_none() {
                range.origin_start
            } else {
                range.start
            };
            let first = core.next_missing(scan_start)?;
            match range.end {
                None => range.start = first.unwrap_or(core.length()),
                Some(end) => {
                    let Some(first) = first.filter(|first| *first < end) else {
                        range.start = end;
                        resolved.push(*id);
                        continue;
                    };
                    range.start = first;
                    let Some(last_index) = end.checked_sub(1) else {
                        range.end = Some(first);
                        resolved.push(*id);
                        continue;
                    };
                    let Some(last) = core.previous_missing(last_index)? else {
                        range.end = Some(first);
                        resolved.push(*id);
                        continue;
                    };
                    if last < first {
                        range.end = Some(first);
                        resolved.push(*id);
                    } else {
                        range.end = Some(last.saturating_add(1));
                    }
                }
            }
        }
        for id in resolved {
            self.ranges.remove(&id);
        }
        Ok(self.snapshot())
    }

    fn wants_latest_block(&self) -> bool {
        self.ranges
            .values()
            .any(|range| range.blocks.is_none() && range.end.is_none())
    }

    /// Hypercore JS resets every unresolved RangeRequest to its caller-visible
    /// frame after applying a reorg because availability that was previously
    /// clamped away may have disappeared on the new fork.
    fn reset_after_reorg(&mut self) {
        for range in self.ranges.values_mut() {
            range.start = range.origin_start;
            range.end = range.origin_end;
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.ranges.len()
    }
}

impl RangeEntry {
    fn contains_index(&self, index: u64) -> bool {
        match self.blocks.as_deref() {
            Some(blocks) => {
                let start = usize::try_from(self.start)
                    .unwrap_or(usize::MAX)
                    .min(blocks.len());
                let end = self
                    .end
                    .and_then(|end| usize::try_from(end).ok())
                    .unwrap_or(blocks.len())
                    .min(blocks.len());
                blocks
                    .get(start..end)
                    .is_some_and(|blocks| blocks.contains(&index))
            }
            None => index >= self.start && self.end.is_none_or(|end| index < end),
        }
    }
}

impl RequestRegistry {
    fn attach(&mut self, request: PendingRequest, force: bool) {
        let entry = self.pending.entry(request).or_insert(RequestEntry {
            refs: 0,
            forced_refs: 0,
        });
        entry.refs = entry.refs.saturating_add(1);
        if force {
            entry.forced_refs = entry.forced_refs.saturating_add(1);
        }
    }

    fn detach(&mut self, request: PendingRequest, force: bool) {
        let Some(entry) = self.pending.get_mut(&request) else {
            return;
        };
        entry.refs = entry.refs.saturating_sub(1);
        if force {
            entry.forced_refs = entry.forced_refs.saturating_sub(1);
        }
        if entry.refs == 0 {
            self.pending.remove(&request);
        }
    }

    fn attach_seek(
        &mut self,
        bytes: u64,
        padding: u64,
        start: u64,
        end: u64,
        force: bool,
    ) -> PendingRequest {
        let mut id = self.next_seek_id.max(1);
        while self.pending.keys().any(|request| {
            matches!(request, PendingRequest::Seek { id: existing, .. } if *existing == id)
        }) {
            id = id.checked_add(1).unwrap_or(1);
        }
        self.next_seek_id = id.checked_add(1).unwrap_or(1);
        let request = PendingRequest::Seek {
            id,
            bytes,
            padding,
            start,
            end,
        };
        self.attach(request, force);
        request
    }

    fn update_seek(&mut self, old: PendingRequest, start: u64, end: u64) -> Option<PendingRequest> {
        let PendingRequest::Seek {
            id, bytes, padding, ..
        } = old
        else {
            return None;
        };
        let entry = self.pending.remove(&old)?;
        let request = PendingRequest::Seek {
            id,
            bytes,
            padding,
            start,
            end,
        };
        self.pending.insert(request, entry);
        Some(request)
    }

    fn complete(&mut self, request: PendingRequest) {
        self.pending.remove(&request);
    }

    fn pending(&self) -> Vec<PendingRequest> {
        self.pending.keys().copied().collect()
    }

    fn forced(&self, request: PendingRequest) -> bool {
        self.pending
            .get(&request)
            .is_some_and(|entry| entry.forced_refs != 0)
    }

    fn explicit(&self, request: PendingRequest) -> bool {
        self.pending.contains_key(&request)
    }
}

/// One independently cancellable waiter attached to the shared logical request registry.
#[derive(Debug)]
pub(crate) struct RequestLease {
    request: StdMutex<PendingRequest>,
    requests: Arc<StdMutex<RequestRegistry>>,
    force: bool,
    active: std::sync::atomic::AtomicBool,
}

impl RequestLease {
    fn detach(&self) {
        if !self.active.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let request = *self
            .request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .detach(request, self.force);
    }

    fn update_seek(&self, start: u64, end: u64) -> bool {
        if !self.active.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let mut request = self
            .request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut requests = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(next) = requests.update_seek(*request, start, end) else {
            return false;
        };
        *request = next;
        true
    }
}

impl Drop for RequestLease {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Weak cancellation token used by a session request context. Cancelling one
/// token detaches only that waiter, never another waiter for the same logical request.
#[derive(Debug, Clone)]
pub(crate) enum RequestCancel {
    Request(std::sync::Weak<RequestLease>),
    Range(std::sync::Weak<RangeLease>),
}

impl RequestCancel {
    pub(crate) fn cancel(&self) {
        match self {
            Self::Request(lease) => {
                if let Some(lease) = lease.upgrade() {
                    lease.detach();
                }
            }
            Self::Range(lease) => {
                if let Some(lease) = lease.upgrade() {
                    lease.detach();
                }
            }
        }
    }

    pub(crate) fn active(&self) -> bool {
        match self {
            Self::Request(lease) => lease
                .upgrade()
                .is_some_and(|lease| lease.active.load(std::sync::atomic::Ordering::Acquire)),
            Self::Range(lease) => lease
                .upgrade()
                .is_some_and(|lease| lease.active.load(std::sync::atomic::Ordering::Acquire)),
        }
    }
}

/// Reference-counted ownership of one high-level remote request. The registry
/// lives inside Replicator, so Events is notification-only and cannot become a
/// second request authority.
#[derive(Debug)]
pub(crate) struct RequestRef {
    lease: Arc<RequestLease>,
}

impl RequestRef {
    fn new(
        request: PendingRequest,
        force: bool,
        requests: &Arc<StdMutex<RequestRegistry>>,
    ) -> Self {
        Self {
            lease: Arc::new(RequestLease {
                request: StdMutex::new(request),
                requests: requests.clone(),
                force,
                active: std::sync::atomic::AtomicBool::new(true),
            }),
        }
    }

    pub(crate) fn update_seek(&self, start: u64, end: u64) -> bool {
        self.lease.update_seek(start, end)
    }

    pub(crate) fn canceller(&self) -> RequestCancel {
        RequestCancel::Request(Arc::downgrade(&self.lease))
    }
}

/// Lifetime handle for one scheduler-owned download range. Dropping the last
/// public Download removes the range on the next scheduler reconciliation and
/// emits cancels for any block assignments that were expanded from it.
#[derive(Debug)]
pub(crate) struct RangeLease {
    id: u64,
    ranges: Arc<StdMutex<RangeRegistry>>,
    active: std::sync::atomic::AtomicBool,
}

impl RangeLease {
    fn detach(&self) {
        if !self.active.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        self.ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .detach(self.id);
    }
}

impl Drop for RangeLease {
    fn drop(&mut self) {
        self.detach();
    }
}

#[derive(Debug)]
pub(crate) struct RangeRef {
    lease: Arc<RangeLease>,
}

impl RangeRef {
    pub(crate) fn new(id: u64, ranges: &Arc<StdMutex<RangeRegistry>>) -> Self {
        Self {
            lease: Arc::new(RangeLease {
                id,
                ranges: ranges.clone(),
                active: std::sync::atomic::AtomicBool::new(true),
            }),
        }
    }

    pub(crate) fn canceller(&self) -> RequestCancel {
        RequestCancel::Range(Arc::downgrade(&self.lease))
    }
}

/// High-level scheduler policy.
#[derive(Debug, Clone)]
pub struct ReplicatorOptions {
    /// Minimum per-peer request window.
    pub min_inflight: usize,
    /// Maximum per-peer request window.
    pub max_inflight: usize,
    /// Eagerly request remote upgrades when a compatible newer head is announced.
    pub eager_upgrade: bool,
    /// Permit automatic fork/reorg upgrades.
    pub allow_fork: bool,
    /// Accept and advertise unsolicited proof pushes.
    pub allow_push: bool,
    /// Do not actively download ordinary requests.
    pub push_only: bool,
    /// Keep the latest block eligible for eager requesting.
    pub always_latest_block: bool,
    /// Delay before an inactive core stops advertising `downloading`.
    /// `None` selects Hypercore 11.35.2's randomized 20-40 second default.
    pub not_downloading_linger_ms: Option<u64>,
}

impl Default for ReplicatorOptions {
    fn default() -> Self {
        Self {
            min_inflight: DEFAULT_MIN_INFLIGHT,
            max_inflight: DEFAULT_MAX_INFLIGHT,
            eager_upgrade: true,
            allow_fork: true,
            allow_push: false,
            push_only: false,
            always_latest_block: false,
            not_downloading_linger_ms: None,
        }
    }
}

/// Observable scheduler counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplicatorStats {
    /// Currently attached peers.
    pub peers: usize,
    /// High-level requests currently owned by a peer.
    pub inflight: usize,
    /// Requests reassigned after peer loss or negative response.
    pub retries: u64,
    /// Duplicate block requests issued through the hotswap path.
    pub hotswaps: u64,
    /// Remote proof payloads that failed verification.
    pub invalid_data: u64,
    /// Invalid-request responses seen from remotes.
    pub invalid_requests: u64,
    /// INVALID_REQUEST no-data backoffs received while downloading.
    pub backoffs: u64,
    /// NOT_AVAILABLE no-data backoffs received while downloading.
    pub not_available_backoffs: u64,
    /// Whether active sessions currently advertise downloading.
    pub downloading: bool,
}

/// Result of processing one incoming message.
#[derive(Debug, Default)]
pub struct ReplicatorStep {
    /// Messages to write to peer channels.
    pub outgoing: Vec<(PeerId, WireMessage)>,
    /// Application-visible observations from the addressed peer.
    pub events: Vec<PeerEvent>,
    pub(crate) repair: Option<crate::messages::Proof>,
    pub(crate) reorg_truncate: Option<(u64, u64)>,
    pub(crate) terminal_error: Option<HypercoreError>,
}

#[derive(Debug)]
struct AttachedPeer {
    peer: Peer,
    remote_public_key: Option<[u8; 32]>,
    opened: bool,
    max_inflight: usize,
    udx: bool,
    rtt_ms: u64,
    invalid_requests: usize,
    backoffs: usize,
    not_available_backoffs: usize,
    paused: bool,
}

#[derive(Debug, Clone, Copy)]
struct Assignment {
    peer: PeerId,
    wire: u64,
}

impl AttachedPeer {
    fn new(peer: Peer, min_inflight: usize) -> Self {
        Self {
            peer,
            remote_public_key: None,
            opened: false,
            max_inflight: min_inflight,
            udx: false,
            rtt_ms: SCALE_LATENCY_MS,
            invalid_requests: 0,
            backoffs: 0,
            not_available_backoffs: 0,
            paused: false,
        }
    }
}

fn max_inflight(min: usize, max: usize, udx: bool, rtt_ms: u64, peers: usize) -> usize {
    if !udx {
        return min.saturating_mul(3).min(max);
    }

    let scale = if rtt_ms <= SCALE_LATENCY_MS {
        1.0
    } else {
        (rtt_ms as f64 / SCALE_LATENCY_MS as f64) * (2.0 / peers.max(1) as f64).min(1.0)
    };
    let scaled = (min as f64 * scale).min(max as f64).round() as usize;
    scaled.max(min)
}

/// One authority for high-level remote work across all attached peers.
#[derive(Debug)]
pub struct Replicator {
    options: ReplicatorOptions,
    peers: BTreeMap<PeerId, AttachedPeer>,
    next_peer: PeerId,
    had_peers: bool,
    rng: StdRng,
    assigned: BTreeMap<PendingRequest, Vec<Assignment>>,
    /// Logical requests seen on the previous reconciliation pass. This is
    /// separate from `assigned`: a request can own Want subscriptions without
    /// having a wire Request inflight yet.
    wanted: BTreeSet<PendingRequest>,
    // One wire request can satisfy more than one high-level owner. Hypercore
    // routinely piggybacks the current UpgradeRequest onto an ordinary block,
    // range or seek proof. Keep every logical owner so completion/cancellation
    // can retire the same request from all participating registries.
    by_wire: BTreeMap<(PeerId, u64), BTreeSet<PendingRequest>>,
    reorg_owner: Option<PeerId>,
    pending_reorgs: BTreeMap<u64, ReorgBatch>,
    retries: u64,
    hotswaps: u64,
    invalid_data: u64,
    invalid_requests: u64,
    backoffs: u64,
    not_available_backoffs: u64,
    active_sessions: usize,
    downloading: bool,
    not_downloading_linger_ms: u64,
    not_downloading_until: Option<Instant>,
    small_wants: Option<bool>,
    requests: Arc<StdMutex<RequestRegistry>>,
    ranges: Arc<StdMutex<RangeRegistry>>,
}

impl Default for Replicator {
    fn default() -> Self {
        Self::new()
    }
}

impl Replicator {
    /// Create a scheduler with Hypercore 11-compatible default bounds.
    pub fn new() -> Self {
        Self::with_options(ReplicatorOptions::default())
    }

    /// Create a scheduler with explicit policy.
    pub fn with_options(options: ReplicatorOptions) -> Self {
        Self::with_rng(options, StdRng::from_rng(&mut rand::rng()))
    }

    fn with_rng(mut options: ReplicatorOptions, mut rng: StdRng) -> Self {
        let not_downloading_linger_ms = options
            .not_downloading_linger_ms
            .unwrap_or_else(|| rng.random_range(20_000..40_000));
        options.not_downloading_linger_ms = Some(not_downloading_linger_ms);
        Self {
            options,
            peers: BTreeMap::new(),
            next_peer: 1,
            had_peers: false,
            rng,
            assigned: BTreeMap::new(),
            wanted: BTreeSet::new(),
            by_wire: BTreeMap::new(),
            reorg_owner: None,
            pending_reorgs: BTreeMap::new(),
            retries: 0,
            hotswaps: 0,
            invalid_data: 0,
            invalid_requests: 0,
            backoffs: 0,
            not_available_backoffs: 0,
            active_sessions: 0,
            downloading: false,
            not_downloading_linger_ms,
            not_downloading_until: None,
            small_wants: None,
            requests: Arc::new(StdMutex::new(RequestRegistry::default())),
            ranges: Arc::new(StdMutex::new(RangeRegistry::default())),
        }
    }

    #[cfg(test)]
    fn with_seed(options: ReplicatorOptions, seed: u64) -> Self {
        Self::with_rng(options, StdRng::seed_from_u64(seed))
    }

    pub(crate) fn request_get(&self, index: u64, force: bool) -> RequestRef {
        self.request(PendingRequest::Get(index), force)
    }

    pub(crate) fn request_seek(
        &self,
        bytes: u64,
        padding: u64,
        start: u64,
        end: u64,
        force: bool,
    ) -> RequestRef {
        let request = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .attach_seek(bytes, padding, start, end, force);
        RequestRef::new(request, force, &self.requests)
    }

    pub(crate) fn request_upgrade(&self) -> RequestRef {
        self.request(PendingRequest::Upgrade, true)
    }

    pub(crate) fn range_registry(&self) -> Arc<StdMutex<RangeRegistry>> {
        self.ranges.clone()
    }

    #[cfg(feature = "corestore")]
    pub(crate) fn idle_for_corestore_gc(&self) -> bool {
        self.peers.is_empty()
            && self.assigned.is_empty()
            && self.by_wire.is_empty()
            && self.pending_reorgs.is_empty()
            && self.reorg_owner.is_none()
            && self
                .requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pending
                .is_empty()
            && self
                .ranges
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .ranges
                .is_empty()
    }

    fn request(&self, request: PendingRequest, force: bool) -> RequestRef {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .attach(request, force);
        RequestRef::new(request, force, &self.requests)
    }

    fn pending_requests(
        &mut self,
        core: &Hypercore,
    ) -> Result<Vec<PendingRequest>, HypercoreError> {
        let mut pending = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending();
        let mut seen = pending.iter().copied().collect::<BTreeSet<_>>();
        if self.options.eager_upgrade {
            let local_fork = core.fork();
            let local_length = core.length();
            let should_upgrade = self.peers.values().any(|peer| {
                peer.opened && {
                    (peer.peer.remote_fork == local_fork
                        && peer.peer.remote_length > local_length
                        && peer.peer.remote_can_upgrade
                        && peer.peer.remote_ack_length == local_length)
                        || (self.options.allow_fork
                            && peer.peer.remote_fork > local_fork
                            && peer.peer.remote_length > 0)
                }
            });
            if should_upgrade && seen.insert(PendingRequest::Upgrade) {
                pending.push(PendingRequest::Upgrade);
            }
        }
        let remote_length = self
            .peers
            .values()
            .filter(|peer| peer.opened)
            .map(|peer| peer.peer.remote_length)
            .max()
            .unwrap_or(core.length());
        let mut ranges = self
            .ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clamp(core)?;
        if ranges.is_empty() {
            return Ok(pending);
        }

        // Keep already assigned range blocks live even when every peer's
        // regular inflight window is full. Otherwise the reconciliation pass
        // would cancel healthy inflights simply because no new range work can
        // be admitted on this tick.
        for request in self.assigned.keys().copied() {
            let PendingRequest::Get(index) = request else {
                continue;
            };
            if core.has(index) {
                continue;
            }
            if ranges.iter().any(|range| range.contains_index(index)) && seen.insert(request) {
                pending.push(request);
            }
        }

        // JS samples range objects in random order and caps the number tried,
        // rather than scanning one stable ordered prefix forever.
        ranges.shuffle(&mut self.rng);

        // Bound generated block work by aggregate regular inflight capacity.
        // Range request objects themselves remain independently cancellable.
        let capacity = self
            .peers
            .values()
            .filter(|peer| peer.opened)
            .map(|peer| peer.max_inflight)
            .sum::<usize>();
        let assigned_wires = self.assigned.values().map(Vec::len).sum::<usize>();
        let reserved = pending
            .iter()
            .filter(|request| !self.assigned.contains_key(request))
            .count();
        let mut budget = capacity
            .saturating_sub(assigned_wires)
            .saturating_sub(reserved);
        let range_limit = ranges.len().min(MAX_RANGES);

        for range in ranges.into_iter().take(range_limit) {
            if budget == 0 {
                break;
            }
            if let Some(blocks) = range.blocks.as_deref() {
                let start = usize::try_from(range.start)
                    .unwrap_or(usize::MAX)
                    .min(blocks.len());
                let end = range
                    .end
                    .and_then(|end| usize::try_from(end).ok())
                    .unwrap_or(blocks.len())
                    .min(blocks.len());
                let mut want_only = 0usize;
                for &index in &blocks[start..end] {
                    if core.has(index) {
                        continue;
                    }
                    let request = PendingRequest::Get(index);
                    let available = self.peers.values().any(|peer| {
                        peer.opened
                            && !peer.paused
                            && peer.peer.remote_fork == core.fork()
                            && peer.peer.remote_has_block(index)
                    });
                    if available && seen.insert(request) {
                        pending.push(request);
                        budget -= 1;
                        if budget == 0 {
                            break;
                        }
                    } else if !available && want_only < 3 && seen.insert(request) {
                        // A Want is control-plane work, not an inflight data
                        // request. Keep a few unavailable blocks visible so
                        // peers advertise the corresponding WANT_BATCH while
                        // continuing to search for blocks another peer already
                        // says it can serve.
                        pending.push(request);
                        want_only += 1;
                    }
                }
                continue;
            }
            let end = range
                .end
                .unwrap_or(remote_length)
                .min(remote_length.max(core.length()));
            if range.start >= end {
                continue;
            }

            // Linear ranges start at the left edge. Non-linear JS ranges pick
            // a random offset and wrap within their candidate batch. This
            // scheduler does not materialize JS RangeBatch objects, so use the
            // same random-start/wrap selection over the currently eligible
            // span instead of deterministically preferring low indices.
            let first = if range.linear {
                range.start
            } else {
                self.rng.random_range(range.start..end)
            };
            for (segment_start, segment_end) in [(first, end), (range.start, first)] {
                let mut cursor = segment_start;
                while cursor < segment_end && budget != 0 {
                    let Some(missing) = core.next_missing(cursor)? else {
                        break;
                    };
                    if missing >= segment_end {
                        break;
                    }
                    let Some(index) =
                        self.first_remote_range_candidate(core, missing, segment_end)?
                    else {
                        // A missing local block does not imply that this peer
                        // set is unable to make progress. JS range selection
                        // intersects the missing set with remote availability;
                        // an unavailable hole is skipped so later advertised
                        // blocks in the same range can still be scheduled.
                        cursor = missing.saturating_add(1);
                        continue;
                    };
                    if index > missing {
                        let request = PendingRequest::Get(missing);
                        if seen.insert(request) {
                            pending.push(request);
                        }
                    }
                    let request = PendingRequest::Get(index);
                    if seen.insert(request) {
                        pending.push(request);
                        budget -= 1;
                    }
                    cursor = index.checked_add(1).unwrap_or(segment_end);
                }
                if budget == 0 {
                    break;
                }
            }
        }
        Ok(pending)
    }

    fn first_remote_range_candidate(
        &self,
        core: &Hypercore,
        start: u64,
        end: u64,
    ) -> Result<Option<u64>, HypercoreError> {
        let mut best = None;
        for peer in self.peers.values() {
            if !peer.opened || peer.paused || peer.peer.remote_fork != core.fork() {
                continue;
            }
            if let Some(missing) = core.next_missing(start)?
                && missing < end
                && let Some(available) = peer.peer.first_remote_present(missing, end)
            {
                // JS selects the first block the peer can actually provide,
                // not only the case where that block happens to be the local
                // missing cursor. Keeping the advertised offset here avoids
                // filling the scheduler with unavailable holes when another
                // peer can satisfy a later block in the same range.
                best = Some(best.map_or(available, |current: u64| current.min(available)));
            }
        }
        Ok(best)
    }

    pub(crate) fn set_initial_small_wants(&mut self, small_wants: Option<bool>) {
        debug_assert!(self.peers.is_empty());
        self.small_wants = small_wants;
    }

    /// Select Hypercore's small want batches for peers attached after this call.
    ///
    /// The mode cannot change after peer attachment because want identifiers are
    /// indexed in units of the selected batch width.
    pub fn set_small_wants(&mut self, small_wants: bool) -> Result<(), HypercoreError> {
        let current = self
            .small_wants
            .unwrap_or_else(crate::replication::wants::default_small_wants);
        if !self.peers.is_empty() && current != small_wants {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot change SMALL_WANTS mode after peers are attached".into(),
            });
        }
        self.small_wants = Some(small_wants);
        Ok(())
    }

    /// Attach one transport channel and return its local handshake. The peer is
    /// not scheduler-visible until [`Self::accept_handshake`] authenticates the
    /// remote capability, matching Hypercore's `Peer.onopen` ordering.
    pub fn add_peer(
        &mut self,
        core: &Hypercore,
        is_initiator: bool,
        handshake_hash: [u8; 64],
    ) -> (PeerId, WireHandshake, Option<WireMessage>) {
        let mut id = self.next_peer.max(1);
        while self.peers.contains_key(&id) {
            id = id.checked_add(1).unwrap_or(1);
        }
        self.next_peer = id.checked_add(1).unwrap_or(1);
        let small_wants = self
            .small_wants
            .unwrap_or_else(crate::replication::wants::default_small_wants);
        let mut peer = Peer::new_with_small_wants(is_initiator, handshake_hash, small_wants);
        // Replicator owns eager upgrade/reorg scheduling. Keep Peer policy
        // disabled here so Sync handling cannot allocate an untracked wire
        // request outside `assigned`/`by_wire`.
        peer.set_upgrade_policy(false, self.options.allow_fork);
        peer.defer_reorg_apply(true);
        let handshake = peer.local_handshake(core);
        // JS `pushOnly` only suppresses outbound request selection. It does not
        // change the `downloading` bit advertised in Sync frames.
        self.peers
            .insert(id, AttachedPeer::new(peer, self.options.min_inflight));
        self.refresh_inflight_limits();
        // JS adds a Peer to the active Replicator only from `Peer.onopen`, after
        // the remote capability has been authenticated. Do not send Sync or
        // schedule work before `accept_handshake` reaches that point.
        (id, handshake, None)
    }

    /// Authenticate the remote channel handshake.
    pub fn accept_handshake(
        &mut self,
        core: &Hypercore,
        id: PeerId,
        handshake: &WireHandshake,
    ) -> Result<Vec<WireMessage>, HypercoreError> {
        self.expire_downloading_linger();
        let downloading = self.is_downloading();
        // JS `isAllowingPush()` is based on the explicit session downloading
        // state, not `isDownloading()`. The latter stays true while old
        // inflights drain after the last active session stops.
        let allow_push = self.is_allowing_push();
        let outgoing = {
            let peer = self.peer_mut(id)?;
            peer.peer.accept_handshake(core, handshake)?;
            if peer.opened {
                return Ok(Vec::new());
            }
            peer.opened = true;

            let mut outgoing = Vec::with_capacity(2);
            if let Some(sync) = peer.peer.sync(core, downloading, allow_push) {
                outgoing.push(sync);
            }
            let contiguous = core.contiguous_length();
            if contiguous != 0
                && let Some(range) =
                    peer.peer
                        .broadcast_range(core, 0, contiguous, false, LAST_BLOCKS)
            {
                outgoing.push(range);
            }
            outgoing
        };
        self.had_peers = true;
        self.refresh_inflight_limits();
        Ok(outgoing)
    }

    pub(crate) fn peer_opened(&self, id: PeerId) -> bool {
        self.peers.get(&id).is_some_and(|peer| peer.opened)
    }

    pub(crate) fn finish_repair(&mut self, repaired: bool) {
        if !repaired {
            return;
        }
        self.set_push_only(false);
    }

    /// Build the final request-id-zero conflict responses Hypercore 11 sends
    /// before closing every opened conflicting channel.
    pub(crate) async fn conflict_responses(
        &self,
        core: &mut Hypercore,
    ) -> Result<Vec<(PeerId, WireMessage)>, HypercoreError> {
        let fork = core.fork();
        let local_length = core.length();
        let targets = self
            .peers
            .iter()
            .filter_map(|(id, peer)| {
                (peer.opened && peer.peer.remote_length > 0 && peer.peer.remote_fork == fork)
                    .then_some((*id, local_length.min(peer.peer.remote_length)))
            })
            .collect::<Vec<_>>();
        let mut outgoing = Vec::with_capacity(targets.len());
        for (peer, length) in targets {
            let Some(proof) = core
                .create_replication_proof_with_manifest(
                    None,
                    None,
                    None,
                    Some(RequestUpgrade { start: 0, length }),
                    false,
                )
                .await?
            else {
                continue;
            };
            outgoing.push((peer, WireMessage::Data(WireData::from_proof(0, proof))));
        }
        Ok(outgoing)
    }

    /// Detach a peer. Requests owned by it remain pending and can be assigned to
    /// another peer on the next scheduling pass.
    pub fn remove_peer(&mut self, id: PeerId) -> bool {
        if self.peers.remove(&id).is_none() {
            return false;
        }
        if self.reorg_owner == Some(id) {
            self.reorg_owner = None;
        }
        let lost = self
            .by_wire
            .keys()
            .filter(|(peer, _)| *peer == id)
            .copied()
            .collect::<Vec<_>>();
        for key in lost {
            if let Some(requests) = self.by_wire.remove(&key) {
                for request in requests {
                    if let Some(assignments) = self.assigned.get_mut(&request) {
                        assignments
                            .retain(|assignment| assignment.peer != id || assignment.wire != key.1);
                        if assignments.is_empty() {
                            self.assigned.remove(&request);
                        }
                    }
                    self.retries = self.retries.saturating_add(1);
                }
            }
        }
        self.refresh_inflight_limits();
        true
    }

    /// Update transport quality using Hypercore's transport-specific inflight
    /// scaling. The limit is recomputed for every peer because UDX scaling also
    /// depends on the current peer count.
    pub fn set_transport_metrics(
        &mut self,
        id: PeerId,
        udx: bool,
        rtt_ms: u64,
    ) -> Result<(), HypercoreError> {
        let state = self.peer_mut(id)?;
        state.udx = udx;
        state.rtt_ms = rtt_ms.max(1);
        self.refresh_inflight_limits();
        Ok(())
    }

    /// Current scheduler counters.
    pub fn stats(&self) -> ReplicatorStats {
        ReplicatorStats {
            peers: self.peers.values().filter(|peer| peer.opened).count(),
            inflight: self.assigned.values().map(Vec::len).sum(),
            retries: self.retries,
            hotswaps: self.hotswaps,
            invalid_data: self.invalid_data,
            invalid_requests: self.invalid_requests,
            backoffs: self.backoffs,
            not_available_backoffs: self.not_available_backoffs,
            downloading: self.is_downloading(),
        }
    }

    /// Update the number of active sessions and return Sync frames required to
    /// publish the new downloading/allow-push state to attached peers.
    pub(crate) fn update_activity(
        &mut self,
        core: &Hypercore,
        active_sessions: usize,
    ) -> Vec<(PeerId, WireMessage)> {
        self.expire_downloading_linger();
        let was_downloading = self.is_downloading();
        let was_allowing_push = self.is_allowing_push();
        self.active_sessions = active_sessions;
        if active_sessions != 0 {
            self.not_downloading_until = None;
            self.downloading = true;
        } else if self.downloading {
            if self.not_downloading_linger_ms == 0 {
                self.not_downloading_until = None;
                self.downloading = false;
            } else {
                self.not_downloading_until =
                    Some(Instant::now() + Duration::from_millis(self.not_downloading_linger_ms));
            }
        }
        let is_downloading = self.is_downloading();
        let allow_push = self.is_allowing_push();
        if was_downloading == is_downloading && was_allowing_push == allow_push {
            return Vec::new();
        }
        let advertised = is_downloading;
        self.peers
            .iter_mut()
            .filter_map(|(id, peer)| {
                peer.opened
                    .then(|| peer.peer.sync(core, advertised, allow_push))
                    .flatten()
                    .map(|sync| (*id, sync))
            })
            .collect()
    }

    /// Current active-session count tracked by the scheduler.
    pub fn active_sessions(&self) -> usize {
        self.active_sessions
    }

    /// Whether the scheduler currently advertises downloading.
    pub fn downloading(&self) -> bool {
        self.is_downloading()
    }

    pub(crate) fn corestore_downloading(&self) -> bool {
        self.downloading
            && self
                .not_downloading_until
                .is_none_or(|deadline| Instant::now() < deadline)
    }

    fn is_downloading(&self) -> bool {
        self.corestore_downloading()
            || self
                .assigned
                .values()
                .any(|assignments| !assignments.is_empty())
    }

    fn is_allowing_push(&self) -> bool {
        self.options.allow_push && self.not_downloading_until.is_none() && self.downloading
    }

    fn expire_downloading_linger(&mut self) -> bool {
        let Some(deadline) = self.not_downloading_until else {
            return false;
        };
        if Instant::now() < deadline {
            return false;
        }
        let was_downloading = self.is_downloading();
        let was_allowing_push = self.is_allowing_push();
        self.not_downloading_until = None;
        self.downloading = false;
        was_downloading != self.is_downloading() || was_allowing_push != self.is_allowing_push()
    }

    pub(crate) fn set_initial_activity(&mut self, active_sessions: usize) {
        self.active_sessions = active_sessions;
        self.downloading = active_sessions != 0;
        self.not_downloading_until = None;
    }

    /// Hypercore JS treats `pushOnly` as a shared-core policy. Session opens
    /// can turn it on for the whole replicator and do not restore it when that
    /// session closes.
    pub(crate) fn set_push_only(&mut self, push_only: bool) {
        self.options.push_only = push_only;
    }

    #[cfg(test)]
    pub(crate) fn push_only(&self) -> bool {
        self.options.push_only
    }

    /// Change the default per-peer inflight range at runtime.
    ///
    /// Hypercore JS deliberately stores the supplied pair verbatim. Existing
    /// peers that use the replicator default inherit the new pair. Rust does
    /// not expose a separate per-peer override, so every attached peer uses
    /// this default and is recomputed here.
    pub fn set_inflight_range(&mut self, min: usize, max: usize) {
        self.options.min_inflight = min;
        self.options.max_inflight = max;
        self.refresh_inflight_limits();
    }

    /// Change unsolicited-push policy and publish a fresh Sync to every opened
    /// peer, matching Hypercore JS `Replicator.setAllowPush()`.
    pub fn set_allow_push(
        &mut self,
        core: &Hypercore,
        allow_push: bool,
    ) -> Vec<(PeerId, WireMessage)> {
        if self.options.allow_push == allow_push {
            return Vec::new();
        }
        self.options.allow_push = allow_push;
        let downloading = self.is_downloading();
        let allowing_push = self.is_allowing_push();
        self.peers
            .iter_mut()
            .filter_map(|(id, peer)| {
                peer.opened
                    .then(|| peer.peer.sync(core, downloading, allowing_push))
                    .flatten()
                    .map(|sync| (*id, sync))
            })
            .collect()
    }

    /// Push one locally available block to every opened peer that negotiated
    /// push support. `Peer::push` applies the same remote state/fork/bitfield
    /// eligibility checks as Hypercore JS.
    pub async fn push(
        &mut self,
        core: &mut Hypercore,
        index: u64,
    ) -> Result<Vec<(PeerId, WireMessage)>, HypercoreError> {
        let peers = self
            .peers
            .iter()
            .filter_map(|(id, peer)| peer.opened.then_some(*id))
            .collect::<Vec<_>>();
        let mut outgoing = Vec::new();
        for id in peers {
            let peer = self.peer_mut(id)?;
            if let Some(message) = peer.peer.push(core, index).await? {
                outgoing.push((id, message));
            }
        }
        Ok(outgoing)
    }

    /// Whether the selected recovery peers currently satisfy HypercoreStorage's
    /// recovery barrier. At least one opened peer must participate; no selected peer
    /// may be ahead of the local head, and zero-length peers must have completed an
    /// authenticated Sync before they count as stable.
    pub(crate) fn recovery_peers_ready(
        &self,
        local_length: u64,
        selected: Option<&BTreeSet<PeerId>>,
        selected_public_keys: Option<&BTreeSet<[u8; 32]>>,
    ) -> bool {
        let mut found = false;
        for (id, attached) in &self.peers {
            if !attached.opened || selected.is_some_and(|selected| !selected.contains(id)) {
                continue;
            }
            if selected_public_keys.is_some_and(|selected| {
                attached
                    .remote_public_key
                    .is_none_or(|key| !selected.contains(&key))
            }) {
                continue;
            }
            found = true;
            let peer = &attached.peer;
            if peer.remote_length > local_length {
                return false;
            }
            if peer.remote_length == 0 && !peer.remote_synced {
                return false;
            }
        }
        found
    }

    /// Associate the transport's authenticated Noise public key with an attached peer.
    /// Hypercore JS exposes this as `peer.remotePublicKey` and uses it to filter the
    /// process-global recovery peer allow-list.
    pub(crate) fn set_peer_remote_public_key(
        &mut self,
        id: PeerId,
        remote_public_key: [u8; 32],
    ) -> Result<(), HypercoreError> {
        self.peer_mut(id)?.remote_public_key = Some(remote_public_key);
        Ok(())
    }

    /// Whether an attached `update()` request still has a JS-visible reason to
    /// wait. Hypercore resolves an upgrade request to `false` once peer
    /// discovery is exhausted, opened peers are synced, no compatible upgrade
    /// is advertised, and no upgrade/reorg request is inflight.
    pub(crate) fn upgrade_may_progress(&self, core: &Hypercore, finding_peers: bool) -> bool {
        let opened = self
            .peers
            .values()
            .filter(|peer| peer.opened)
            .collect::<Vec<_>>();
        let opening = self.peers.values().filter(|peer| !peer.opened).count();

        if opening != 0 && opened.len() < 3 {
            return true;
        }
        if !self.had_peers && finding_peers {
            return true;
        }

        for peer in opened.iter().take(3) {
            if !peer.peer.remote_synced {
                return true;
            }
            if core.length() == 0 && peer.peer.remote_length > 0 {
                return true;
            }
            if peer.peer.remote_fork != core.fork() || peer.peer.remote_length <= core.length() {
                continue;
            }
            if peer.peer.remote_ack_length != core.length() {
                return true;
            }
            if peer.peer.remote_can_upgrade {
                return true;
            }
        }

        self.reorg_owner.is_some()
            || self
                .assigned
                .get(&PendingRequest::Upgrade)
                .is_some_and(|assignments| !assignments.is_empty())
    }

    fn upgrade_sync_frames(&mut self, core: &Hypercore) -> Vec<(PeerId, WireMessage)> {
        self.expire_downloading_linger();
        let downloading = self.is_downloading();
        let allow_push = self.is_allowing_push();
        self.peers
            .iter_mut()
            .filter_map(|(id, peer)| {
                if peer.paused || !peer.opened {
                    return None;
                }
                peer.peer
                    .sync(core, downloading, allow_push)
                    .map(|message| (*id, message))
            })
            .collect()
    }

    /// Mirror JS `replicator.onupgrade()` for a locally published head change.
    pub(crate) fn on_local_upgrade(&mut self, core: &Hypercore) -> Vec<(PeerId, WireMessage)> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .complete(PendingRequest::Upgrade);
        self.upgrade_sync_frames(core)
    }

    /// Mirror JS `replicator.onhave()` range publication policy.
    pub(crate) fn on_local_range(
        &mut self,
        core: &Hypercore,
        start: u64,
        length: u64,
        drop: bool,
    ) -> Vec<(PeerId, WireMessage)> {
        self.peers
            .iter_mut()
            .filter_map(|(id, peer)| {
                if peer.paused || !peer.opened {
                    return None;
                }
                peer.peer
                    .broadcast_range(core, start, length, drop, LAST_BLOCKS)
                    .map(|message| (*id, message))
            })
            .collect()
    }

    /// Mirror the default SessionState/Core truncation publication order:
    /// reset per-peer contiguous signalling, publish the dropped range, then
    /// advertise the new authenticated head.
    pub(crate) fn on_local_truncate(
        &mut self,
        core: &Hypercore,
        new_length: u64,
        truncated: u64,
    ) -> Vec<(PeerId, WireMessage)> {
        for peer in self.peers.values_mut() {
            peer.peer.on_local_truncate(new_length);
        }
        let mut outgoing = if truncated == 0 {
            Vec::new()
        } else {
            self.on_local_range(core, new_length, truncated, true)
        };
        outgoing.extend(self.on_local_upgrade(core));
        outgoing
    }

    fn should_apply_completed_reorg(&self) -> bool {
        self.options.eager_upgrade
            || self
                .requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .explicit(PendingRequest::Upgrade)
    }

    pub(crate) fn stage_completed_reorg(&mut self, batch: ReorgBatch) {
        let fork = batch.changeset.fork;
        self.reorg_owner = None;
        if self
            .pending_reorgs
            .range((fork.saturating_add(1))..)
            .next()
            .is_some()
        {
            return;
        }
        self.pending_reorgs
            .retain(|pending_fork, _| *pending_fork >= fork);
        self.pending_reorgs.insert(fork, batch);
    }

    async fn apply_reorg_batch(
        &mut self,
        core: &mut Hypercore,
        batch: ReorgBatch,
    ) -> Result<Option<(u64, u64)>, HypercoreError> {
        let new_length = batch.changeset.ancestors;
        let truncated = batch
            .changeset
            .original_tree_length
            .checked_sub(new_length)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "reorg ancestor exceeds original tree length".into(),
            })?;

        // JS clears all ForkRequests before Core.reorg() because their proof
        // nodes belong to the old tree. Do the same even if persistence fails.
        self.pending_reorgs.clear();
        self.reorg_owner = None;
        let applied = core.apply_reorg(batch).await?;
        if !applied {
            return Ok(None);
        }
        self.ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reset_after_reorg();
        Ok(Some((new_length, truncated)))
    }

    /// Apply the newest completed reorg that was deliberately left pending
    /// because eager upgrades were disabled and no UpgradeRequest existed.
    /// This mirrors Hypercore JS `Replicator.applyPendingReorg()`.
    pub(crate) async fn apply_pending_reorg(
        &mut self,
        core: &mut Hypercore,
    ) -> Result<Option<((u64, u64), Vec<(PeerId, WireMessage)>)>, HypercoreError> {
        let Some(fork) = self.pending_reorgs.keys().next_back().copied() else {
            return Ok(None);
        };
        let Some(batch) = self.pending_reorgs.remove(&fork) else {
            return Ok(None);
        };
        let Some(truncate) = self.apply_reorg_batch(core, batch).await? else {
            return Ok(None);
        };
        let outgoing = self.on_local_truncate(core, truncate.0, truncate.1);
        Ok(Some((truncate, outgoing)))
    }

    /// Attached peer ids in stable scheduler order.
    pub fn peer_ids(&self) -> Vec<PeerId> {
        self.peers
            .iter()
            .filter_map(|(id, peer)| peer.opened.then_some(*id))
            .collect()
    }

    /// Build Hypercore JS `recoverTreeNodeFromPeers()` request-0 probes for
    /// every opened peer. These are intentionally not allocated/tracked as
    /// ordinary requests: request id zero is the protocol's unsolicited
    /// conflict/repair channel.
    pub(crate) fn repair_tree_node_requests(
        &mut self,
        fork: u64,
        length: u64,
    ) -> Vec<(PeerId, WireMessage)> {
        // Hypercore JS makes this transition even when there are currently no peers.
        self.set_push_only(true);
        self.peers
            .iter()
            .filter_map(|(id, peer)| {
                peer.opened.then_some({
                    (
                        *id,
                        WireMessage::Request(WireRequest {
                            id: 0,
                            fork,
                            block: None,
                            hash: None,
                            seek: None,
                            upgrade: Some(RequestUpgrade { start: 0, length }),
                            manifest: false,
                            priority: 0,
                        }),
                    )
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn set_peer_invalid_requests_for_test(
        &mut self,
        id: PeerId,
        count: usize,
    ) -> Result<(), HypercoreError> {
        let peer = self.peer_mut(id)?;
        peer.peer.set_invalid_requests_for_test(count);
        peer.invalid_requests = count;
        Ok(())
    }

    /// Encode one extension frame through the addressed peer so repeated-name
    /// elision remains peer-local, exactly like Hypercore's Peer.extension().
    pub fn extension(
        &mut self,
        peer: PeerId,
        name: &str,
        message: Vec<u8>,
    ) -> Result<WireMessage, HypercoreError> {
        Ok(self.peer_mut(peer)?.peer.extension(name, message))
    }

    /// Reconcile and assign the current logical request set.
    pub(crate) async fn schedule(
        &mut self,
        core: &mut Hypercore,
    ) -> Result<Vec<(PeerId, WireMessage)>, HypercoreError> {
        if core.frozen() {
            return Ok(Vec::new());
        }
        let linger_expired = self.expire_downloading_linger();
        let mut outgoing = if linger_expired {
            self.upgrade_sync_frames(core)
        } else {
            Vec::new()
        };
        let pending = self.pending_requests(core)?;
        outgoing.extend(self.schedule_skipping(core, &pending).await?);
        Ok(outgoing)
    }

    /// Process one decoded peer message, service queued uploads, retire the
    /// matching high-level request, then schedule other pending work.
    pub async fn on_message(
        &mut self,
        core: &mut Hypercore,
        id: PeerId,
        message: WireMessage,
    ) -> Result<ReplicatorStep, HypercoreError> {
        let linger_expired = self.expire_downloading_linger();
        let was_downloading = self.is_downloading();
        let local_fork_before = core.fork();
        let received_block = match &message {
            WireMessage::Data(data) => data.block.as_ref().map(|block| block.index),
            _ => None,
        };
        let received_upgrade =
            matches!(&message, WireMessage::Data(data) if data.upgrade.is_some());
        let received_reorg =
            matches!(&message, WireMessage::Data(data) if data.fork > local_fork_before);
        let response_id = match &message {
            WireMessage::Data(data) if data.request != 0 => Some(data.request),
            WireMessage::NoData(no_data) if no_data.request != 0 => Some(no_data.request),
            _ => None,
        };
        let mut step = ReplicatorStep::default();
        if linger_expired {
            step.outgoing.extend(self.upgrade_sync_frames(core));
        }
        let (mut peer_step, uploads, invalid_uploads, reorg_in_progress) = {
            let peer = self.peer_mut(id)?;
            let peer_step = peer.peer.on_message(core, message).await?;
            if peer_step.conflict_cleared {
                peer.paused = false;
            }
            if peer_step
                .events
                .iter()
                .any(|event| matches!(event, PeerEvent::Conflict { .. }))
            {
                // Core.checkConflict freezes before this event in Hypercore JS.
                // Do not service queued uploads or schedule fresh work after the
                // authenticated conflict; SharedCore will publish the conflict
                // and close the whole family.
                for attached in self.peers.values_mut() {
                    attached.paused = true;
                }
                step.events = peer_step.events;
                return Ok(step);
            }
            let invalid_before = peer.peer.invalid_requests();
            let active = !peer.paused;
            let uploads = peer
                .peer
                .drain_uploads_active(core, MAX_RANGES, active)
                .await?;
            let invalid_after = peer.peer.invalid_requests();
            peer.invalid_requests = invalid_after;
            if uploads.2.as_ref().is_some() {
                peer.paused = true;
            }
            let reorg_in_progress = peer.peer.reorg_in_progress();
            (
                peer_step,
                uploads,
                invalid_after.saturating_sub(invalid_before),
                reorg_in_progress,
            )
        };
        let reorg_followups = if reorg_in_progress {
            peer_step
                .outgoing
                .iter()
                .filter_map(|message| match message {
                    WireMessage::Request(request) if request.id != 0 => Some(request.id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        self.invalid_requests = self.invalid_requests.saturating_add(invalid_uploads as u64);
        let (uploads, invalid_request_events, terminal_error) = uploads;
        peer_step.events.extend(invalid_request_events);
        if let Some(error) = terminal_error {
            step.events = peer_step.events;
            step.terminal_error = Some(error);
            return Ok(step);
        }
        let mut reorg_truncate = peer_step.reorg_truncate;
        if let Some(batch) = peer_step.completed_reorg.take() {
            if self.should_apply_completed_reorg() {
                reorg_truncate = self.apply_reorg_batch(core, batch).await?;
                if reorg_truncate.is_some() {
                    for event in &mut peer_step.events {
                        if let PeerEvent::Data { request, applied } = event
                            && response_id.is_none_or(|wire| *request == wire)
                        {
                            *applied = true;
                        }
                    }
                }
            } else {
                self.stage_completed_reorg(batch);
            }
        }
        step.reorg_truncate = reorg_truncate;
        step.repair = peer_step.repair;
        step.outgoing
            .extend(peer_step.outgoing.into_iter().map(|message| (id, message)));
        step.events = peer_step.events;
        step.outgoing
            .extend(uploads.into_iter().map(|message| (id, message)));
        if let Some((new_length, truncated)) = reorg_truncate {
            step.outgoing
                .extend(self.on_local_truncate(core, new_length, truncated));
        }

        // Peer owns the low-level proof cursor, while Replicator owns the
        // public upgrade request. Keep every follow-up reorg wire request under
        // that same logical owner so `update()` cannot resolve after only the
        // first proof fragment.
        if reorg_in_progress {
            self.reorg_owner = Some(id);
            let assignments = self.assigned.entry(PendingRequest::Upgrade).or_default();
            for wire in reorg_followups {
                let owners = self.by_wire.entry((id, wire)).or_default();
                if !owners.insert(PendingRequest::Upgrade) {
                    continue;
                }
                assignments.push(Assignment { peer: id, wire });
            }
        }

        // A matching Data frame is not a successful request by itself. Peer
        // validation can classify it as InvalidData/INVALID_REQUEST after proof
        // verification. Retire/retry only from the validated PeerEvent outcome.
        if let Some(wire) = response_id {
            let disposition = step.events.iter().find_map(|event| match event {
                PeerEvent::Data { request, applied } if *request == wire => {
                    Some((Ok(()), false, Some(*applied)))
                }
                PeerEvent::NoData { request, reason } if *request == wire => {
                    Some((Err(*reason), false, None))
                }
                PeerEvent::InvalidData { request, .. } if *request == wire => {
                    Some((Err(0), true, None))
                }
                _ => None,
            });
            if let Some((mut disposition, invalid_data, applied)) = disposition
                && let Some(requests) = self.by_wire.remove(&(id, wire))
            {
                // A higher-fork response that neither applied a reorg nor
                // established a reorg cursor is a neutral failed response, not
                // a completed update.
                if requests.contains(&PendingRequest::Upgrade)
                    && received_reorg
                    && applied == Some(false)
                    && !reorg_in_progress
                {
                    disposition = Err(0);
                }
                for request in requests {
                    let hold_reorg = request == PendingRequest::Upgrade && reorg_in_progress;
                    if let Some(assignments) = self.assigned.get_mut(&request) {
                        assignments
                            .retain(|assignment| assignment.peer != id || assignment.wire != wire);
                        if assignments.is_empty() {
                            self.assigned.remove(&request);
                        }
                    }

                    if let Err(reason) = disposition {
                        self.retries = self.retries.saturating_add(1);
                        if invalid_data {
                            self.invalid_data = self.invalid_data.saturating_add(1);
                            // Normal push mode tolerates occasional bad pushed
                            // data, but JS always pauses a peer whose reorg
                            // proof fails verification.
                            if (received_reorg || !self.options.allow_push)
                                && let Some(peer) = self.peers.get_mut(&id)
                            {
                                peer.paused = true;
                            }
                        } else if reason == INVALID_REQUEST {
                            self.backoffs = self.backoffs.saturating_add(1);
                            if let Some(peer) = self.peers.get_mut(&id) {
                                peer.backoffs = peer.backoffs.saturating_add(1);
                                if peer.backoffs >= MAX_BACKOFFS {
                                    peer.paused = true;
                                }
                            }
                        } else if reason == NOT_AVAILABLE {
                            self.not_available_backoffs =
                                self.not_available_backoffs.saturating_add(1);
                            if let Some(peer) = self.peers.get_mut(&id) {
                                peer.not_available_backoffs =
                                    peer.not_available_backoffs.saturating_add(1);
                                if peer.not_available_backoffs >= MAX_BACKOFFS {
                                    peer.paused = true;
                                }
                            }
                        }
                        continue;
                    }
                    if hold_reorg {
                        continue;
                    }

                    if request == PendingRequest::Upgrade && self.reorg_owner == Some(id) {
                        self.reorg_owner = None;
                    }
                    if let Some(assignments) = self.assigned.remove(&request) {
                        for assignment in assignments {
                            let key = (assignment.peer, assignment.wire);
                            let mut cancel = false;
                            if let Some(owners) = self.by_wire.get_mut(&key) {
                                owners.remove(&request);
                                cancel = owners.is_empty();
                            }
                            if cancel {
                                self.by_wire.remove(&key);
                                if let Some(peer) = self.peers.get_mut(&assignment.peer)
                                    && let Some(frame) = peer.peer.cancel(assignment.wire)
                                {
                                    step.outgoing.push((assignment.peer, frame));
                                }
                            }
                        }
                    }
                    self.requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .complete(request);
                }

                if disposition.is_ok() {
                    if let Some(index) = received_block
                        && core.has(index)
                    {
                        step.outgoing
                            .extend(self.on_local_range(core, index, 1, false));
                    }
                    if received_upgrade {
                        step.outgoing.extend(self.upgrade_sync_frames(core));
                    }
                }
            }
        }
        if was_downloading && !self.is_downloading() {
            step.outgoing.extend(self.upgrade_sync_frames(core));
        }
        Ok(step)
    }

    async fn schedule_skipping(
        &mut self,
        core: &mut Hypercore,
        pending: &[PendingRequest],
    ) -> Result<Vec<(PeerId, WireMessage)>, HypercoreError> {
        let pending_set = pending.iter().copied().collect::<BTreeSet<_>>();
        let released_wants = self
            .wanted
            .difference(&pending_set)
            .copied()
            .collect::<Vec<_>>();
        self.wanted.clone_from(&pending_set);
        let mut outgoing = Vec::new();
        for request in released_wants {
            for (peer_id, peer) in self.peers.iter_mut() {
                if !peer.opened {
                    continue;
                }
                outgoing.extend(
                    peer.peer
                        .clear_request_wants(request)
                        .into_iter()
                        .map(|message| (*peer_id, message)),
                );
            }
        }
        let stale = self
            .assigned
            .keys()
            .filter(|request| !pending_set.contains(request))
            .copied()
            .collect::<Vec<_>>();
        for request in stale {
            let Some(assignments) = self.assigned.remove(&request) else {
                continue;
            };
            for assignment in assignments {
                let key = (assignment.peer, assignment.wire);
                let mut cancel = false;
                if let Some(owners) = self.by_wire.get_mut(&key) {
                    owners.remove(&request);
                    cancel = owners.is_empty();
                }
                if cancel {
                    self.by_wire.remove(&key);
                    if let Some(peer) = self.peers.get_mut(&assignment.peer)
                        && let Some(frame) = peer.peer.cancel(assignment.wire)
                    {
                        outgoing.push((assignment.peer, frame));
                    }
                }
            }
        }

        // Seek scheduling must not request a hash for a block that already has
        // a block request inflight on another peer. JS checks its global block
        // tracker here, not just the current peer's pending-request table.
        let mut block_inflight = self
            .assigned
            .iter()
            .filter_map(|(request, assignments)| match request {
                PendingRequest::Get(index) if !assignments.is_empty() => Some(*index),
                _ => None,
            })
            .collect::<BTreeSet<_>>();

        let mut peer_ids = self
            .peers
            .iter()
            .filter_map(|(id, peer)| peer.opened.then_some(*id))
            .collect::<Vec<_>>();
        if peer_ids.is_empty() {
            return Ok(outgoing);
        }
        peer_ids.shuffle(&mut self.rng);
        let include_latest_block = self.options.always_latest_block
            || self
                .ranges
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .wants_latest_block();

        for request in pending.iter().copied() {
            if request == PendingRequest::Upgrade && self.reorg_owner.is_some() {
                continue;
            }
            if self.assigned.contains_key(&request) {
                continue;
            }
            if self.options.push_only {
                // JS only lets `force` bypass push-only suppression for block
                // requests. Seek, range and upgrade work remain disabled.
                let forced_block = matches!(request, PendingRequest::Get(_))
                    && self
                        .requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .forced(request);
                if !forced_block {
                    continue;
                }
            }
            let mut assigned = false;
            for peer_id in peer_ids.iter().copied() {
                let owned = self
                    .by_wire
                    .range((peer_id, 0)..=(peer_id, u64::MAX))
                    .count();
                let Some(peer) = self.peers.get_mut(&peer_id) else {
                    continue;
                };
                if !peer.opened || owned >= peer.max_inflight || peer.paused {
                    continue;
                }
                let block_priority = if matches!(request, PendingRequest::Get(_))
                    && self
                        .requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .explicit(request)
                {
                    1
                } else {
                    0
                };
                let auto_upgrade = request != PendingRequest::Upgrade
                    && pending_set.contains(&PendingRequest::Upgrade)
                    && !self.assigned.contains_key(&PendingRequest::Upgrade)
                    && self.reorg_owner.is_none();
                let event = request.event();
                let messages = peer
                    .peer
                    .request_event_batch(
                        core,
                        &event,
                        include_latest_block,
                        block_priority,
                        Some(&block_inflight),
                        auto_upgrade,
                        false,
                        Some(request),
                    )
                    .await?;
                let mut sent_request = false;
                for message in messages {
                    if let WireMessage::Request(wire_request) = &message {
                        let wire_id = wire_request.id;
                        self.assigned.entry(request).or_default().push(Assignment {
                            peer: peer_id,
                            wire: wire_id,
                        });
                        let owners = self.by_wire.entry((peer_id, wire_id)).or_default();
                        owners.insert(request);
                        if request != PendingRequest::Upgrade
                            && wire_request.upgrade.is_some()
                            && pending_set.contains(&PendingRequest::Upgrade)
                            && owners.insert(PendingRequest::Upgrade)
                        {
                            self.assigned
                                .entry(PendingRequest::Upgrade)
                                .or_default()
                                .push(Assignment {
                                    peer: peer_id,
                                    wire: wire_id,
                                });
                        }
                        sent_request = true;
                    }
                    outgoing.push((peer_id, message));
                }
                if sent_request {
                    if let PendingRequest::Get(index) = request {
                        block_inflight.insert(index);
                    }
                    assigned = true;
                    break;
                }
            }
            if assigned {
                // RandomIterator requeues productive peers. Re-shuffling here
                // gives the next logical request a fresh peer order instead of
                // pinning a long burst to one deterministic peer rotation.
                peer_ids.shuffle(&mut self.rng);
            }
        }
        // Hypercore JS permits up to three concurrent block inflights. Its
        // HotswapQueue is consumed once per peer, with 48 eligible yields for
        // one-owner blocks and 32 for two-owner blocks. Same-peer entries are
        // skipped without consuming that budget. Hotswaps also intentionally
        // bypass remoteUploading, unlike ordinary request selection.
        let hotswap = self
            .assigned
            .iter()
            .filter_map(|(request, assignments)| match request {
                PendingRequest::Get(_) if !assignments.is_empty() && assignments.len() < 3 => {
                    Some((
                        assignments.len(),
                        *request,
                        assignments
                            .iter()
                            .map(|assignment| assignment.peer)
                            .collect::<BTreeSet<_>>(),
                    ))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut one_inflight = hotswap
            .iter()
            .filter(|entry| entry.0 == 1)
            .cloned()
            .collect::<Vec<_>>();
        let mut two_inflight = hotswap
            .iter()
            .filter(|entry| entry.0 == 2)
            .cloned()
            .collect::<Vec<_>>();
        peer_ids.shuffle(&mut self.rng);
        'candidate: for candidate_id in peer_ids.iter().copied() {
            let Some(candidate) = self.peers.get(&candidate_id) else {
                continue;
            };
            let mut owned = self
                .by_wire
                .range((candidate_id, 0)..=(candidate_id, u64::MAX))
                .count();
            // JS compares integer inflight against a possibly half-integer
            // limit. Integer admission therefore behaves as ceil(inf / 2).
            let max_hotswaps = 16usize.max(candidate.max_inflight.div_ceil(2));
            if !candidate.opened || candidate.paused || owned >= max_hotswaps {
                continue;
            }

            one_inflight.shuffle(&mut self.rng);
            two_inflight.shuffle(&mut self.rng);
            for (queue, ticks) in [(&one_inflight, 48usize), (&two_inflight, 32usize)] {
                let mut yielded = 0usize;
                for (_, request, snapshot_owners) in queue.iter() {
                    if owned >= max_hotswaps || yielded >= ticks {
                        break;
                    }

                    let Some(assignments) = self.assigned.get(request) else {
                        continue;
                    };
                    if assignments.is_empty() || assignments.len() >= 3 {
                        continue;
                    }
                    // A peer that already owns this block is skipped without
                    // consuming a HotswapQueue tick.
                    if snapshot_owners.contains(&candidate_id)
                        || assignments
                            .iter()
                            .any(|assignment| assignment.peer == candidate_id)
                    {
                        continue;
                    }
                    yielded += 1;

                    let block_priority = if self
                        .requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .explicit(*request)
                    {
                        1
                    } else {
                        0
                    };
                    let auto_upgrade = pending_set.contains(&PendingRequest::Upgrade)
                        && !self.assigned.contains_key(&PendingRequest::Upgrade)
                        && self.reorg_owner.is_none();
                    let event = request.event();
                    let Some(candidate) = self.peers.get_mut(&candidate_id) else {
                        continue 'candidate;
                    };
                    let messages = candidate
                        .peer
                        .request_event_batch(
                            core,
                            &event,
                            include_latest_block,
                            block_priority,
                            Some(&block_inflight),
                            auto_upgrade,
                            true,
                            Some(*request),
                        )
                        .await?;
                    for message in messages {
                        if let WireMessage::Request(wire_request) = &message {
                            let wire = wire_request.id;
                            self.assigned.entry(*request).or_default().push(Assignment {
                                peer: candidate_id,
                                wire,
                            });
                            let owners = self.by_wire.entry((candidate_id, wire)).or_default();
                            owners.insert(*request);
                            if wire_request.upgrade.is_some()
                                && pending_set.contains(&PendingRequest::Upgrade)
                                && owners.insert(PendingRequest::Upgrade)
                            {
                                self.assigned
                                    .entry(PendingRequest::Upgrade)
                                    .or_default()
                                    .push(Assignment {
                                        peer: candidate_id,
                                        wire,
                                    });
                            }
                            self.hotswaps = self.hotswaps.saturating_add(1);
                            owned += 1;
                        }
                        outgoing.push((candidate_id, message));
                    }
                }
            }
        }

        Ok(outgoing)
    }

    fn peer_mut(&mut self, id: PeerId) -> Result<&mut AttachedPeer, HypercoreError> {
        self.peers
            .get_mut(&id)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: format!("Unknown replication peer {id}"),
            })
    }

    fn refresh_inflight_limits(&mut self) {
        let min = self.options.min_inflight;
        let max = self.options.max_inflight;
        let peers = self.peers.values().filter(|peer| peer.opened).count();
        for peer in self.peers.values_mut() {
            peer.max_inflight = max_inflight(min, max, peer.udx, peer.rtt_ms, peers);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_inflight_matches_hypercore_transport_scaling() {
        assert_eq!(max_inflight(16, 512, false, 1, 1), 48);
        assert_eq!(max_inflight(16, 40, false, 500, 1), 40);
        assert_eq!(max_inflight(16, 512, true, 25, 1), 16);
        assert_eq!(max_inflight(16, 512, true, 100, 1), 32);
        assert_eq!(max_inflight(16, 512, true, 100, 4), 16);
        assert_eq!(max_inflight(16, 512, true, 200, 4), 32);
        assert_eq!(max_inflight(16, 8, false, 1, 1), 8);
        assert_eq!(max_inflight(0, 512, false, 1, 1), 0);
    }

    #[test]
    fn runtime_inflight_range_is_stored_verbatim() {
        let mut replicator = Replicator::with_seed(ReplicatorOptions::default(), 1);
        replicator.set_inflight_range(32, 7);
        assert_eq!(replicator.options.min_inflight, 32);
        assert_eq!(replicator.options.max_inflight, 7);
    }

    #[test]
    fn small_wants_mode_is_configurable_before_peer_attachment() {
        let mut replicator = Replicator::with_seed(ReplicatorOptions::default(), 1);
        replicator.set_small_wants(true).unwrap();
        assert_eq!(replicator.small_wants, Some(true));
        replicator.set_small_wants(false).unwrap();
        assert_eq!(replicator.small_wants, Some(false));
    }

    #[test]
    fn recovery_peer_barrier_matches_javascript_rules() {
        let mut replicator = Replicator::with_seed(ReplicatorOptions::default(), 1);
        let peer = Peer::new(false, [0; 64]);
        let mut attached = AttachedPeer::new(peer, DEFAULT_MIN_INFLIGHT);
        attached.opened = true;
        replicator.peers.insert(7, attached);

        assert!(!replicator.recovery_peers_ready(4, None, None));
        replicator.peers.get_mut(&7).unwrap().peer.remote_synced = true;
        assert!(replicator.recovery_peers_ready(4, None, None));

        replicator.peers.get_mut(&7).unwrap().peer.remote_length = 5;
        assert!(!replicator.recovery_peers_ready(4, None, None));
        replicator.peers.get_mut(&7).unwrap().peer.remote_length = 4;
        assert!(replicator.recovery_peers_ready(4, None, None));

        let selected = BTreeSet::from([8]);
        assert!(!replicator.recovery_peers_ready(4, Some(&selected), None));
        let selected = BTreeSet::from([7]);
        assert!(replicator.recovery_peers_ready(4, Some(&selected), None));

        let selected_public_keys = BTreeSet::from([[0x11; 32]]);
        assert!(!replicator.recovery_peers_ready(4, None, Some(&selected_public_keys)));
        replicator
            .set_peer_remote_public_key(7, [0x11; 32])
            .unwrap();
        assert!(replicator.recovery_peers_ready(4, None, Some(&selected_public_keys)));
        let other_public_keys = BTreeSet::from([[0x22; 32]]);
        assert!(!replicator.recovery_peers_ready(4, None, Some(&other_public_keys)));
    }

    #[test]
    fn repair_requests_match_javascript_request_zero_fanout_and_push_only() {
        let mut replicator = Replicator::with_seed(ReplicatorOptions::default(), 1);

        let mut first = AttachedPeer::new(Peer::new(false, [1; 64]), DEFAULT_MIN_INFLIGHT);
        first.opened = true;
        replicator.peers.insert(7, first);

        let mut second = AttachedPeer::new(Peer::new(true, [2; 64]), DEFAULT_MIN_INFLIGHT);
        second.opened = true;
        replicator.peers.insert(9, second);

        // Attached but not channel-open peers are not part of Replicator.peers in JS.
        replicator.peers.insert(
            11,
            AttachedPeer::new(Peer::new(false, [3; 64]), DEFAULT_MIN_INFLIGHT),
        );

        let requests = replicator.repair_tree_node_requests(7, 23);
        assert!(replicator.options.push_only);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, 7);
        assert_eq!(requests[1].0, 9);
        for (_, message) in requests {
            let WireMessage::Request(request) = message else {
                panic!("repair probe must be a request");
            };
            assert_eq!(request.id, 0);
            assert_eq!(request.fork, 7);
            assert_eq!(request.block, None);
            assert_eq!(request.hash, None);
            assert_eq!(request.seek, None);
            assert_eq!(
                request.upgrade,
                Some(RequestUpgrade {
                    start: 0,
                    length: 23,
                })
            );
            assert!(!request.manifest);
            assert_eq!(request.priority, 0);
        }
    }

    #[test]
    fn repair_request_without_peers_still_enters_push_only() {
        let mut replicator = Replicator::with_seed(ReplicatorOptions::default(), 1);
        assert!(replicator.repair_tree_node_requests(3, 5).is_empty());
        assert!(replicator.options.push_only);
    }

    #[test]
    fn repair_completion_only_clears_push_only_after_success() {
        let mut replicator = Replicator::with_seed(
            ReplicatorOptions {
                push_only: true,
                ..ReplicatorOptions::default()
            },
            1,
        );

        replicator.finish_repair(false);
        assert!(replicator.options.push_only);
        replicator.finish_repair(true);
        assert!(!replicator.options.push_only);
    }

    #[test]
    fn default_downloading_linger_matches_js_range() {
        let replicator = Replicator::with_seed(ReplicatorOptions::default(), 1);
        assert!((20_000..40_000).contains(&replicator.not_downloading_linger_ms));

        let explicit = Replicator::with_seed(
            ReplicatorOptions {
                not_downloading_linger_ms: Some(0),
                ..ReplicatorOptions::default()
            },
            1,
        );
        assert_eq!(explicit.not_downloading_linger_ms, 0);
    }

    #[test]
    fn range_frames_reset_after_reorg_like_javascript() {
        let mut ranges = RangeRegistry::default();
        let id = ranges.attach(5, Some(12), true, None);
        let range = ranges.ranges.get_mut(&id).expect("range");
        range.start = 8;
        range.end = Some(10);

        ranges.reset_after_reorg();
        let range = ranges.ranges.get(&id).expect("range");
        assert_eq!(range.start, 5);
        assert_eq!(range.end, Some(12));
    }

    #[test]
    fn completed_reorg_apply_policy_matches_eager_or_explicit_upgrade() {
        let non_eager = Replicator::with_seed(
            ReplicatorOptions {
                eager_upgrade: false,
                ..ReplicatorOptions::default()
            },
            1,
        );
        assert!(!non_eager.should_apply_completed_reorg());

        let request = non_eager.request_upgrade();
        assert!(non_eager.should_apply_completed_reorg());
        drop(request);
        assert!(!non_eager.should_apply_completed_reorg());

        let eager = Replicator::with_seed(ReplicatorOptions::default(), 1);
        assert!(eager.should_apply_completed_reorg());
    }

    #[async_std::test]
    async fn pending_reorg_applies_only_when_explicitly_driven() -> Result<(), HypercoreError> {
        use crate::messages::RequestBlock;
        use crate::{HypercoreBuilder, PartialKeypair, Storage, generate_signing_key};

        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = HypercoreBuilder::new(Storage::new_memory().await?)
            .key_pair(key_pair.clone())
            .build()
            .await?;
        let mut remote = HypercoreBuilder::new(Storage::new_memory().await?)
            .key_pair(key_pair)
            .build()
            .await?;
        for index in 0..5 {
            let value = format!("#{index}");
            local.append(value.as_bytes()).await?;
            remote.append(value.as_bytes()).await?;
        }
        remote.truncate(4).await?;
        remote.append(b"different").await?;

        let initial = remote
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: remote.length(),
                }),
                true,
            )
            .await?
            .expect("fork proof");
        let mut batch = local.verify_reorg(&initial).await?;
        while let Some(want) = batch.want {
            let proof = remote
                .create_proof(
                    None,
                    Some(RequestBlock {
                        index: 2 * want.start,
                        nodes: want.nodes,
                    }),
                    None,
                    None,
                )
                .await?
                .expect("reorg hash proof");
            assert!(local.update_reorg(&mut batch, &proof).await?);
        }
        assert!(batch.finished());

        let mut replicator = Replicator::with_seed(
            ReplicatorOptions {
                eager_upgrade: false,
                ..ReplicatorOptions::default()
            },
            1,
        );
        replicator.stage_completed_reorg(batch);
        assert_eq!((local.fork(), local.length()), (0, 5));
        assert_eq!(replicator.pending_reorgs.len(), 1);

        let applied = replicator
            .apply_pending_reorg(&mut local)
            .await?
            .expect("pending reorg");
        assert_eq!(applied.0, (4, 1));
        assert_eq!((local.fork(), local.length()), (1, 5));
        assert!(replicator.pending_reorgs.is_empty());
        Ok(())
    }

    #[test]
    fn staged_reorg_keeps_newest_verified_fork() {
        fn batch(fork: u64) -> ReorgBatch {
            let mut changeset = crate::tree::MerkleTreeChangeset::new(4, 0, fork, Vec::new());
            changeset.original_tree_length = 4;
            changeset.ancestors = 2;
            ReorgBatch {
                changeset,
                diff: None,
                want: None,
            }
        }

        let mut replicator = Replicator::with_seed(
            ReplicatorOptions {
                eager_upgrade: false,
                ..ReplicatorOptions::default()
            },
            1,
        );
        replicator.stage_completed_reorg(batch(2));
        replicator.stage_completed_reorg(batch(1));
        assert_eq!(
            replicator
                .pending_reorgs
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![2]
        );
        replicator.stage_completed_reorg(batch(3));
        assert_eq!(
            replicator
                .pending_reorgs
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn seeks_are_unique_and_keep_identity_when_the_span_moves() {
        let mut requests = RequestRegistry::default();
        let first = requests.attach_seek(42, 8, 0, 16, false);
        let second = requests.attach_seek(42, 8, 0, 16, false);
        assert_ne!(first, second);

        let moved = requests.update_seek(first, 8, 24).expect("live seek");
        assert!(matches!(
            (first, moved),
            (
                PendingRequest::Seek { id: before, bytes: 42, padding: 8, .. },
                PendingRequest::Seek { id: after, bytes: 42, padding: 8, start: 8, end: 24 }
            ) if before == after
        ));
        assert!(!requests.pending.contains_key(&first));
        assert!(requests.pending.contains_key(&moved));
        assert!(requests.pending.contains_key(&second));
    }
}
