//! Stateful Hypercore 11 replication peer logic.
//!
//! This layer is deliberately transport agnostic: feed decoded [`WireMessage`]s
//! into [`Peer::on_message`] and send the returned messages on the same Protomux
//! channel. SecretStream/Protomux I/O therefore never owns Merkle or request
//! state, keeping the hot core free of extra reference-counted wrappers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use futures_timer::Delay;
use rand::{RngExt, SeedableRng, rngs::StdRng};

use crate::core::ConflictCheck;
use crate::crypto::replicate_capability;
use crate::messages::{
    Proof, RequestBlock, RequestSeek, RequestUpgrade, WireCancel, WireExtension, WireHandshake,
    WireNoData, WireRange, WireRequest, WireSync, WireWant,
};
use crate::tree::{MAX_TREE_INDEX, ReorgBatch};
use crate::{Hypercore, HypercoreError};

use super::{Event, events::PendingRequest, wants::LocalWants, wire::WireMessage};

/// `noData` reason used when requested data is unavailable.
pub const NOT_AVAILABLE: u64 = 1;
/// `noData` reason used for malformed or unsupported requests.
pub const INVALID_REQUEST: u64 = 2;
const MAX_INVALID_REQUESTS: usize = 64;

/// Observations returned to the application while processing peer messages.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "replication events stay inline to avoid heap allocation on the message hot path"
)]
pub enum PeerEvent {
    /// Remote synchronization state changed.
    Sync,
    /// A requested proof was authenticated and committed locally.
    Data {
        /// Request identifier associated with the proof.
        request: u64,
        /// Whether the proof changed local state.
        applied: bool,
    },
    /// A request could not be satisfied by the remote.
    NoData {
        /// Request identifier that could not be satisfied.
        request: u64,
        /// Hypercore no-data reason code.
        reason: u64,
    },
    /// A signed same-fork head conflicts with local authenticated history.
    Conflict {
        /// Conflicting authenticated length.
        length: u64,
        /// Fork on which the conflict was detected.
        fork: u64,
        /// Authenticated remote proof that established the conflict.
        proof: Proof,
    },
    /// Remote proof data failed protocol/authentication verification.
    InvalidData {
        /// Request identifier associated with the invalid proof.
        request: u64,
        /// Verification error description.
        error: String,
    },
    /// Remote sent a malformed or unsupported request.
    InvalidRequest {
        /// The offending wire request, after the same push-range normalization
        /// Hypercore JS applies before proof construction.
        request: WireRequest,
        /// Validation error description.
        error: String,
    },
    /// Legacy Hypercore extension message.
    Extension(WireExtension),
}

/// Result of processing one incoming wire message.
#[derive(Debug, Default)]
pub struct PeerStep {
    /// Wire messages that should be sent to the remote peer.
    pub outgoing: Vec<WireMessage>,
    /// Application-visible observations produced by this step.
    pub events: Vec<PeerEvent>,
    /// A request-0 conflict proof authenticated the current fork without a
    /// conflict. Hypercore JS clears the peer pause in this exact case.
    pub(crate) conflict_cleared: bool,
    /// Authenticated request-0 proof that needs local Merkle repair.
    pub(crate) repair: Option<Proof>,
    /// Completed authenticated reorg batch handed to Replicator for the
    /// Hypercore JS eager-vs-pending apply decision. Standalone Peer users
    /// retain the historical immediate-apply behavior.
    pub(crate) completed_reorg: Option<ReorgBatch>,
    /// A completed remote reorg truncated this local default tree from the
    /// common ancestor through the previous tree length. Standalone Peer users
    /// still populate this when immediate application is enabled.
    pub(crate) reorg_truncate: Option<(u64, u64)>,
}

/// Non-overlapping half-open intervals representing remote block availability.
#[derive(Debug, Clone, Default)]
pub struct RemoteAvailability {
    ranges: BTreeMap<u64, u64>,
}

const MAX_REMOTE_WANT_BATCHES: usize = 4;
const MAX_REMOTE_WANT_RANGE: u64 = 8 * 256 * 1024;
const MIN_REMOTE_WANT_RANGE: u64 = 32;
const MAX_REMOTE_WANTS: usize = 512;
const MAX_REMOTE_ANY_WANTS: usize = 16;

#[derive(Debug, Clone)]
struct RemoteWantBatch {
    length: u64,
    ranges: HashSet<u64>,
}

/// Remote want subscription set, matching `lib/wants.js::RemoteWants`.
#[derive(Debug, Clone, Default)]
struct RemoteWants {
    any: Option<Vec<WireWant>>,
    all: bool,
    size: usize,
    batches: Vec<RemoteWantBatch>,
}

impl RemoteWants {
    fn has_any(&self, start: u64, length: u64) -> bool {
        let Some(any) = self.any.as_ref() else {
            return self.all;
        };
        let Some(e) = start.checked_add(length) else {
            return self.all;
        };
        for range in any {
            let Some(end) = range.start.checked_add(range.length) else {
                continue;
            };
            if range.start <= start && start < end {
                return true;
            }
            if range.start < e && e <= end {
                return true;
            }
        }
        self.all
    }

    fn has_range(&self, start: u64, length: u64) -> bool {
        if self.any.is_some() && self.has_any(start, length) {
            return true;
        }
        if length == 1 {
            return self.has(start);
        }

        let smallest = self.batches.iter().map(|batch| batch.length).min();
        let Some(smallest) = smallest else {
            return self.all;
        };
        let r = start & (smallest - 1);
        let Some(end) = start.checked_add(length) else {
            return self.all;
        };
        let mut max = 3usize;
        let mut i = start - r;
        while i < end {
            if max == 0 {
                return true;
            }
            max -= 1;
            if self.has(i) {
                return true;
            }
            let Some(next) = i.checked_add(smallest) else {
                break;
            };
            i = next;
        }
        self.all
    }

    fn has(&self, index: u64) -> bool {
        for batch in &self.batches {
            let block = (index - (index & (batch.length - 1))) / batch.length;
            if batch.ranges.contains(&block) {
                return true;
            }
        }
        self.all
    }

    fn add(&mut self, range: WireWant) -> bool {
        if range.any {
            let any = self.any.get_or_insert_with(Vec::new);
            if any.len() < MAX_REMOTE_ANY_WANTS {
                any.push(range);
            } else {
                self.all = true;
            }
            return true;
        }

        if range.length > MAX_REMOTE_WANT_RANGE {
            return false;
        }
        if !valid_remote_want_batch(range) {
            self.all = true;
            return true;
        }
        if self.size >= MAX_REMOTE_WANTS {
            self.all = true;
            return true;
        }

        if let Some(batch) = self
            .batches
            .iter_mut()
            .find(|batch| batch.length == range.length)
        {
            batch.ranges.insert(range.start / range.length);
            // JS increments `size` even for duplicate wants. Preserve that limit behavior.
            self.size += 1;
            return true;
        }

        if self.batches.len() >= MAX_REMOTE_WANT_BATCHES {
            self.all = true;
            return true;
        }

        let mut ranges = HashSet::new();
        ranges.insert(range.start / range.length);
        self.batches.push(RemoteWantBatch {
            length: range.length,
            ranges,
        });
        self.size += 1;
        true
    }

    fn remove(&mut self, range: WireWant) -> bool {
        if range.any {
            let Some(any) = self.any.as_mut() else {
                return false;
            };
            let Some(index) = any
                .iter()
                .position(|a| a.start == range.start && a.length == range.length)
            else {
                return false;
            };
            any.swap_remove(index);
            return true;
        }

        if !valid_remote_want_batch(range) {
            return false;
        }
        let Some(index) = self
            .batches
            .iter()
            .position(|batch| batch.length == range.length)
        else {
            return false;
        };
        let block = range.start / range.length;
        let removed = self.batches[index].ranges.remove(&block);
        if removed {
            self.size -= 1;
        }
        if self.batches[index].ranges.is_empty() {
            self.batches.swap_remove(index);
        }
        true
    }
}

#[inline]
fn valid_remote_want_batch(range: WireWant) -> bool {
    range.length >= MIN_REMOTE_WANT_RANGE
        && range.length <= MAX_REMOTE_WANT_RANGE
        && range.length.is_power_of_two()
        && range.start & (range.length - 1) == 0
}

impl RemoteAvailability {
    /// Return whether the remote advertises `index` as available.
    pub fn has(&self, index: u64) -> bool {
        self.ranges
            .range(..=index)
            .next_back()
            .is_some_and(|(&start, &end)| start <= index && index < end)
    }

    /// Add a half-open available range, merging adjacent intervals.
    pub fn add(&mut self, start: u64, length: u64) {
        if length == 0 {
            return;
        }
        let mut start = start;
        let Some(mut end) = start.checked_add(length) else {
            return;
        };

        if let Some((&s, &e)) = self.ranges.range(..=start).next_back()
            && e >= start
        {
            start = s;
            end = end.max(e);
            self.ranges.remove(&s);
        }

        while let Some((&s, &e)) = self.ranges.range(start..).next() {
            if s > end {
                break;
            }
            end = end.max(e);
            self.ranges.remove(&s);
        }
        self.ranges.insert(start, end);
    }

    /// Remove a half-open available range.
    pub fn remove(&mut self, start: u64, length: u64) {
        if length == 0 {
            return;
        }
        let Some(end) = start.checked_add(length) else {
            return;
        };
        let overlaps: Vec<(u64, u64)> = self
            .ranges
            .range(..end)
            .filter_map(|(&s, &e)| (e > start).then_some((s, e)))
            .collect();
        for (s, e) in overlaps {
            self.ranges.remove(&s);
            if s < start {
                self.ranges.insert(s, start);
            }
            if e > end {
                self.ranges.insert(end, e);
            }
        }
    }

    /// Find the first advertised block in `[start, end)`.
    pub fn first_present(&self, start: u64, end: u64) -> Option<u64> {
        if start >= end {
            return None;
        }
        if self.has(start) {
            return Some(start);
        }
        self.ranges.range(start..end).next().map(|(&s, _)| s)
    }

    /// Return the contiguous remote prefix represented by sparse intervals.
    pub fn contiguous_length(&self) -> u64 {
        self.ranges.get(&0).copied().unwrap_or(0)
    }

    /// Return the first missing block at or after `start`.
    pub fn first_missing(&self, start: u64) -> u64 {
        self.ranges
            .range(..=start)
            .next_back()
            .map_or(start, |(&range_start, &end)| {
                if range_start <= start && start < end {
                    end
                } else {
                    start
                }
            })
    }

    /// Whether every block in `[start, end)` is advertised by sparse ranges.
    pub fn has_range(&self, mut start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        while start < end {
            let Some((&range_start, &range_end)) = self.ranges.range(..=start).next_back() else {
                return false;
            };
            if range_start > start || range_end <= start {
                return false;
            }
            start = range_end;
        }
        true
    }

    /// Replace the covered range with an authoritative wire bitfield.
    pub fn insert_bitfield(&mut self, start: u64, words: &[u32]) {
        // A bitfield message is authoritative for its covered range.
        let Some(len) = u64::try_from(words.len())
            .ok()
            .and_then(|len| len.checked_mul(32))
        else {
            return;
        };
        self.remove(start, len);
        let mut run = None;
        for (word_i, &word) in words.iter().enumerate() {
            for bit in 0..32u64 {
                let Some(index) = (word_i as u64)
                    .checked_mul(32)
                    .and_then(|offset| offset.checked_add(bit))
                    .and_then(|offset| start.checked_add(offset))
                else {
                    if let Some(s) = run {
                        self.add(s, u64::MAX - s);
                    }
                    return;
                };
                let set = word & (1u32 << bit) != 0;
                match (run, set) {
                    (None, true) => run = Some(index),
                    (Some(s), false) => {
                        self.add(s, index - s);
                        run = None;
                    }
                    _ => {}
                }
            }
        }
        if let Some(s) = run
            && let Some(end) = start.checked_add(len)
        {
            self.add(s, end - s);
        }
    }
}

#[derive(Debug, Clone)]
struct Pending {
    roundtrip_tick: u64,
    fork: u64,
    block: Option<RequestBlock>,
    hash: Option<RequestBlock>,
    seek: Option<RequestSeek>,
    upgrade: Option<RequestUpgrade>,
    manifest: bool,
}

/// State for one `hypercore/alpha` Protomux channel.
#[derive(Debug)]
pub struct Peer {
    is_initiator: bool,
    handshake_hash: [u8; 64],
    next_request: u64,
    free_requests: Vec<u64>,
    cancelled_requests: VecDeque<(u64, u64)>,
    roundtrip_tick: u64,
    pending: HashMap<u64, Pending>,
    remote_requests: HashMap<u64, WireRequest>,
    receiver_priority: Vec<WireRequest>,
    receiver_queue: VecDeque<WireRequest>,
    rng: StdRng,
    invalid_requests: usize,
    /// Latest fork advertised by the remote peer.
    pub remote_fork: u64,
    /// Latest length advertised by the remote peer.
    pub remote_length: u64,
    /// Local length acknowledged by the remote peer.
    pub remote_ack_length: u64,
    /// Whether the remote reports it can upgrade our acknowledged state.
    pub remote_can_upgrade: bool,
    /// Whether the remote currently accepts upload requests.
    pub remote_uploading: bool,
    /// Whether an authenticated Sync has been received after channel open.
    pub remote_synced: bool,
    /// Whether the remote currently requests/downloads data.
    pub remote_downloading: bool,
    /// Whether the remote already has this core manifest.
    pub remote_has_manifest: bool,
    /// Whether the remote accepts unsolicited proof pushes.
    pub remote_allow_push: bool,
    /// Whether the remote handshake advertises seek requests.
    pub remote_seeks: bool,
    remote_contiguous_length: u64,
    /// Whether this local session accepts unsolicited proof pushes.
    pub allow_push: bool,
    /// Whether compatible newer remote heads are requested eagerly.
    eager_upgrade: bool,
    /// Whether remote higher forks may trigger reorg handling.
    allow_fork: bool,
    /// Whether our current tree can be upgraded from the remote's acknowledged prefix.
    can_upgrade: bool,
    /// Latest remote prefix proven upgrade-compatible with our current local fork.
    last_upgradable_length: u64,
    last_upgradable_fork: u64,
    /// Sparse block availability learned from the remote peer.
    pub availability: RemoteAvailability,
    /// Local block-interest subscriptions advertised to this peer.
    wants: LocalWants,
    /// Stable, collision-free handle ids used by LocalWants for logical
    /// high-level requests. JS stores the request object itself in each Want;
    /// mapping the full PendingRequest identity avoids lossy seek hashes.
    next_want_handle: u64,
    want_handles: BTreeMap<PendingRequest, u64>,
    remote_wants: RemoteWants,
    fully_downloaded_signaled: u64,
    pushed_length: u64,
    reorg: Option<ReorgBatch>,
    defer_reorg_apply: bool,
    last_extension_sent: String,
    last_extension_recv: String,
}

impl Peer {
    /// Create state for one Hypercore replication channel.
    pub fn new(is_initiator: bool, handshake_hash: [u8; 64]) -> Self {
        Self::new_with_small_wants(
            is_initiator,
            handshake_hash,
            crate::replication::wants::default_small_wants(),
        )
    }

    pub(crate) fn new_with_small_wants(
        is_initiator: bool,
        handshake_hash: [u8; 64],
        small_wants: bool,
    ) -> Self {
        Self {
            is_initiator,
            handshake_hash,
            next_request: 1,
            free_requests: Vec::new(),
            cancelled_requests: VecDeque::new(),
            roundtrip_tick: 0,
            pending: HashMap::new(),
            remote_requests: HashMap::new(),
            receiver_priority: Vec::new(),
            receiver_queue: VecDeque::new(),
            rng: StdRng::from_rng(&mut rand::rng()),
            invalid_requests: 0,
            remote_fork: 0,
            remote_length: 0,
            remote_ack_length: 0,
            remote_can_upgrade: false,
            remote_uploading: true,
            remote_synced: false,
            remote_downloading: true,
            remote_has_manifest: false,
            remote_allow_push: false,
            remote_seeks: false,
            remote_contiguous_length: 0,
            allow_push: false,
            eager_upgrade: true,
            allow_fork: true,
            can_upgrade: true,
            last_upgradable_length: 0,
            last_upgradable_fork: 0,
            availability: RemoteAvailability::default(),
            wants: LocalWants::new(small_wants),
            next_want_handle: 1,
            want_handles: BTreeMap::new(),
            remote_wants: RemoteWants::default(),
            fully_downloaded_signaled: 0,
            pushed_length: 0,
            reorg: None,
            defer_reorg_apply: false,
            last_extension_sent: String::new(),
            last_extension_recv: String::new(),
        }
    }

    /// Configure automatic upgrade and reorg policy for this channel.
    pub fn set_upgrade_policy(&mut self, eager_upgrade: bool, allow_fork: bool) {
        self.eager_upgrade = eager_upgrade;
        self.allow_fork = allow_fork;
    }

    /// Let Replicator own the final eager-vs-pending reorg application decision.
    pub(crate) fn defer_reorg_apply(&mut self, defer: bool) {
        self.defer_reorg_apply = defer;
    }

    /// Contiguous remote prefix after applying authoritative bitfield corrections.
    pub fn remote_contiguous_length(&self) -> u64 {
        self.availability
            .first_missing(self.remote_contiguous_length)
    }

    #[inline]
    pub(crate) fn remote_has_block(&self, index: u64) -> bool {
        index < self.remote_contiguous_length || self.availability.has(index)
    }

    pub(crate) fn first_remote_present(&self, start: u64, end: u64) -> Option<u64> {
        if start >= end {
            return None;
        }
        if start < self.remote_contiguous_length {
            return Some(start);
        }
        self.availability.first_present(start, end)
    }

    fn remote_has_range(&self, mut start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        if start < self.remote_contiguous_length {
            start = self.remote_contiguous_length.min(end);
        }
        self.availability.has_range(start, end)
    }

    pub(crate) fn broadcast_range(
        &mut self,
        core: &Hypercore,
        mut start: u64,
        mut length: u64,
        drop: bool,
        last_blocks: u64,
    ) -> Option<WireMessage> {
        if length == 0 {
            return None;
        }
        let fully_contiguous = core.contiguous_length() == core.length();
        let start_with_tail = start.checked_add(last_blocks)?;
        if start_with_tail < core.length()
            && !drop
            && !fully_contiguous
            && !self.remote_wants.has_range(start, length)
        {
            return None;
        }

        let mut force = false;
        if fully_contiguous && !drop {
            start = 0;
            length = core.length();
            if self.fully_downloaded_signaled < length {
                self.fully_downloaded_signaled = length;
                force = true;
            }
        }

        if !force && !drop {
            let end = start.checked_add(length)?;
            if self.remote_has_range(start, end) {
                return None;
            }
        }

        Some(WireMessage::Range(WireRange {
            drop,
            start,
            length,
        }))
    }

    pub(crate) fn on_local_truncate(&mut self, new_length: u64) {
        // A later fully-contiguous download may need to be advertised again
        // after truncation. Hypercore JS clamps this marker in ontruncate().
        self.fully_downloaded_signaled = self.fully_downloaded_signaled.min(new_length);
    }

    #[inline]
    fn can_request_index(&self, core: &Hypercore, index: u64) -> bool {
        if self.remote_length >= core.length() {
            return true;
        }
        if index < self.last_upgradable_length && self.last_upgradable_fork == core.fork() {
            return true;
        }
        self.can_upgrade
    }

    fn want_handle(&mut self, request: PendingRequest) -> u64 {
        if let Some(handle) = self.want_handles.get(&request) {
            return *handle;
        }
        let mut handle = self.next_want_handle.max(1);
        while self
            .want_handles
            .values()
            .any(|existing| *existing == handle)
        {
            handle = handle.checked_add(1).unwrap_or(1);
        }
        self.next_want_handle = handle.checked_add(1).unwrap_or(1);
        self.want_handles.insert(request, handle);
        handle
    }

    /// Release Want subscriptions owned by one high-level request. Hypercore
    /// JS does this from `Attachable.gc()`, after the request loses its final
    /// ref, rather than when a peer merely becomes requestable.
    pub(crate) fn clear_request_wants(&mut self, request: PendingRequest) -> Vec<WireMessage> {
        let Some(handle) = self.want_handles.remove(&request) else {
            return Vec::new();
        };
        match request {
            PendingRequest::Get(index) => {
                self.wants.remove(index, handle);
                Vec::new()
            }
            PendingRequest::Seek { start, end, .. } if start < end => self
                .wants
                .remove_any_range(start, end - start, handle)
                .map(WireMessage::Unwant)
                .into_iter()
                .collect(),
            PendingRequest::Seek { .. } | PendingRequest::Upgrade => Vec::new(),
        }
    }

    /// Handshake sent when opening this core's channel.
    pub fn local_handshake(&self, core: &Hypercore) -> WireHandshake {
        WireHandshake {
            seeks: true,
            capability: replicate_capability(self.is_initiator, core.key(), &self.handshake_hash),
        }
    }

    /// Authenticate the remote channel handshake and learn seek support.
    pub fn accept_handshake(
        &mut self,
        core: &Hypercore,
        handshake: &WireHandshake,
    ) -> Result<(), HypercoreError> {
        let expected = replicate_capability(!self.is_initiator, core.key(), &self.handshake_hash);
        if handshake.capability != expected {
            return Err(HypercoreError::InvalidOperation {
                context: "invalid replication capability".into(),
            });
        }
        self.remote_seeks = handshake.seeks;
        Ok(())
    }

    /// Current local sync state. `remote_length` acknowledges the remote only
    /// while both peers are on the same fork, matching Hypercore JS.
    pub fn sync(
        &mut self,
        core: &Hypercore,
        downloading: bool,
        allow_push: bool,
    ) -> Option<WireMessage> {
        // Hypercore JS `Peer.sendSync()` deliberately sends nothing while the
        // core is in repair mode. Repair mode is push-only and must not expose
        // a normal authenticated Sync head until recovery has completed.
        if core.repair_mode() {
            return None;
        }
        self.allow_push = allow_push;
        let info = core.info();
        Some(WireMessage::Sync(WireSync {
            fork: info.fork,
            length: info.length,
            remote_length: if info.fork == self.remote_fork {
                self.remote_length
            } else {
                0
            },
            can_upgrade: info.fork == self.remote_fork && self.can_upgrade,
            uploading: true,
            downloading,
            has_manifest: !core.compat() && core.manifest().is_some(),
            allow_push,
        }))
    }

    fn alloc_request(&mut self, mut request: WireRequest) -> WireMessage {
        let id = if let Some(id) = self.free_requests.pop() {
            id
        } else {
            let mut id = self.next_request.max(1);
            while self.pending.contains_key(&id) {
                id = id.checked_add(1).unwrap_or(1);
            }
            self.next_request = id.checked_add(1).unwrap_or(1);
            id
        };
        request.id = id;
        self.pending.insert(
            id,
            Pending {
                roundtrip_tick: self.roundtrip_tick,
                fork: request.fork,
                block: request.block,
                hash: request.hash,
                seek: request.seek,
                upgrade: request.upgrade,
                manifest: request.manifest,
            },
        );
        WireMessage::Request(request)
    }

    fn complete_request(&mut self, id: u64, pending: &Pending) {
        // Hypercore JS immediately recycles a request id after a completed
        // round trip. Cancelled ids are delayed until a later response proves
        // the ordered transport has passed the cancellation frame, preventing
        // stale responses from being mistaken for a newly reused id.
        self.free_requests.push(id);
        while self
            .cancelled_requests
            .front()
            .is_some_and(|(tick, _)| *tick <= pending.roundtrip_tick)
        {
            let Some((_, cancelled)) = self.cancelled_requests.pop_front() else {
                break;
            };
            self.free_requests.push(cancelled);
        }
    }

    /// Allocate and encode a block proof request.
    pub fn request_block(
        &mut self,
        core: &Hypercore,
        index: u64,
        nodes: u64,
        priority: u64,
    ) -> WireMessage {
        self.alloc_request(WireRequest {
            id: 0,
            fork: self.remote_fork,
            block: Some(RequestBlock { index, nodes }),
            hash: None,
            seek: None,
            upgrade: None,
            manifest: core.manifest().is_none() && self.remote_has_manifest,
            priority,
        })
    }

    /// Allocate and encode a byte-seek proof request.
    pub fn request_seek(
        &mut self,
        core: &Hypercore,
        bytes: u64,
        padding: u64,
        priority: u64,
    ) -> WireMessage {
        self.alloc_request(WireRequest {
            id: 0,
            fork: self.remote_fork,
            block: None,
            hash: None,
            seek: Some(RequestSeek { bytes, padding }),
            upgrade: None,
            manifest: core.manifest().is_none() && self.remote_has_manifest,
            priority,
        })
    }

    /// Allocate and encode a tree-upgrade request.
    pub fn request_upgrade(
        &mut self,
        core: &Hypercore,
        start: u64,
        length: u64,
        priority: u64,
    ) -> WireMessage {
        self.alloc_request(WireRequest {
            id: 0,
            fork: self.remote_fork,
            block: None,
            hash: None,
            seek: None,
            upgrade: Some(RequestUpgrade { start, length }),
            manifest: core.manifest().is_none() && self.remote_has_manifest,
            priority,
        })
    }

    /// Allocate a manifest-only request. Hypercore JS sends this shape with no
    /// block/hash/seek/upgrade payload when a zero-length remote advertises a manifest.
    pub fn request_manifest(&mut self, core: &Hypercore, priority: u64) -> Option<WireMessage> {
        if core.manifest().is_some()
            || !self.remote_has_manifest
            || self.has_pending_manifest(self.remote_fork)
        {
            return None;
        }
        Some(self.alloc_request(WireRequest {
            id: 0,
            fork: self.remote_fork,
            block: None,
            hash: None,
            seek: None,
            upgrade: None,
            manifest: true,
            priority,
        }))
    }

    /// Convert a high-level core request event into the corresponding wire request for
    /// this peer. Transport owners can feed [`crate::replication::Event`] values from
    /// `event_subscribe()` through this helper instead of reimplementing Hypercore's
    /// block/seek/upgrade request shapes.
    pub async fn request_event(
        &mut self,
        core: &mut Hypercore,
        event: &Event,
    ) -> Result<Option<WireMessage>, HypercoreError> {
        Ok(self
            .request_event_batch(core, event, false, 0, None, false, false, None)
            .await?
            .into_iter()
            .next())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "these flags are independent Hypercore request-scheduler controls; bundling them would obscure the wire contract"
    )]
    pub(crate) async fn request_event_batch(
        &mut self,
        core: &mut Hypercore,
        event: &Event,
        include_latest_block: bool,
        block_priority: u64,
        block_inflight: Option<&std::collections::BTreeSet<u64>>,
        auto_upgrade: bool,
        hotswap: bool,
        owner: Option<PendingRequest>,
    ) -> Result<Vec<WireMessage>, HypercoreError> {
        if core.repair_mode() || (!self.remote_uploading && !hotswap) {
            return Ok(Vec::new());
        }

        match event {
            Event::Get(get) => {
                if core.has_checked(get.index)? {
                    return Ok(Vec::new());
                }
                if self.remote_fork != core.fork() || !self.remote_has_block(get.index) {
                    // JS `_maybeWant` suppresses a Want when the dynamic remote
                    // contiguous prefix already covers the block, even when a
                    // fork mismatch prevents issuing the block request itself.
                    if get.index < self.remote_contiguous_length() {
                        return Ok(Vec::new());
                    }
                    let handle = self.want_handle(PendingRequest::Get(get.index));
                    let delta = self.wants.add(get.index, handle);
                    let mut frames = Vec::with_capacity(2);
                    if let Some(unwant) = delta.unwant {
                        frames.push(WireMessage::Unwant(unwant));
                    }
                    if let Some(want) = delta.want {
                        frames.push(WireMessage::Want(want));
                    }
                    return Ok(frames);
                }
                if !self.can_request_index(core, get.index) {
                    return Ok(Vec::new());
                }
                if self.has_pending_block(self.remote_fork, get.index) {
                    return Ok(Vec::new());
                }
                let nodes = core.missing_nodes(get.index).await?;
                let local_length = core.length();
                if get.index >= local_length {
                    // JS _requestBlock calls _makeRequest(needsUpgrade=true)
                    // for an out-of-bounds block. That request is only valid
                    // when this peer explicitly advertised an upgrade from our
                    // exact acknowledged head, and the upgrade proof rides on
                    // the same request as the block proof.
                    if self.remote_length <= get.index
                        || !self.remote_can_upgrade
                        || self.remote_ack_length != local_length
                        || self.has_pending_upgrade(self.remote_fork)
                    {
                        return Ok(Vec::new());
                    }
                    return Ok(vec![self.alloc_request(WireRequest {
                        id: 0,
                        fork: self.remote_fork,
                        block: Some(RequestBlock {
                            index: get.index,
                            nodes,
                        }),
                        hash: None,
                        seek: None,
                        upgrade: Some(RequestUpgrade {
                            start: local_length,
                            length: self.remote_length - local_length,
                        }),
                        manifest: core.manifest().is_none() && self.remote_has_manifest,
                        priority: block_priority,
                    })]);
                }
                let upgrade = self.auto_upgrade_request(core, auto_upgrade);
                Ok(vec![self.alloc_request(WireRequest {
                    id: 0,
                    fork: self.remote_fork,
                    block: Some(RequestBlock {
                        index: get.index,
                        nodes,
                    }),
                    hash: None,
                    seek: None,
                    upgrade,
                    manifest: core.manifest().is_none() && self.remote_has_manifest,
                    priority: block_priority,
                })])
            }
            Event::Seek(seek) => {
                if self.remote_fork != core.fork() {
                    return Ok(Vec::new());
                }
                if self.has_pending_seek(self.remote_fork, seek.bytes, seek.padding) {
                    return Ok(Vec::new());
                }

                let local_length = core.length();
                if seek.start >= local_length {
                    if self.remote_length <= local_length
                        || !self.remote_can_upgrade
                        || self.remote_ack_length != local_length
                        || self.has_pending_upgrade(self.remote_fork)
                    {
                        return Ok(Vec::new());
                    }
                    return Ok(vec![self.alloc_request(WireRequest {
                        id: 0,
                        fork: self.remote_fork,
                        block: None,
                        hash: None,
                        seek: self.remote_seeks.then_some(RequestSeek {
                            bytes: seek.bytes,
                            padding: seek.padding,
                        }),
                        upgrade: Some(RequestUpgrade {
                            start: local_length,
                            length: self.remote_length - local_length,
                        }),
                        manifest: core.manifest().is_none() && self.remote_has_manifest,
                        priority: 0,
                    })]);
                }

                let end = seek.end.min(local_length);
                if seek.start >= end {
                    return Ok(Vec::new());
                }
                let len = end - seek.start;
                let request = owner.unwrap_or(PendingRequest::Seek {
                    id: 0,
                    bytes: seek.bytes,
                    padding: seek.padding,
                    start: seek.start,
                    end: seek.end,
                });
                let handle = self.want_handle(request);
                let offset = seek.start + self.rng.random_range(0..len);
                for step in 0..len {
                    // Preserve Hypercore 11.35.4's exact wrap condition. It is
                    // intentionally `>` rather than `>=`, so `end` itself can
                    // be probed for some random offsets even though ByteSeeker
                    // otherwise describes an end-exclusive span.
                    let relative = ((offset - seek.start) as u128 + step as u128) % len as u128;
                    let candidate = seek.start + relative as u64;
                    if !self.remote_has_block(candidate) {
                        continue;
                    }
                    if core.has_checked(candidate)? || !self.can_request_index(core, candidate) {
                        continue;
                    }
                    if block_inflight.is_some_and(|inflight| inflight.contains(&candidate)) {
                        continue;
                    }
                    let Some(candidate_end) = candidate.checked_add(1) else {
                        continue;
                    };
                    if self.remote_length < candidate_end {
                        continue;
                    }
                    let hash_index = candidate.checked_mul(2).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Seek hash index overflow".into(),
                        }
                    })?;
                    if self.has_pending_hash_index(self.remote_fork, hash_index) {
                        continue;
                    }
                    let seek_span = seek
                        .start
                        .checked_add(seek.end)
                        .and_then(|v| v.checked_sub(1))
                        .ok_or_else(|| HypercoreError::InvalidOperation {
                            context: "Seek span overflow".into(),
                        })?;
                    let depth_index = seek_span.checked_add(1).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "Seek depth index overflow".into(),
                        }
                    })?;
                    let nodes = u64::from(depth_index.trailing_zeros());
                    // Keep an existing any-range Want attached while this
                    // proof is inflight. JS releases it only when the Seek
                    // request is GC'd (or when `_maybeWantAnyRange` replaces
                    // it with a different span).
                    return Ok(vec![self.alloc_request(WireRequest {
                        id: 0,
                        fork: self.remote_fork,
                        block: None,
                        hash: Some(RequestBlock {
                            index: hash_index,
                            nodes,
                        }),
                        seek: self.remote_seeks.then_some(RequestSeek {
                            bytes: seek.bytes,
                            padding: seek.padding,
                        }),
                        upgrade: self.auto_upgrade_request(core, auto_upgrade),
                        manifest: core.manifest().is_none() && self.remote_has_manifest,
                        priority: 0,
                    })]);
                }

                let mut frames = self
                    .wants
                    .remove_other_any_ranges(seek.start, end - seek.start, handle)
                    .into_iter()
                    .map(WireMessage::Unwant)
                    .collect::<Vec<_>>();
                if end <= self.remote_contiguous_length() {
                    return Ok(frames);
                }
                if let Some(want) = self
                    .wants
                    .add_any_range(seek.start, end - seek.start, handle)
                {
                    frames.push(WireMessage::Want(want));
                }
                Ok(frames)
            }
            Event::Upgrade(_) => {
                let local_fork = core.fork();
                let local_length = core.length();
                let needs_manifest = core.manifest().is_none() && self.remote_has_manifest;

                if self.allow_fork
                    && self.remote_fork > local_fork
                    && self.remote_length > 0
                    && !self.has_pending_upgrade(self.remote_fork)
                {
                    return Ok(vec![self.request_upgrade(core, 0, self.remote_length, 0)]);
                }

                if self.remote_fork == local_fork
                    && self.remote_length > local_length
                    && self.remote_can_upgrade
                    && self.remote_ack_length == local_length
                    && !self.has_pending_upgrade(self.remote_fork)
                {
                    let block = if include_latest_block {
                        let index = self.remote_length - 1;
                        if index >= local_length
                            && self.remote_has_block(index)
                            && self.can_request_index(core, index)
                        {
                            Some(RequestBlock {
                                index,
                                nodes: core.missing_nodes(index).await?,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    return Ok(vec![self.alloc_request(WireRequest {
                        id: 0,
                        fork: self.remote_fork,
                        block,
                        hash: None,
                        seek: None,
                        upgrade: Some(RequestUpgrade {
                            start: local_length,
                            length: self.remote_length - local_length,
                        }),
                        manifest: needs_manifest,
                        priority: 0,
                    })]);
                }

                // JS eagerly requests a manifest by itself when both peers are at
                // length zero. Do not synthesize a zero-length upgrade field: that
                // is a different wire request shape.
                if needs_manifest && self.remote_length == 0 {
                    return Ok(self.request_manifest(core, 0).into_iter().collect());
                }

                Ok(Vec::new())
            }
            Event::DataUpgrade(_) | Event::Have(_) | Event::GroupUpdate(_) => Ok(Vec::new()),
        }
    }

    /// Push one locally available block without a request id when the remote
    /// peer explicitly negotiated `allowPush`.
    ///
    /// This mirrors Hypercore JS `Peer.push`: the proof is rooted against the
    /// remote's acknowledged/pushed prefix and carries a contiguous upgrade
    /// when the block is at or beyond that prefix.
    pub async fn push(
        &mut self,
        core: &mut Hypercore,
        index: u64,
    ) -> Result<Option<WireMessage>, HypercoreError> {
        if core.repair_mode()
            || !self.remote_allow_push
            || !self.remote_downloading
            || core.length() <= index
            || core.fork() != self.remote_fork
            || self.remote_has_block(index)
        {
            return Ok(None);
        }

        let remote_length = self.remote_length.max(self.pushed_length);
        let merkle_index = index
            .checked_mul(2)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Push block index overflow".into(),
            })?;
        let nodes = max_missing_nodes(merkle_index, remote_length)?;
        let upgrade = if index >= remote_length {
            Some(RequestUpgrade {
                start: remote_length,
                length: core.length().saturating_sub(remote_length),
            })
        } else {
            None
        };

        let Some(proof) = core
            .create_replication_proof_with_manifest(
                Some(RequestBlock { index, nodes }),
                None,
                None,
                upgrade,
                self.remote_length == 0 && !core.compat(),
            )
            .await?
        else {
            return Ok(None);
        };

        self.record_pushed_upgrade(proof.upgrade.as_ref())?;
        Ok(Some(WireMessage::Data(
            crate::messages::WireData::from_proof(0, proof),
        )))
    }

    /// Encode an extension message, eliding consecutive repeated extension names like Hypercore JS.
    pub fn extension(&mut self, name: &str, message: Vec<u8>) -> WireMessage {
        let wire_name = if self.last_extension_sent == name {
            String::new()
        } else {
            name.to_owned()
        };
        self.last_extension_sent.clear();
        self.last_extension_sent.push_str(name);
        WireMessage::Extension(WireExtension {
            name: wire_name,
            message,
        })
    }

    /// Cancel a live locally-issued request.
    pub fn cancel(&mut self, request: u64) -> Option<WireMessage> {
        if self.roundtrip_tick == u64::MAX {
            return None;
        }
        self.pending.remove(&request)?;
        self.roundtrip_tick += 1;
        self.cancelled_requests
            .push_back((self.roundtrip_tick, request));
        Some(WireMessage::Cancel(WireCancel { request }))
    }

    fn has_pending_upgrade(&self, fork: u64) -> bool {
        self.pending
            .values()
            .any(|request| request.fork == fork && request.upgrade.is_some())
    }

    fn auto_upgrade_request(&self, core: &Hypercore, enabled: bool) -> Option<RequestUpgrade> {
        if !enabled
            || self.remote_fork != core.fork()
            || self.remote_length <= core.length()
            || !self.remote_can_upgrade
            || self.remote_ack_length != core.length()
            || self.has_pending_upgrade(self.remote_fork)
        {
            return None;
        }

        Some(RequestUpgrade {
            start: core.length(),
            length: self.remote_length - core.length(),
        })
    }

    fn has_pending_block(&self, fork: u64, index: u64) -> bool {
        self.pending.values().any(|request| {
            request.fork == fork && request.block.is_some_and(|block| block.index == index)
        })
    }

    fn has_pending_seek(&self, fork: u64, bytes: u64, padding: u64) -> bool {
        self.pending.values().any(|request| {
            request.fork == fork
                && request
                    .seek
                    .is_some_and(|seek| seek.bytes == bytes && seek.padding == padding)
        })
    }

    fn has_pending_manifest(&self, fork: u64) -> bool {
        self.pending
            .values()
            .any(|request| request.fork == fork && request.manifest)
    }

    fn has_pending_hash(&self, fork: u64) -> bool {
        self.pending
            .values()
            .any(|request| request.fork == fork && request.hash.is_some())
    }

    fn has_pending_hash_index(&self, fork: u64, index: u64) -> bool {
        self.pending.values().any(|request| {
            request.fork == fork && request.hash.is_some_and(|hash| hash.index == index)
        })
    }

    fn conflict_probe(&self, core: &Hypercore) -> Option<WireMessage> {
        let length = core.length().min(self.remote_length);
        (length != 0).then_some({
            WireMessage::Request(WireRequest {
                id: 0,
                fork: self.remote_fork,
                block: None,
                hash: None,
                seek: None,
                upgrade: Some(RequestUpgrade { start: 0, length }),
                manifest: false,
                priority: 0,
            })
        })
    }

    fn request_reorg_hash(&mut self, core: &Hypercore) -> Option<WireMessage> {
        let batch = self.reorg.as_ref()?;
        let want = batch.want?;
        let fork = batch.changeset.fork;
        let end = want.end.min(self.remote_length);
        if self.has_pending_hash(fork) || want.start >= end {
            return None;
        }
        let len = end - want.start;
        let offset = want.start + self.rng.random_range(0..len);
        let mut selected = None;
        for step in 0..len {
            let relative = ((offset - want.start) as u128 + step as u128) % len as u128;
            let index = want.start + relative as u64;
            if self.remote_has_block(index) {
                selected = Some(index);
                break;
            }
        }
        let index = selected?.checked_mul(2)?;
        Some(self.alloc_request(WireRequest {
            id: 0,
            fork,
            block: None,
            hash: Some(RequestBlock {
                index,
                nodes: want.nodes,
            }),
            seek: None,
            upgrade: None,
            manifest: core.manifest().is_none() && self.remote_has_manifest,
            priority: 0,
        }))
    }

    fn request_reorg_availability(&self) -> Option<WireMessage> {
        let want = self.reorg.as_ref()?.want?;
        let end = want.end.min(self.remote_length);
        (want.start < end).then(|| {
            WireMessage::Want(WireWant {
                start: want.start,
                length: end - want.start,
                any: true,
            })
        })
    }

    fn queue_remote_request(&mut self, request: WireRequest) {
        // Hypercore JS keeps positive-priority requests in a LIFO stack ahead
        // of the normal FIFO queue. Reusing an id cancels the previous queued
        // instance before the replacement is appended.
        if self.remote_requests.contains_key(&request.id) {
            self.receiver_priority
                .retain(|queued| queued.id != request.id);
            self.receiver_queue.retain(|queued| queued.id != request.id);
        }
        self.remote_requests.insert(request.id, request.clone());
        if request.priority > 0 {
            self.receiver_priority.push(request);
        } else {
            self.receiver_queue.push_back(request);
        }
    }

    fn cancel_remote_request(&mut self, request: u64) -> bool {
        let removed = self.remote_requests.remove(&request).is_some();
        if removed {
            self.receiver_priority.retain(|queued| queued.id != request);
            self.receiver_queue.retain(|queued| queued.id != request);
        }
        removed
    }

    fn next_remote_request(&mut self) -> Option<WireRequest> {
        while let Some(request) = self.receiver_priority.pop() {
            if self.remote_requests.get(&request.id) == Some(&request) {
                return Some(request);
            }
        }
        while let Some(request) = self.receiver_queue.pop_front() {
            if self.remote_requests.get(&request.id) == Some(&request) {
                return Some(request);
            }
        }
        None
    }

    /// Fulfil queued remote requests. Requests remain cancellable until this
    /// method starts processing them; stale/overwritten queue entries are
    /// discarded by identity, matching Hypercore JS's receiver queue.
    pub async fn drain_uploads(
        &mut self,
        core: &mut Hypercore,
        max: usize,
    ) -> Result<Vec<WireMessage>, HypercoreError> {
        let (messages, _, terminal_error) = self.drain_uploads_active(core, max, true).await?;
        if let Some(error) = terminal_error {
            return Err(error);
        }
        Ok(messages)
    }

    pub(crate) async fn drain_uploads_active(
        &mut self,
        core: &mut Hypercore,
        max: usize,
        active: bool,
    ) -> Result<(Vec<WireMessage>, Vec<PeerEvent>, Option<HypercoreError>), HypercoreError> {
        if core.repair_mode() {
            // Hypercore JS drops outstanding uploads without replying once tree
            // repair mode is active. Keeping them queued would retain stale
            // requests indefinitely because repair mode can persist.
            self.remote_requests.clear();
            self.receiver_priority.clear();
            self.receiver_queue.clear();
            return Ok((Vec::new(), Vec::new(), None));
        }
        if max == 0 {
            return Ok((Vec::new(), Vec::new(), None));
        }

        let mut outgoing = Vec::new();
        let mut events = Vec::new();
        let mut terminal_error = None;
        'requests: for _ in 0..max {
            let Some(request) = self.next_remote_request() else {
                break;
            };
            let id = request.id;
            let queued_request = request.clone();
            let info = core.info();

            let mut request = request;
            if self.remote_allow_push
                && let Some(upgrade) = request.upgrade.as_mut()
            {
                let end = upgrade.start.checked_add(upgrade.length).ok_or_else(|| {
                    HypercoreError::BadArgument {
                        context: "Upgrade request length overflow".into(),
                    }
                })?;
                if self.pushed_length < end {
                    upgrade.start = self.pushed_length;
                    upgrade.length = end - self.pushed_length;
                }
            }

            let response = if request.fork != info.fork {
                // JS still fulfills a manifest request when the requested fork
                // itself is unavailable. The manifest describes core identity,
                // not a particular fork, and the fallback Data message carries
                // the current local fork.
                if request.manifest && core.manifest().is_some() {
                    manifest_only_data(core, id, info.fork)
                } else {
                    WireMessage::NoData(WireNoData {
                        request: id,
                        reason: NOT_AVAILABLE,
                    })
                }
            } else {
                match core
                    .create_replication_proof_with_manifest(
                        request.block,
                        request.hash,
                        request.seek,
                        request.upgrade,
                        request.manifest && !core.compat(),
                    )
                    .await
                {
                    Ok(Some(proof)) => {
                        WireMessage::Data(crate::messages::WireData::from_proof(id, proof))
                    }
                    Ok(None) if request.manifest && core.manifest().is_some() => {
                        manifest_only_data(core, id, info.fork)
                    }
                    Ok(None) => WireMessage::NoData(WireNoData {
                        request: id,
                        reason: NOT_AVAILABLE,
                    }),
                    Err(
                        err @ (HypercoreError::BadArgument { .. }
                        | HypercoreError::InvalidOperation { .. }),
                    ) => {
                        self.invalid_requests = self
                            .invalid_requests
                            .checked_add(1)
                            .unwrap_or(MAX_INVALID_REQUESTS);
                        events.push(PeerEvent::InvalidRequest {
                            request: request.clone(),
                            error: err.to_string(),
                        });
                        if self.invalid_requests >= MAX_INVALID_REQUESTS {
                            // Pinned JS emits `invalid-request` before `_getProof`
                            // rethrows at the threshold. Preserve both outcomes so
                            // the facade can publish the event before propagating
                            // the terminal error.
                            terminal_error = Some(err);
                            break 'requests;
                        }
                        Delay::new(invalid_request_backoff(self.invalid_requests)).await;
                        WireMessage::NoData(WireNoData {
                            request: id,
                            reason: INVALID_REQUEST,
                        })
                    }
                    Err(err) => return Err(err),
                }
            };

            if self.remote_requests.get(&id) == Some(&queued_request) {
                self.remote_requests.remove(&id);
                // JS _fulfillRequest removes the live receiver entry first and
                // then drops the entire response while the peer is inactive if
                // the proof carries a block. Upgrade/hash/manifest responses can
                // still be served while paused.
                if active || !matches!(&response, WireMessage::Data(data) if data.block.is_some()) {
                    if let WireMessage::Data(data) = &response {
                        self.record_pushed_upgrade(data.upgrade.as_ref())?;
                    }
                    outgoing.push(response);
                }
            }
        }
        Ok((outgoing, events, terminal_error))
    }

    #[cfg(test)]
    pub(crate) fn set_invalid_requests_for_test(&mut self, count: usize) {
        self.invalid_requests = count;
    }

    /// Number of live inbound requests waiting for fulfilment.
    pub fn queued_uploads(&self) -> usize {
        self.remote_requests.len()
    }

    pub(crate) fn invalid_requests(&self) -> usize {
        self.invalid_requests
    }

    pub(crate) fn reorg_in_progress(&self) -> bool {
        self.reorg.is_some()
    }

    fn record_pushed_upgrade(
        &mut self,
        upgrade: Option<&crate::messages::DataUpgrade>,
    ) -> Result<(), HypercoreError> {
        let Some(upgrade) = upgrade else {
            return Ok(());
        };
        let length = upgrade_length(upgrade)?;
        if length > self.pushed_length {
            self.pushed_length = length;
        }
        Ok(())
    }

    /// Process one decoded Hypercore channel message against the local core.
    pub async fn on_message(
        &mut self,
        core: &mut Hypercore,
        message: WireMessage,
    ) -> Result<PeerStep, HypercoreError> {
        let mut step = PeerStep::default();
        match message {
            WireMessage::Sync(sync) => {
                self.remote_synced = true;
                let same_fork = sync.fork == core.fork();
                self.remote_fork = sync.fork;
                self.remote_length = sync.length;
                self.remote_ack_length = if same_fork { sync.remote_length } else { 0 };
                self.remote_can_upgrade = sync.can_upgrade;
                self.remote_uploading = sync.uploading;
                self.remote_downloading = sync.downloading;
                self.remote_has_manifest = sync.has_manifest;
                self.remote_allow_push = sync.allow_push;
                self.can_upgrade = if sync.fork == core.fork() && core.length() > sync.length {
                    core.upgradeable(sync.length).await.unwrap_or(false)
                } else {
                    false
                };
                if self.can_upgrade {
                    self.last_upgradable_length = sync.length;
                    self.last_upgradable_fork = sync.fork;
                }

                if self.eager_upgrade
                    && self.allow_fork
                    && !core.repair_mode()
                    && sync.uploading
                    && sync.fork > core.fork()
                    && sync.length > 0
                    && !self.has_pending_upgrade(sync.fork)
                {
                    step.outgoing
                        .push(self.request_upgrade(core, 0, sync.length, 0));
                } else if self.eager_upgrade
                    && !core.repair_mode()
                    && sync.uploading
                    && sync.fork == core.fork()
                    && sync.length > core.length()
                    && sync.can_upgrade
                    && sync.remote_length == core.length()
                    && !self.has_pending_upgrade(sync.fork)
                {
                    step.outgoing.push(self.request_upgrade(
                        core,
                        core.length(),
                        sync.length - core.length(),
                        0,
                    ));
                } else if !core.repair_mode()
                    && sync.uploading
                    && sync.length == 0
                    && sync.has_manifest
                    && core.manifest().is_none()
                    && let Some(request) = self.request_manifest(core, 0)
                {
                    step.outgoing.push(request);
                }
                step.events.push(PeerEvent::Sync);
            }
            WireMessage::Request(req) => {
                if core.repair_mode() {
                    return Ok(step);
                }
                // Request id 0 is intentional: Hypercore JS uses it for the
                // unsolicited fork-conflict proof exchange.
                self.queue_remote_request(req);
            }
            WireMessage::Cancel(cancel) => {
                self.cancel_remote_request(cancel.request);
            }
            WireMessage::Data(data) => {
                let request = data.request;

                // Hypercore reserves request 0 for unsolicited fork-conflict proofs.
                // Only a root upgrade (start = 0) is a conflict proof; other pushed
                // upgrades go through the normal push/reorg handling below.
                if request == 0
                    && data
                        .upgrade
                        .as_ref()
                        .is_some_and(|upgrade| upgrade.start == 0)
                {
                    let proof = data.clone().into_proof();
                    match core.check_conflict(&proof).await? {
                        ConflictCheck::Invalid => return Ok(step),
                        ConflictCheck::Conflict => {
                            let length = data.upgrade.as_ref().map_or(0, |upgrade| upgrade.length);
                            step.events.push(PeerEvent::Conflict {
                                length,
                                fork: data.fork,
                                proof,
                            });
                            return Ok(step);
                        }
                        ConflictCheck::NoConflict => {
                            step.conflict_cleared = true;
                        }
                        ConflictCheck::RepairNeeded => {
                            step.repair = Some(proof);
                            return Ok(step);
                        }
                    }
                }

                let pending = if request == 0 {
                    None
                } else {
                    self.pending.remove(&request)
                };
                if let Some(pending) = pending.as_ref() {
                    self.complete_request(request, pending);
                }
                let reorg = self.allow_fork && data.fork > core.fork();

                // Same-fork unsolicited data is accepted only in push mode. Reorg
                // data is deliberately exempt: JS accepts it even without a matching
                // request because it cannot be committed until the reorg is verified.
                if pending.is_none() && !reorg && !self.allow_push {
                    return Ok(step);
                }
                if core.repair_mode() {
                    step.events.push(PeerEvent::NoData {
                        request,
                        reason: NOT_AVAILABLE,
                    });
                    return Ok(step);
                }

                // Reorg responses are not shape-matched against the normal request.
                // They form a separate proof sequence whose next hash request can have
                // a different shape from the triggering request.
                if reorg {
                    let proof = data.into_proof();
                    let accepted = if proof.upgrade.is_some() {
                        match core.verify_reorg(&proof).await {
                            Ok(batch) => {
                                self.reorg = Some(batch);
                                true
                            }
                            Err(err) if is_remote_proof_error(&err) => {
                                step.events.push(PeerEvent::InvalidData {
                                    request,
                                    error: err.to_string(),
                                });
                                return Ok(step);
                            }
                            Err(err) => return Err(err),
                        }
                    } else if let Some(mut batch) = self.reorg.take() {
                        match core.update_reorg(&mut batch, &proof).await {
                            Ok(updated) => {
                                self.reorg = Some(batch);
                                updated
                            }
                            Err(err) if is_remote_proof_error(&err) => {
                                self.reorg = Some(batch);
                                step.events.push(PeerEvent::InvalidData {
                                    request,
                                    error: err.to_string(),
                                });
                                return Ok(step);
                            }
                            Err(err) => {
                                self.reorg = Some(batch);
                                return Err(err);
                            }
                        }
                    } else {
                        false
                    };

                    let mut applied = false;
                    if accepted && self.reorg.as_ref().is_some_and(ReorgBatch::finished) {
                        let Some(batch) = self.reorg.take() else {
                            return Err(HypercoreError::InvalidOperation {
                                context: "reorg state disappeared before completion".into(),
                            });
                        };
                        if self.defer_reorg_apply {
                            step.completed_reorg = Some(batch);
                        } else {
                            let new_length = batch.changeset.ancestors;
                            let truncated = batch
                                .changeset
                                .original_tree_length
                                .checked_sub(new_length)
                                .ok_or_else(|| HypercoreError::InvalidOperation {
                                    context: "reorg ancestor exceeds original tree length".into(),
                                })?;
                            applied = core.apply_reorg(batch).await?;
                            if applied {
                                step.reorg_truncate = Some((new_length, truncated));
                            }
                        }
                    } else if accepted {
                        if let Some(next) = self.request_reorg_hash(core) {
                            step.outgoing.push(next);
                        } else if let Some(want) = self.request_reorg_availability() {
                            step.outgoing.push(want);
                        }
                    }
                    step.events.push(PeerEvent::Data { request, applied });
                    return Ok(step);
                }

                if let Some(pending) = &pending
                    && !self.allow_push
                    && (pending.fork != data.fork || !matches_pending(pending, &data))
                {
                    // JS `_matchingRequest` failures are local response
                    // mismatches, not malformed remote requests. They feed
                    // `_onnodata(..., 0)`, which retries without incrementing
                    // INVALID_REQUEST backoff counters or pausing the peer.
                    step.events.push(PeerEvent::NoData { request, reason: 0 });
                    return Ok(step);
                }

                let proof = data.into_proof();
                let applied = match core.verify_and_apply_proof(&proof).await {
                    Ok(applied) => applied,
                    Err(err) if is_remote_proof_error(&err) => {
                        if !matches!(&err, HypercoreError::InvalidOperation { .. })
                            && let Some(probe) = self.conflict_probe(core)
                        {
                            step.outgoing.push(probe);
                        }
                        step.events.push(PeerEvent::InvalidData {
                            request,
                            error: err.to_string(),
                        });
                        return Ok(step);
                    }
                    Err(err) => return Err(err),
                };
                step.events.push(PeerEvent::Data { request, applied });
            }
            WireMessage::NoData(no) => {
                if no.request != 0
                    && let Some(pending) = self.pending.remove(&no.request)
                {
                    self.complete_request(no.request, &pending);
                    step.events.push(PeerEvent::NoData {
                        request: no.request,
                        reason: no.reason,
                    });
                    if self.reorg.is_some() {
                        if let Some(next) = self.request_reorg_hash(core) {
                            step.outgoing.push(next);
                        } else if let Some(want) = self.request_reorg_availability() {
                            step.outgoing.push(want);
                        }
                    }
                }
            }
            WireMessage::Want(want) => {
                if self.remote_wants.add(want) {
                    step.outgoing.extend(local_availability(core, want)?);
                }
            }
            WireMessage::Unwant(want) => {
                self.remote_wants.remove(want);
            }
            WireMessage::Bitfield(bits) => {
                if bits.start < self.remote_contiguous_length {
                    self.remote_contiguous_length = bits.start;
                }
                self.availability
                    .insert_bitfield(bits.start, &bits.bitfield);
                if let Some(next) = self.request_reorg_hash(core) {
                    step.outgoing.push(next);
                }
            }
            WireMessage::Range(range) => {
                if range.drop && range.start < self.remote_contiguous_length {
                    self.remote_contiguous_length = range.start;
                }

                if range.start == 0 && !range.drop {
                    if range.length > self.remote_contiguous_length {
                        self.remote_contiguous_length = range.length;
                        if self.remote_fork == core.fork() {
                            core.update_remote_contiguous_length(range.length).await?;
                        }
                    }
                } else if range.drop {
                    self.availability.remove(range.start, range.length);
                } else {
                    self.availability.add(range.start, range.length);
                }

                if !range.drop
                    && let Some(next) = self.request_reorg_hash(core)
                {
                    step.outgoing.push(next);
                }
            }
            WireMessage::Extension(mut extension) => {
                if extension.name.is_empty() {
                    extension.name.clone_from(&self.last_extension_recv);
                } else {
                    self.last_extension_recv.clone_from(&extension.name);
                }
                step.events.push(PeerEvent::Extension(extension));
            }
        }
        Ok(step)
    }
}

fn is_remote_proof_error(err: &HypercoreError) -> bool {
    matches!(
        err,
        HypercoreError::BadArgument { .. }
            | HypercoreError::InvalidSignature { .. }
            | HypercoreError::InvalidChecksum { .. }
            | HypercoreError::InvalidOperation { .. }
    )
}

fn manifest_only_data(core: &Hypercore, request: u64, fork: u64) -> WireMessage {
    WireMessage::Data(crate::messages::WireData::from_proof(
        request,
        crate::messages::Proof {
            fork,
            block: None,
            hash: None,
            seek: None,
            upgrade: None,
            manifest: core.manifest().cloned(),
        },
    ))
}

fn matches_pending(pending: &Pending, data: &crate::messages::WireData) -> bool {
    if let Some(block) = &data.block
        && pending
            .block
            .is_none_or(|requested| requested.index != block.index)
    {
        return false;
    }
    if let Some(hash) = &data.hash
        && pending
            .hash
            .is_none_or(|requested| requested.index != hash.index)
    {
        return false;
    }
    if let Some(seek) = &data.seek
        && pending
            .seek
            .is_none_or(|requested| requested.bytes != seek.bytes)
    {
        return false;
    }
    if data.upgrade.is_some() && pending.upgrade.is_none() {
        return false;
    }
    true
}

fn max_missing_nodes(index: u64, length: u64) -> Result<u64, HypercoreError> {
    let head = length
        .checked_mul(2)
        .ok_or_else(|| HypercoreError::BadArgument {
            context: "Remote tree length overflow".into(),
        })?;
    if index > MAX_TREE_INDEX || head > MAX_TREE_INDEX {
        return Err(HypercoreError::BadArgument {
            context: "Remote tree exceeds Merkle storage address space".into(),
        });
    }
    let mut iter = flat_tree::Iterator::new(index);
    let right_span = iter
        .index()
        .checked_add(iter.factor() / 2)
        .and_then(|n| n.checked_sub(1))
        .ok_or_else(|| HypercoreError::BadArgument {
            context: "Flat-tree span overflow".into(),
        })?;
    if right_span >= head {
        return Ok(0);
    }

    let mut roots = Vec::new();
    flat_tree::full_roots(head, &mut roots);
    if roots.contains(&index) {
        return Ok(0);
    }

    iter.parent();
    let mut count = 0u64;
    while !iter.contains(head) {
        count = count
            .checked_add(1)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Missing-node count overflow".into(),
            })?;
        iter.parent();
    }
    Ok(count)
}

fn upgrade_length(upgrade: &crate::messages::DataUpgrade) -> Result<u64, HypercoreError> {
    if let Some(last) = upgrade.additional_nodes.last() {
        return flat_tree::right_span(last.index)
            .checked_div(2)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Upgrade proof length overflow".into(),
            });
    }
    upgrade
        .start
        .checked_add(upgrade.length)
        .ok_or_else(|| HypercoreError::BadArgument {
            context: "Upgrade proof length overflow".into(),
        })
}

fn local_availability(
    core: &Hypercore,
    want: WireWant,
) -> Result<Vec<WireMessage>, HypercoreError> {
    let contig = core.contiguous_length().min(core.length());

    let want_end =
        want.start
            .checked_add(want.length)
            .ok_or_else(|| HypercoreError::BadArgument {
                context: "Want range overflow".into(),
            })?;

    if want_end < contig || core.length() == contig || (want.any && want.start < contig) {
        return Ok(vec![WireMessage::Range(WireRange {
            drop: false,
            start: 0,
            length: contig,
        })]);
    }

    let length = if want.start >= core.length() {
        0
    } else {
        want.length.min(core.length() - want.start)
    };

    if want.any {
        return Ok(core
            .next_available(want.start)?
            .filter(|&bit| want.start.checked_add(length).is_some_and(|end| bit < end))
            .map_or_else(Vec::new, |bit| {
                vec![WireMessage::Range(WireRange {
                    drop: false,
                    start: bit,
                    length: 1,
                })]
            }));
    }

    Ok(core
        .availability_bitfields(want.start, length)?
        .into_iter()
        .map(WireMessage::Bitfield)
        .collect())
}

fn invalid_request_backoff(times: usize) -> Duration {
    Duration::from_millis(if times < 2 {
        200
    } else if times < 5 {
        500
    } else if times < 40 {
        1_000
    } else {
        5_000
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_small_wants_mode_selects_js_small_batch_width() {
        let compat = Peer::new(false, [0u8; 64]);
        let small = Peer::new_with_small_wants(false, [0u8; 64], true);
        assert_eq!(compat.wants.batch_bits(), 2_097_152);
        assert_eq!(small.wants.batch_bits(), 4_096);
    }

    async fn compatible_writer_and_reader() -> (Hypercore, Hypercore) {
        let writer = crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap();
        let key = *writer.key();
        let manifest = writer.manifest().expect("generated manifest").clone();
        let reader = crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap())
            .key(key)
            .manifest(manifest)
            .build()
            .await
            .unwrap();
        (writer, reader)
    }

    #[async_std::test]
    async fn high_level_request_events_map_to_wire_requests() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer
            .append_batch([b"hello".as_slice(), b"world"])
            .await
            .unwrap();

        let mut peer = Peer::new(false, [7u8; 64]);
        peer.remote_fork = writer.fork();
        peer.remote_length = writer.length();
        peer.remote_ack_length = reader.length();
        peer.remote_can_upgrade = true;
        peer.remote_uploading = true;
        peer.remote_seeks = true;
        peer.remote_has_manifest = true;
        peer.remote_contiguous_length = writer.length();

        let (mut get_result, _) = async_broadcast::broadcast::<()>(1);
        get_result.set_await_active(false);
        let block = peer
            .request_event(
                &mut reader,
                &Event::Get(crate::replication::events::Get {
                    index: 1,
                    get_result,
                }),
            )
            .await
            .unwrap()
            .expect("block request");
        let block_id = match &block {
            WireMessage::Request(request) => request.id,
            _ => panic!("block request frame"),
        };
        assert!(matches!(
            &block,
            WireMessage::Request(WireRequest {
                block: Some(RequestBlock { index: 1, .. }),
                upgrade: Some(RequestUpgrade {
                    start: 0,
                    length: 2
                }),
                ..
            })
        ));
        assert!(
            peer.request_event(
                &mut reader,
                &Event::Get(crate::replication::events::Get {
                    index: 1,
                    get_result: async_broadcast::broadcast::<()>(1).0
                }),
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(peer.cancel(block_id).is_some());

        let seek = peer
            .request_event(
                &mut reader,
                &Event::Seek(crate::replication::events::Seek {
                    bytes: 5,
                    padding: 8,
                    start: 0,
                    end: 0,
                }),
            )
            .await
            .unwrap()
            .expect("seek request");
        let seek_id = match &seek {
            WireMessage::Request(request) => request.id,
            _ => panic!("seek request frame"),
        };
        assert!(matches!(
            &seek,
            WireMessage::Request(WireRequest {
                seek: Some(RequestSeek {
                    bytes: 5,
                    padding: 8
                }),
                ..
            })
        ));
        assert!(
            peer.request_event(
                &mut reader,
                &Event::Seek(crate::replication::events::Seek {
                    bytes: 5,
                    padding: 8,
                    start: 0,
                    end: 0
                }),
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(peer.cancel(seek_id).is_some());

        let upgrade = peer
            .request_event(
                &mut reader,
                &Event::Upgrade(crate::replication::events::Upgrade {}),
            )
            .await
            .unwrap()
            .expect("upgrade request");
        assert!(matches!(
            upgrade,
            WireMessage::Request(WireRequest {
                upgrade: Some(RequestUpgrade {
                    start: 0,
                    length: 2
                }),
                ..
            })
        ));
        assert!(
            peer.request_event(
                &mut reader,
                &Event::Upgrade(crate::replication::events::Upgrade {})
            )
            .await
            .unwrap()
            .is_none()
        );

        let manifest_writer =
            crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap())
                .build()
                .await
                .unwrap();
        let key = *manifest_writer.key();
        let mut manifest_reader =
            crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap())
                .key(key)
                .build()
                .await
                .unwrap();
        assert!(manifest_reader.manifest().is_none());
        let mut manifest_peer = Peer::new(false, [8u8; 64]);
        manifest_peer.remote_uploading = true;
        manifest_peer.remote_has_manifest = true;
        manifest_peer.remote_length = 0;
        let manifest_request = manifest_peer
            .request_event(
                &mut manifest_reader,
                &Event::Upgrade(crate::replication::events::Upgrade {}),
            )
            .await
            .unwrap()
            .expect("manifest request");
        assert!(matches!(
            manifest_request,
            WireMessage::Request(WireRequest {
                block: None,
                hash: None,
                seek: None,
                upgrade: None,
                manifest: true,
                ..
            })
        ));
        assert!(
            manifest_peer
                .request_event(
                    &mut manifest_reader,
                    &Event::Upgrade(crate::replication::events::Upgrade {})
                )
                .await
                .unwrap()
                .is_none()
        );
    }

    #[async_std::test]
    async fn sparse_get_advertises_want_before_requesting_block() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer.append(b"hello").await.unwrap();

        let mut peer = Peer::new(false, [9u8; 64]);
        peer.remote_fork = writer.fork();
        peer.remote_length = writer.length();
        peer.remote_uploading = true;
        peer.remote_can_upgrade = true;
        peer.remote_ack_length = reader.length();

        let event = Event::Get(crate::replication::events::Get {
            index: 0,
            get_result: async_broadcast::broadcast::<()>(1).0,
        });
        let first = peer
            .request_event_batch(&mut reader, &event, false, 0, None, false, false, None)
            .await
            .unwrap();
        assert!(matches!(
            first.as_slice(),
            [WireMessage::Want(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })]
        ));
        assert!(
            peer.request_event_batch(&mut reader, &event, false, 0, None, false, false, None)
                .await
                .unwrap()
                .is_empty()
        );

        peer.remote_contiguous_length = 1;
        let request = peer
            .request_event_batch(&mut reader, &event, false, 0, None, false, false, None)
            .await
            .unwrap();
        assert!(
            matches!(
                request.as_slice(),
                [WireMessage::Request(WireRequest {
                    block: Some(RequestBlock { index: 0, .. }),
                    ..
                })]
            ),
            "unexpected sparse request batch: {request:?}",
        );
        assert!(peer.want_handles.contains_key(&PendingRequest::Get(0)));
        assert!(peer.clear_request_wants(PendingRequest::Get(0)).is_empty());
        assert!(!peer.want_handles.contains_key(&PendingRequest::Get(0)));
        peer.remote_fork = writer.fork().saturating_add(1);
        assert!(
            peer.request_event_batch(&mut reader, &event, false, 0, None, false, false, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!peer.want_handles.contains_key(&PendingRequest::Get(0)));
    }

    #[test]
    fn seek_any_want_is_released_with_unwant_on_request_gc() {
        let mut peer = Peer::new(false, [0x3a; 64]);
        let request = PendingRequest::Seek {
            id: 1,
            bytes: 123,
            padding: 8,
            start: 17,
            end: 33,
        };
        let handle = peer.want_handle(request);
        assert_eq!(
            peer.wants.add_any_range(17, 16, handle),
            Some(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })
        );
        assert_eq!(
            peer.clear_request_wants(request),
            vec![WireMessage::Unwant(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })]
        );
        assert!(!peer.want_handles.contains_key(&request));
    }

    #[async_std::test]
    async fn upgrade_can_include_latest_oob_block_like_js() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer.append_batch([b"a".as_slice(), b"b"]).await.unwrap();

        let mut peer = Peer::new(false, [10u8; 64]);
        peer.remote_fork = writer.fork();
        peer.remote_length = writer.length();
        peer.remote_ack_length = reader.length();
        peer.remote_can_upgrade = true;
        peer.remote_uploading = true;
        peer.remote_contiguous_length = writer.length();

        let frames = peer
            .request_event_batch(
                &mut reader,
                &Event::Upgrade(crate::replication::events::Upgrade {}),
                true,
                0,
                None,
                false,
                false,
                None,
            )
            .await
            .unwrap();
        assert!(matches!(
            frames.as_slice(),
            [WireMessage::Request(WireRequest {
                block: Some(RequestBlock { index: 1, .. }),
                upgrade: Some(RequestUpgrade {
                    start: 0,
                    length: 2
                }),
                ..
            })]
        ));
    }

    #[async_std::test]
    async fn zero_length_sync_eagerly_requests_missing_manifest() {
        let writer = crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap();
        let key = *writer.key();
        let mut reader = crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap())
            .key(key)
            .build()
            .await
            .unwrap();
        assert!(reader.manifest().is_none());

        let mut peer = Peer::new(false, [9u8; 64]);
        let step = peer
            .on_message(
                &mut reader,
                WireMessage::Sync(WireSync {
                    fork: 0,
                    length: 0,
                    remote_length: 0,
                    can_upgrade: true,
                    uploading: true,
                    downloading: true,
                    has_manifest: true,
                    allow_push: false,
                }),
            )
            .await
            .unwrap();
        assert!(matches!(
            step.outgoing.as_slice(),
            [WireMessage::Request(WireRequest {
                block: None,
                hash: None,
                seek: None,
                upgrade: None,
                manifest: true,
                ..
            })]
        ));
    }

    #[async_std::test]
    async fn peers_complete_handshake_upgrade_and_block_transfer() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer
            .append_batch([b"hello".as_slice(), b"world"])
            .await
            .unwrap();
        assert_eq!(reader.length(), 0);

        let handshake_hash = [0x42; 64];
        let mut writer_peer = Peer::new(true, handshake_hash);
        let mut reader_peer = Peer::new(false, handshake_hash);
        let writer_handshake = writer_peer.local_handshake(&writer);
        let reader_handshake = reader_peer.local_handshake(&reader);
        writer_peer
            .accept_handshake(&writer, &reader_handshake)
            .unwrap();
        reader_peer
            .accept_handshake(&reader, &writer_handshake)
            .unwrap();

        let writer_sync = writer_peer.sync(&writer, true, false).expect("writer sync");
        let reader_step = reader_peer
            .on_message(&mut reader, writer_sync)
            .await
            .unwrap();
        let upgrade_request = reader_step
            .outgoing
            .into_iter()
            .find(|message| matches!(message, WireMessage::Request(_)))
            .expect("upgrade request");
        writer_peer
            .on_message(&mut writer, upgrade_request)
            .await
            .unwrap();
        let uploads = writer_peer.drain_uploads(&mut writer, 8).await.unwrap();
        assert_eq!(uploads.len(), 1);
        let applied = reader_peer
            .on_message(&mut reader, uploads.into_iter().next().unwrap())
            .await
            .unwrap();
        assert!(
            applied
                .events
                .iter()
                .any(|event| matches!(event, PeerEvent::Data { applied: true, .. }))
        );
        assert_eq!(reader.length(), 2);
        assert!(!reader.has(0));

        let nodes = reader.missing_nodes(0).await.unwrap();
        let block_request = reader_peer.request_block(&reader, 0, nodes, 0);
        writer_peer
            .on_message(&mut writer, block_request)
            .await
            .unwrap();
        let uploads = writer_peer.drain_uploads(&mut writer, 8).await.unwrap();
        assert_eq!(uploads.len(), 1);
        let applied = reader_peer
            .on_message(&mut reader, uploads.into_iter().next().unwrap())
            .await
            .unwrap();
        assert!(
            applied
                .events
                .iter()
                .any(|event| matches!(event, PeerEvent::Data { .. }))
        );
        assert_eq!(reader.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(reader.get(1).await.unwrap(), None);
    }

    #[async_std::test]
    async fn negotiated_push_transfers_unrequested_block() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer
            .append_batch([b"hello".as_slice(), b"world"])
            .await
            .unwrap();
        let head = writer
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 2,
                }),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(reader.verify_and_apply_proof(&head).await.unwrap());
        assert_eq!(reader.length(), 2);
        assert!(!reader.has(0));

        let handshake_hash = [0x24; 64];
        let mut writer_peer = Peer::new(true, handshake_hash);
        let mut reader_peer = Peer::new(false, handshake_hash);
        writer_peer
            .accept_handshake(&writer, &reader_peer.local_handshake(&reader))
            .unwrap();
        reader_peer
            .accept_handshake(&reader, &writer_peer.local_handshake(&writer))
            .unwrap();

        // Learn each other's current head and explicitly negotiate push from writer to reader.
        let writer_sync = writer_peer.sync(&writer, true, false).unwrap();
        reader_peer
            .on_message(&mut reader, writer_sync)
            .await
            .unwrap();
        let reader_sync = reader_peer.sync(&reader, true, true).unwrap();
        writer_peer
            .on_message(&mut writer, reader_sync)
            .await
            .unwrap();

        let pushed = writer_peer
            .push(&mut writer, 0)
            .await
            .unwrap()
            .expect("push proof");
        let step = reader_peer.on_message(&mut reader, pushed).await.unwrap();
        assert!(
            step.events
                .iter()
                .any(|event| matches!(event, PeerEvent::Data { request: 0, .. }))
        );
        assert_eq!(reader.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(reader.get(1).await.unwrap(), None);
    }

    #[async_std::test]
    async fn missing_requested_block_still_returns_nodata_after_public_proof_fix() {
        let (mut writer, reader) = compatible_writer_and_reader().await;
        writer.append(b"hello").await.unwrap();
        writer.clear(0, 1).await.unwrap();

        let handshake_hash = [0x31; 64];
        let mut writer_peer = Peer::new(true, handshake_hash);
        let mut reader_peer = Peer::new(false, handshake_hash);
        writer_peer
            .accept_handshake(&writer, &reader_peer.local_handshake(&reader))
            .unwrap();
        reader_peer
            .accept_handshake(&reader, &writer_peer.local_handshake(&writer))
            .unwrap();

        let request = reader_peer.request_block(&reader, 0, 0, 0);
        writer_peer.on_message(&mut writer, request).await.unwrap();
        let uploads = writer_peer.drain_uploads(&mut writer, 8).await.unwrap();

        assert_eq!(
            uploads,
            vec![WireMessage::NoData(WireNoData {
                request: 1,
                reason: NOT_AVAILABLE
            })]
        );
    }

    #[test]
    fn availability_merges_and_splits_without_per_bit_storage() {
        let mut a = RemoteAvailability::default();
        a.add(10, 10);
        a.add(5, 5);
        a.add(20, 5);
        assert!(a.has(5));
        assert!(a.has(24));
        a.remove(12, 8);
        assert!(a.has(11));
        assert!(!a.has(12));
        assert!(a.has(20));
        assert_eq!(a.first_present(12, 30), Some(20));
    }

    #[test]
    fn bitfield_updates_are_authoritative() {
        let mut a = RemoteAvailability::default();
        a.add(0, 64);
        a.insert_bitfield(0, &[0b101]);
        assert!(a.has(0));
        assert!(!a.has(1));
        assert!(a.has(2));
        assert!(!a.has(31));
    }

    #[test]
    fn contiguous_prefix_is_separate_from_explicit_remote_bits() {
        let mut peer = Peer::new(false, [0; 64]);
        peer.remote_contiguous_length = 100;
        assert_eq!(peer.remote_contiguous_length(), 100);

        // A later bitfield page is authoritative from its start onward. It must
        // not inherit the old contiguous Range announcement.
        peer.remote_contiguous_length = 50;
        peer.availability.insert_bitfield(50, &[u32::MAX]);
        assert_eq!(peer.remote_contiguous_length(), 82);
        assert!(peer.remote_has_block(81));
        assert!(!peer.remote_has_block(82));
    }

    #[test]
    fn remote_request_queue_prioritizes_positive_requests_and_replaces_duplicate_ids() {
        fn request(id: u64, priority: u64, index: u64) -> WireRequest {
            WireRequest {
                id,
                fork: 0,
                block: Some(RequestBlock { index, nodes: 0 }),
                hash: None,
                seek: None,
                upgrade: None,
                manifest: false,
                priority,
            }
        }

        let mut peer = Peer::new(false, [0; 64]);
        peer.queue_remote_request(request(1, 0, 1));
        peer.queue_remote_request(request(2, 1, 2));
        peer.queue_remote_request(request(3, 9, 3));
        peer.queue_remote_request(request(2, 1, 4));
        assert_eq!(peer.queued_uploads(), 3);

        // JS pops positive-priority requests from the end of its priority
        // stack before touching the normal FIFO queue. Replacing id=2 removes
        // the stale entry and appends the replacement at the new stack tail.
        let overwritten = peer
            .next_remote_request()
            .expect("overwritten priority request");
        assert_eq!(
            (overwritten.id, overwritten.block.expect("block").index),
            (2, 4)
        );

        let priority = peer.next_remote_request().expect("older priority request");
        assert_eq!((priority.id, priority.block.expect("block").index), (3, 3));

        let normal = peer.next_remote_request().expect("normal FIFO request");
        assert_eq!((normal.id, normal.block.expect("block").index), (1, 1));
        assert!(peer.next_remote_request().is_none());

        assert!(peer.cancel_remote_request(1));
        assert!(!peer.cancel_remote_request(1));
        assert_eq!(peer.queued_uploads(), 2); // ids 2 and 3 remain live until fulfillment
    }

    #[test]
    fn invalid_request_backoff_matches_javascript_thresholds() {
        assert_eq!(invalid_request_backoff(1), Duration::from_millis(200));
        assert_eq!(invalid_request_backoff(2), Duration::from_millis(500));
        assert_eq!(invalid_request_backoff(4), Duration::from_millis(500));
        assert_eq!(invalid_request_backoff(5), Duration::from_millis(1_000));
        assert_eq!(invalid_request_backoff(39), Duration::from_millis(1_000));
        assert_eq!(invalid_request_backoff(40), Duration::from_millis(5_000));
        assert_eq!(invalid_request_backoff(63), Duration::from_millis(5_000));
    }

    #[test]
    fn request_zero_is_a_live_conflict_probe_request() {
        let mut peer = Peer::new(false, [0; 64]);
        let request = WireRequest {
            id: 0,
            fork: 3,
            block: None,
            hash: None,
            seek: None,
            upgrade: Some(RequestUpgrade {
                start: 0,
                length: 8,
            }),
            manifest: false,
            priority: 0,
        };
        peer.queue_remote_request(request.clone());
        assert_eq!(peer.queued_uploads(), 1);
        assert_eq!(peer.next_remote_request(), Some(request));
    }

    #[async_std::test]
    async fn completed_request_ids_are_reused_like_javascript() -> Result<(), HypercoreError> {
        use crate::{HypercoreBuilder, Storage};

        let mut core = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        let mut peer = Peer::new(false, [0; 64]);
        let WireMessage::Request(first) = peer.request_block(&core, 0, 0, 0) else {
            panic!("request")
        };
        assert_eq!(first.id, 1);

        peer.on_message(
            &mut core,
            WireMessage::NoData(crate::messages::WireNoData {
                request: first.id,
                reason: NOT_AVAILABLE,
            }),
        )
        .await?;

        let WireMessage::Request(second) = peer.request_block(&core, 0, 0, 0) else {
            panic!("request")
        };
        assert_eq!(second.id, 1);
        Ok(())
    }

    #[async_std::test]
    async fn cancelled_request_id_waits_for_later_roundtrip_before_reuse()
    -> Result<(), HypercoreError> {
        use crate::{HypercoreBuilder, Storage};

        let mut core = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        let mut peer = Peer::new(false, [0; 64]);
        let WireMessage::Request(first) = peer.request_block(&core, 0, 0, 0) else {
            panic!("request")
        };
        assert_eq!(first.id, 1);
        assert!(peer.cancel(first.id).is_some());

        let WireMessage::Request(second) = peer.request_block(&core, 0, 0, 0) else {
            panic!("request")
        };
        assert_eq!(second.id, 2);
        peer.on_message(
            &mut core,
            WireMessage::NoData(crate::messages::WireNoData {
                request: second.id,
                reason: NOT_AVAILABLE,
            }),
        )
        .await?;

        // The later roundtrip proves the cancellation has crossed the ordered
        // channel. JS then pushes id=1 after id=2, so its LIFO free list returns 1.
        let WireMessage::Request(third) = peer.request_block(&core, 0, 0, 0) else {
            panic!("request")
        };
        assert_eq!(third.id, 1);
        Ok(())
    }

    #[test]
    fn response_matching_allows_partial_proofs_but_not_extra_components() {
        let pending = Pending {
            roundtrip_tick: 0,
            fork: 4,
            block: Some(RequestBlock { index: 7, nodes: 2 }),
            hash: None,
            seek: None,
            upgrade: Some(RequestUpgrade {
                start: 0,
                length: 9,
            }),
            manifest: false,
        };
        let partial = crate::messages::WireData {
            request: 11,
            fork: 4,
            block: Some(crate::messages::DataBlock {
                index: 7,
                value: Some(vec![1]),
                nodes: vec![],
            }),
            hash: None,
            seek: None,
            upgrade: None,
            manifest: None,
        };
        assert!(matches_pending(&pending, &partial));

        let mut extra = partial;
        extra.hash = Some(crate::messages::DataHash {
            index: 14,
            nodes: vec![],
        });
        assert!(!matches_pending(&pending, &extra));
    }

    #[test]
    fn extension_names_are_elided_only_when_repeated() {
        let mut peer = Peer::new(false, [0; 64]);
        let WireMessage::Extension(first) = peer.extension("chat", vec![1]) else {
            panic!("extension")
        };
        let WireMessage::Extension(second) = peer.extension("chat", vec![2]) else {
            panic!("extension")
        };
        let WireMessage::Extension(third) = peer.extension("other", vec![3]) else {
            panic!("extension")
        };
        assert_eq!(first.name, "chat");
        assert!(second.name.is_empty());
        assert_eq!(third.name, "other");
    }

    #[test]
    fn missing_nodes_rejects_unrepresentable_remote_tree() {
        let invalid_length = MAX_TREE_INDEX / 2 + 1;
        let err = max_missing_nodes(0, invalid_length)
            .expect_err("remote length outside Merkle storage must be rejected");
        assert!(matches!(err, HypercoreError::BadArgument { .. }));
    }

    #[test]
    fn remote_wants_match_js_validation_and_caps() {
        let mut wants = RemoteWants::default();
        assert!(wants.add(WireWant {
            start: 64,
            length: 64,
            any: false
        }));
        assert!(wants.has(64));
        assert!(wants.has_range(64, 2));
        assert!(wants.remove(WireWant {
            start: 64,
            length: 64,
            any: false
        }));
        assert!(!wants.has(64));

        // Invalid batch shapes are accepted by JS by promoting the peer to
        // `all`, whereas ranges above MAX_RANGE are rejected outright.
        assert!(wants.add(WireWant {
            start: 1,
            length: 63,
            any: false
        }));
        assert!(wants.all);

        let mut oversized = RemoteWants::default();
        assert!(!oversized.add(WireWant {
            start: 0,
            length: MAX_REMOTE_WANT_RANGE + 1,
            any: false,
        }));
        assert!(!oversized.all);
    }
    #[async_std::test]
    async fn peers_replicate_upgrade_block_reorg_and_push_end_to_end() -> Result<(), HypercoreError>
    {
        use crate::{HypercoreBuilder, Storage};
        use std::collections::VecDeque;

        async fn pump(
            writer: &mut Hypercore,
            writer_peer: &mut Peer,
            receiver: &mut Hypercore,
            receiver_peer: &mut Peer,
            first_to_writer: bool,
            first: WireMessage,
        ) -> Result<(), HypercoreError> {
            let mut queue = VecDeque::from([(first_to_writer, first)]);
            let mut turns = 0usize;
            while let Some((to_writer, message)) = queue.pop_front() {
                turns += 1;
                assert!(turns < 128, "peer message pump failed to converge");
                if to_writer {
                    let step = writer_peer.on_message(writer, message).await?;
                    queue.extend(step.outgoing.into_iter().map(|message| (false, message)));
                    let uploads = writer_peer.drain_uploads(writer, 64).await?;
                    queue.extend(uploads.into_iter().map(|message| (false, message)));
                } else {
                    let step = receiver_peer.on_message(receiver, message).await?;
                    queue.extend(step.outgoing.into_iter().map(|message| (true, message)));
                    let uploads = receiver_peer.drain_uploads(receiver, 64).await?;
                    queue.extend(uploads.into_iter().map(|message| (true, message)));
                }
            }
            Ok(())
        }

        let mut writer = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        writer
            .append_batch([b"a".as_slice(), b"b".as_slice(), b"c".as_slice()])
            .await?;
        let key = *writer.key();
        let mut receiver = HypercoreBuilder::new(Storage::new_memory().await?)
            .key(key)
            .compat(writer.compat())
            .build()
            .await?;

        let handshake_hash = [42; 64];
        let mut writer_peer = Peer::new(true, handshake_hash);
        let mut receiver_peer = Peer::new(false, handshake_hash);
        let writer_handshake = writer_peer.local_handshake(&writer);
        let receiver_handshake = receiver_peer.local_handshake(&receiver);
        receiver_peer.accept_handshake(&receiver, &writer_handshake)?;
        writer_peer.accept_handshake(&writer, &receiver_handshake)?;

        let sync = writer_peer.sync(&writer, true, false).expect("writer sync");
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            false,
            sync,
        )
        .await?;
        assert_eq!((receiver.fork(), receiver.length()), (0, 3));
        assert!(receiver.manifest().is_some());

        let nodes = receiver.missing_nodes(1).await?;
        let request = receiver_peer.request_block(&receiver, 1, nodes, 0);
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            true,
            request,
        )
        .await?;
        assert_eq!(receiver.get(1).await?.as_deref(), Some(b"b".as_slice()));

        writer.truncate(1).await?;
        writer
            .append_batch([b"B".as_slice(), b"C".as_slice()])
            .await?;
        let sync = writer_peer.sync(&writer, true, false).expect("fork sync");
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            false,
            sync,
        )
        .await?;
        assert_eq!((receiver.fork(), receiver.length()), (1, 3));
        assert_eq!(receiver.get(0).await?.as_deref(), None);
        assert_eq!(receiver.get(1).await?.as_deref(), None);

        // Negotiate push in the receiver -> writer sync, then push a newly
        // appended block without a request id. The pushed proof also upgrades
        // the receiver's authenticated length.
        let sync = receiver_peer
            .sync(&receiver, true, true)
            .expect("receiver sync");
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            true,
            sync,
        )
        .await?;
        assert!(writer_peer.remote_allow_push);
        writer.append(b"D").await?;
        let pushed = writer_peer.push(&mut writer, 3).await?.expect("push proof");
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            false,
            pushed,
        )
        .await?;
        assert_eq!((receiver.fork(), receiver.length()), (1, 4));
        assert_eq!(receiver.get(3).await?.as_deref(), Some(b"D".as_slice()));
        Ok(())
    }
}
