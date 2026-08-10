//! Stateful Hypercore 11 replication peer logic.
//!
//! This layer is deliberately transport agnostic: feed decoded [`WireMessage`]s
//! into [`Peer::on_message`] and send the returned messages on the same Protomux
//! channel. SecretStream/Protomux I/O therefore never owns Merkle or request
//! state, keeping the hot core free of extra reference-counted wrappers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::{Hypercore, HypercoreError};
use crate::core::ConflictCheck;
use crate::tree::ReorgBatch;
use crate::crypto::replicate_capability;
use crate::messages::{
    RequestBlock, RequestSeek, RequestUpgrade, WireCancel, WireExtension, WireHandshake,
    WireNoData, WireRange, WireRequest, WireSync, WireWant,
};

use super::wire::WireMessage;

/// `noData` reason used when requested data is unavailable.
pub const NOT_AVAILABLE: u64 = 1;
/// `noData` reason used for malformed or unsupported requests.
pub const INVALID_REQUEST: u64 = 2;

/// Observations returned to the application while processing peer messages.
#[derive(Debug, Clone, PartialEq)]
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
    },
    /// Remote proof data failed protocol/authentication verification.
    InvalidData {
        /// Request identifier associated with the invalid proof.
        request: u64,
        /// Verification error description.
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
    #[cfg(test)]
    fn has_any(&self, start: u64, length: u64) -> bool {
        let Some(any) = self.any.as_ref() else { return self.all };
        let e = start.saturating_add(length);
        for range in any {
            let end = range.start.saturating_add(range.length);
            if range.start <= start && start < end { return true; }
            if range.start < e && e <= end { return true; }
        }
        self.all
    }

    #[cfg(test)]
    fn has_range(&self, start: u64, length: u64) -> bool {
        if self.any.is_some() && self.has_any(start, length) { return true; }
        if length == 1 { return self.has(start); }

        let smallest = self.batches.iter().map(|batch| batch.length).min();
        let Some(smallest) = smallest else { return self.all };
        let r = start & (smallest - 1);
        let end = start.saturating_add(length);
        let mut max = 3usize;
        let mut i = start - r;
        while i < end {
            if max == 0 { return true; }
            max -= 1;
            if self.has(i) { return true; }
            i = i.saturating_add(smallest);
        }
        self.all
    }

    #[cfg(test)]
    fn has(&self, index: u64) -> bool {
        for batch in &self.batches {
            let block = (index - (index & (batch.length - 1))) / batch.length;
            if batch.ranges.contains(&block) { return true; }
        }
        self.all
    }

    fn add(&mut self, range: WireWant) -> bool {
        if range.any {
            let any = self.any.get_or_insert_with(Vec::new);
            if any.len() < MAX_REMOTE_ANY_WANTS { any.push(range); } else { self.all = true; }
            return true;
        }

        if range.length > MAX_REMOTE_WANT_RANGE { return false; }
        if !valid_remote_want_batch(range) {
            self.all = true;
            return true;
        }
        if self.size >= MAX_REMOTE_WANTS {
            self.all = true;
            return true;
        }

        if let Some(batch) = self.batches.iter_mut().find(|batch| batch.length == range.length) {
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
        self.batches.push(RemoteWantBatch { length: range.length, ranges });
        self.size += 1;
        true
    }

    fn remove(&mut self, range: WireWant) -> bool {
        if range.any {
            let Some(any) = self.any.as_mut() else { return false };
            let Some(index) = any.iter().position(|a| a.start == range.start && a.length == range.length) else {
                return false;
            };
            any.swap_remove(index);
            return true;
        }

        if !valid_remote_want_batch(range) { return false; }
        let Some(index) = self.batches.iter().position(|batch| batch.length == range.length) else {
            return false;
        };
        let block = range.start / range.length;
        let removed = self.batches[index].ranges.remove(&block);
        if removed { self.size -= 1; }
        if self.batches[index].ranges.is_empty() { self.batches.swap_remove(index); }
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
        self.ranges.range(..=index).next_back().is_some_and(|(&start, &end)| start <= index && index < end)
    }

    /// Add a half-open available range, merging adjacent intervals.
    pub fn add(&mut self, start: u64, length: u64) {
        if length == 0 { return; }
        let mut start = start;
        let mut end = start.saturating_add(length);

        if let Some((&s, &e)) = self.ranges.range(..=start).next_back()
            && e >= start
        {
            start = s;
            end = end.max(e);
            self.ranges.remove(&s);
        }

        loop {
            let Some((&s, &e)) = self.ranges.range(start..).next() else { break };
            if s > end { break; }
            end = end.max(e);
            self.ranges.remove(&s);
        }
        self.ranges.insert(start, end);
    }

    /// Remove a half-open available range.
    pub fn remove(&mut self, start: u64, length: u64) {
        if length == 0 { return; }
        let end = start.saturating_add(length);
        let overlaps: Vec<(u64, u64)> = self.ranges
            .range(..end)
            .filter_map(|(&s, &e)| (e > start).then_some((s, e)))
            .collect();
        for (s, e) in overlaps {
            self.ranges.remove(&s);
            if s < start { self.ranges.insert(s, start); }
            if e > end { self.ranges.insert(end, e); }
        }
    }

    /// Find the first advertised block in `[start, end)`.
    pub fn first_present(&self, start: u64, end: u64) -> Option<u64> {
        if start >= end { return None; }
        if self.has(start) { return Some(start); }
        self.ranges.range(start..end).next().map(|(&s, _)| s)
    }

    /// Return the contiguous remote prefix represented by sparse intervals.
    pub fn contiguous_length(&self) -> u64 {
        self.ranges.get(&0).copied().unwrap_or(0)
    }

    /// Return the first missing block at or after `start`.
    pub fn first_missing(&self, start: u64) -> u64 {
        self.ranges.range(..=start).next_back().map_or(start, |(&range_start, &end)| {
            if range_start <= start && start < end { end } else { start }
        })
    }

    /// Replace the covered range with an authoritative wire bitfield.
    pub fn insert_bitfield(&mut self, start: u64, words: &[u32]) {
        // A bitfield message is authoritative for its covered range.
        let len = (words.len() as u64).saturating_mul(32);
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
                    (Some(s), false) => { self.add(s, index - s); run = None; }
                    _ => {}
                }
            }
        }
        if let Some(s) = run {
            let end = start.saturating_add(len);
            self.add(s, end.saturating_sub(s));
        }
    }
}

#[derive(Debug, Clone)]
struct Pending {
    fork: u64,
    block: Option<RequestBlock>,
    hash: Option<RequestBlock>,
    seek: Option<RequestSeek>,
    upgrade: Option<RequestUpgrade>,
}

/// State for one `hypercore/alpha` Protomux channel.
#[derive(Debug)]
pub struct Peer {
    is_initiator: bool,
    handshake_hash: [u8; 32],
    next_request: u64,
    pending: HashMap<u64, Pending>,
    remote_requests: HashMap<u64, WireRequest>,
    receiver_queue: VecDeque<WireRequest>,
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
    /// Whether our current tree can be upgraded from the remote's acknowledged prefix.
    can_upgrade: bool,
    /// Sparse block availability learned from the remote peer.
    pub availability: RemoteAvailability,
    remote_wants: RemoteWants,
    pushed_length: u64,
    reorg: Option<ReorgBatch>,
    last_extension_sent: String,
    last_extension_recv: String,
}

impl Peer {
    /// Create state for one Hypercore replication channel.
    pub fn new(is_initiator: bool, handshake_hash: [u8; 32]) -> Self {
        Self {
            is_initiator,
            handshake_hash,
            next_request: 1,
            pending: HashMap::new(),
            remote_requests: HashMap::new(),
            receiver_queue: VecDeque::new(),
            remote_fork: 0,
            remote_length: 0,
            remote_ack_length: 0,
            remote_can_upgrade: false,
            remote_uploading: true,
            remote_downloading: true,
            remote_has_manifest: false,
            remote_allow_push: false,
            remote_seeks: false,
            remote_contiguous_length: 0,
            allow_push: false,
            can_upgrade: true,
            availability: RemoteAvailability::default(),
            remote_wants: RemoteWants::default(),
            pushed_length: 0,
            reorg: None,
            last_extension_sent: String::new(),
            last_extension_recv: String::new(),
        }
    }

    /// Contiguous remote prefix after applying authoritative bitfield corrections.
    pub fn remote_contiguous_length(&self) -> u64 {
        self.availability.first_missing(self.remote_contiguous_length)
    }

    #[inline]
    fn remote_has_block(&self, index: u64) -> bool {
        index < self.remote_contiguous_length || self.availability.has(index)
    }

    fn remote_first_present(&self, start: u64, end: u64) -> Option<u64> {
        if start >= end { return None; }
        if start < self.remote_contiguous_length { return Some(start); }
        self.availability.first_present(start, end)
    }

    /// Handshake sent when opening this core's channel.
    pub fn local_handshake(&self, core: &Hypercore) -> WireHandshake {
        WireHandshake {
            seeks: true,
            capability: replicate_capability(self.is_initiator, core.key(), &self.handshake_hash),
        }
    }

    /// Authenticate the remote channel handshake and learn seek support.
    pub fn accept_handshake(&mut self, core: &Hypercore, handshake: &WireHandshake) -> Result<(), HypercoreError> {
        let expected = replicate_capability(!self.is_initiator, core.key(), &self.handshake_hash);
        if handshake.capability != expected {
            return Err(HypercoreError::InvalidOperation { context: "invalid replication capability".into() });
        }
        self.remote_seeks = handshake.seeks;
        Ok(())
    }

    /// Current local sync state. `remote_length` acknowledges the remote only
    /// while both peers are on the same fork, matching Hypercore JS.
    pub fn sync(&mut self, core: &Hypercore, downloading: bool, allow_push: bool) -> Option<WireMessage> {
        if core.repair_mode() {
            return None;
        }
        self.allow_push = allow_push;
        let info = core.info();
        Some(WireMessage::Sync(WireSync {
            fork: info.fork,
            length: info.length,
            remote_length: if info.fork == self.remote_fork { self.remote_length } else { 0 },
            can_upgrade: info.fork == self.remote_fork && self.can_upgrade,
            uploading: true,
            downloading,
            has_manifest: !core.compat() && core.manifest().is_some(),
            allow_push,
        }))
    }

    fn alloc_request(&mut self, mut request: WireRequest) -> WireMessage {
        let id = self.next_request;
        self.next_request = self.next_request.checked_add(1).unwrap_or(1);
        if self.next_request == 0 { self.next_request = 1; }
        request.id = id;
        self.pending.insert(id, Pending {
            fork: request.fork,
            block: request.block,
            hash: request.hash,
            seek: request.seek,
            upgrade: request.upgrade,
        });
        WireMessage::Request(request)
    }

    /// Allocate and encode a block proof request.
    pub fn request_block(&mut self, core: &Hypercore, index: u64, nodes: u64, priority: u64) -> WireMessage {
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
    pub fn request_seek(&mut self, core: &Hypercore, bytes: u64, padding: u64, priority: u64) -> WireMessage {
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
    pub fn request_upgrade(&mut self, core: &Hypercore, start: u64, length: u64, priority: u64) -> WireMessage {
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
        let merkle_index = index.checked_mul(2).ok_or_else(|| HypercoreError::BadArgument {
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
            .create_proof_with_manifest(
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
        Ok(Some(WireMessage::Data(crate::messages::WireData::from_proof(0, proof))))
    }

    /// Encode an extension message, eliding consecutive repeated extension names like Hypercore JS.
    pub fn extension(&mut self, name: &str, message: Vec<u8>) -> WireMessage {
        let wire_name = if self.last_extension_sent == name { String::new() } else { name.to_owned() };
        self.last_extension_sent.clear();
        self.last_extension_sent.push_str(name);
        WireMessage::Extension(WireExtension { name: wire_name, message })
    }

    /// Cancel a live locally-issued request.
    pub fn cancel(&mut self, request: u64) -> Option<WireMessage> {
        self.pending.remove(&request)?;
        Some(WireMessage::Cancel(WireCancel { request }))
    }

    fn has_pending_upgrade(&self, fork: u64) -> bool {
        self.pending.values().any(|request| request.fork == fork && request.upgrade.is_some())
    }

    fn has_pending_hash(&self, fork: u64) -> bool {
        self.pending.values().any(|request| request.fork == fork && request.hash.is_some())
    }

    fn conflict_probe(&self, core: &Hypercore) -> Option<WireMessage> {
        let length = core.length().min(self.remote_length);
        (length != 0).then(|| WireMessage::Request(WireRequest {
            id: 0,
            fork: self.remote_fork,
            block: None,
            hash: None,
            seek: None,
            upgrade: Some(RequestUpgrade { start: 0, length }),
            manifest: false,
            priority: 0,
        }))
    }

    fn request_reorg_hash(&mut self, core: &Hypercore) -> Option<WireMessage> {
        let batch = self.reorg.as_ref()?;
        let want = batch.want?;
        let fork = batch.changeset.fork;
        if self.has_pending_hash(fork) || want.start >= want.end {
            return None;
        }
        let index = self.remote_first_present(want.start, want.end)?;
        let index = index.checked_mul(2)?;
        Some(self.alloc_request(WireRequest {
            id: 0,
            fork,
            block: None,
            hash: Some(RequestBlock { index, nodes: want.nodes }),
            seek: None,
            upgrade: None,
            manifest: core.manifest().is_none() && self.remote_has_manifest,
            priority: 0,
        }))
    }

    fn request_reorg_availability(&self) -> Option<WireMessage> {
        let want = self.reorg.as_ref()?.want?;
        (want.start < want.end).then(|| WireMessage::Want(WireWant {
            start: want.start,
            length: want.end - want.start,
            any: true,
        }))
    }


    fn queue_remote_request(&mut self, request: WireRequest) {
        // Hypercore JS has one FIFO receiver queue. Reusing an id cancels the
        // previously queued instance before the replacement is appended, even
        // when the two request payloads are byte-for-byte identical.
        if self.remote_requests.contains_key(&request.id) {
            self.receiver_queue.retain(|queued| queued.id != request.id);
        }
        self.remote_requests.insert(request.id, request.clone());
        self.receiver_queue.push_back(request);
    }

    fn cancel_remote_request(&mut self, request: u64) -> bool {
        let removed = self.remote_requests.remove(&request).is_some();
        if removed {
            self.receiver_queue.retain(|queued| queued.id != request);
        }
        removed
    }

    fn next_remote_request(&mut self) -> Option<WireRequest> {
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
        if core.repair_mode() {
            // Hypercore JS drops outstanding uploads without replying once tree
            // repair mode is active. Keeping them queued would retain stale
            // requests indefinitely because repair mode can persist.
            self.remote_requests.clear();
            self.receiver_queue.clear();
            return Ok(Vec::new());
        }
        if max == 0 {
            return Ok(Vec::new());
        }

        let mut outgoing = Vec::new();
        for _ in 0..max {
            let Some(request) = self.next_remote_request() else { break };
            let id = request.id;
            let queued_request = request.clone();
            let info = core.info();

            let mut request = request;
            if self.remote_allow_push {
                if let Some(upgrade) = request.upgrade.as_mut() {
                    let end = upgrade.start.checked_add(upgrade.length).ok_or_else(|| {
                        HypercoreError::BadArgument { context: "Upgrade request length overflow".into() }
                    })?;
                    if self.pushed_length < end {
                        upgrade.start = self.pushed_length;
                        upgrade.length = end - self.pushed_length;
                    }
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
                    WireMessage::NoData(WireNoData { request: id, reason: NOT_AVAILABLE })
                }
            } else {
                match core.create_proof_with_manifest(
                    request.block,
                    request.hash,
                    request.seek,
                    request.upgrade,
                    request.manifest && !core.compat(),
                ).await {
                    Ok(Some(proof)) => WireMessage::Data(crate::messages::WireData::from_proof(id, proof)),
                    Ok(None) if request.manifest && core.manifest().is_some() => {
                        manifest_only_data(core, id, info.fork)
                    }
                    Ok(None) => WireMessage::NoData(WireNoData { request: id, reason: NOT_AVAILABLE }),
                    Err(HypercoreError::BadArgument { .. } | HypercoreError::InvalidOperation { .. }) => {
                        WireMessage::NoData(WireNoData { request: id, reason: INVALID_REQUEST })
                    }
                    Err(err) => return Err(err),
                }
            };

            if let WireMessage::Data(data) = &response {
                self.record_pushed_upgrade(data.upgrade.as_ref())?;
            }

            if self.remote_requests.get(&id) == Some(&queued_request) {
                self.remote_requests.remove(&id);
                outgoing.push(response);
            }
        }
        Ok(outgoing)
    }

    /// Number of live inbound requests waiting for fulfilment.
    pub fn queued_uploads(&self) -> usize {
        self.remote_requests.len()
    }

    fn record_pushed_upgrade(
        &mut self,
        upgrade: Option<&crate::messages::DataUpgrade>,
    ) -> Result<(), HypercoreError> {
        let Some(upgrade) = upgrade else { return Ok(()) };
        let length = upgrade_length(upgrade)?;
        if length > self.pushed_length {
            self.pushed_length = length;
        }
        Ok(())
    }

    /// Process one decoded Hypercore channel message against the local core.
    pub async fn on_message(&mut self, core: &mut Hypercore, message: WireMessage) -> Result<PeerStep, HypercoreError> {
        let mut step = PeerStep::default();
        match message {
            WireMessage::Sync(sync) => {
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

                if !core.repair_mode() && sync.uploading && sync.fork > core.fork() && sync.length > 0
                    && !self.has_pending_upgrade(sync.fork)
                {
                    step.outgoing.push(self.request_upgrade(core, 0, sync.length, 0));
                } else if !core.repair_mode()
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
                    && data.upgrade.as_ref().is_some_and(|upgrade| upgrade.start == 0)
                {
                    match core.check_conflict(&data.clone().into_proof()).await? {
                        ConflictCheck::Invalid => return Ok(step),
                        ConflictCheck::Conflict => {
                            let length = data.upgrade.as_ref().map_or(0, |upgrade| upgrade.length);
                            step.events.push(PeerEvent::Conflict { length, fork: data.fork });
                            return Ok(step);
                        }
                        ConflictCheck::NoConflict => {}
                    }
                }

                let pending = if request == 0 { None } else { self.pending.remove(&request) };
                let reorg = data.fork > core.fork();

                // Same-fork unsolicited data is accepted only in push mode. Reorg
                // data is deliberately exempt: JS accepts it even without a matching
                // request because it cannot be committed until the reorg is verified.
                if pending.is_none() && !reorg && !self.allow_push {
                    return Ok(step);
                }
                if core.repair_mode() {
                    step.events.push(PeerEvent::NoData { request, reason: NOT_AVAILABLE });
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
                        let batch = self.reorg.take().expect("checked above");
                        applied = core.apply_reorg(batch).await?;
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

                if let Some(pending) = &pending {
                    if !self.allow_push
                        && (pending.fork != data.fork || !matches_pending(pending, &data))
                    {
                        step.events.push(PeerEvent::NoData { request, reason: INVALID_REQUEST });
                        return Ok(step);
                    }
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
                if no.request != 0 && self.pending.remove(&no.request).is_some() {
                    step.events.push(PeerEvent::NoData { request: no.request, reason: no.reason });
                }
            }
            WireMessage::Want(want) => {
                if self.remote_wants.add(want) {
                    step.outgoing.extend(local_availability(core, want));
                }
            }
            WireMessage::Unwant(want) => {
                self.remote_wants.remove(want);
            }
            WireMessage::Bitfield(bits) => {
                if bits.start < self.remote_contiguous_length {
                    self.remote_contiguous_length = bits.start;
                }
                self.availability.insert_bitfield(bits.start, &bits.bitfield);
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

                if !range.drop {
                    if let Some(next) = self.request_reorg_hash(core) {
                        step.outgoing.push(next);
                    }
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
        && pending.block.is_none_or(|requested| requested.index != block.index)
    {
        return false;
    }
    if let Some(hash) = &data.hash
        && pending.hash.is_none_or(|requested| requested.index != hash.index)
    {
        return false;
    }
    if let Some(seek) = &data.seek
        && pending.seek.is_none_or(|requested| requested.bytes != seek.bytes)
    {
        return false;
    }
    if data.upgrade.is_some() && pending.upgrade.is_none() {
        return false;
    }
    true
}

fn max_missing_nodes(index: u64, length: u64) -> Result<u64, HypercoreError> {
    let head = length.checked_mul(2).ok_or_else(|| HypercoreError::BadArgument {
        context: "Remote tree length overflow".into(),
    })?;
    let mut iter = flat_tree::Iterator::new(index);
    let right_span = iter.index().checked_add(iter.factor() / 2).and_then(|n| n.checked_sub(1))
        .ok_or_else(|| HypercoreError::BadArgument { context: "Flat-tree span overflow".into() })?;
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
        count = count.checked_add(1).ok_or_else(|| HypercoreError::BadArgument {
            context: "Missing-node count overflow".into(),
        })?;
        iter.parent();
    }
    Ok(count)
}

fn upgrade_length(upgrade: &crate::messages::DataUpgrade) -> Result<u64, HypercoreError> {
    if let Some(last) = upgrade.additional_nodes.last() {
        return flat_tree::right_span(last.index).checked_div(2).and_then(|n| n.checked_add(1)).ok_or_else(|| {
            HypercoreError::BadArgument { context: "Upgrade proof length overflow".into() }
        });
    }
    upgrade.start.checked_add(upgrade.length).ok_or_else(|| HypercoreError::BadArgument {
        context: "Upgrade proof length overflow".into(),
    })
}

fn local_availability(core: &Hypercore, want: WireWant) -> Vec<WireMessage> {
    let contig = core.contiguous_length().min(core.length());

    if want.start.saturating_add(want.length) < contig
        || core.length() == contig
        || (want.any && want.start < contig)
    {
        return vec![WireMessage::Range(WireRange { drop: false, start: 0, length: contig })];
    }

    let length = if want.start >= core.length() {
        0
    } else {
        want.length.min(core.length() - want.start)
    };

    if want.any {
        return core.next_available(want.start)
            .filter(|&bit| bit < want.start.saturating_add(length))
            .map_or_else(Vec::new, |bit| vec![WireMessage::Range(WireRange {
                drop: false,
                start: bit,
                length: 1,
            })]);
    }

    core.availability_bitfields(want.start, length)
        .into_iter()
        .map(WireMessage::Bitfield)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn compatible_writer_and_reader() -> (Hypercore, Hypercore) {
        let writer = crate::HypercoreBuilder::new(crate::Storage::new_memory().await.unwrap()).build().await.unwrap();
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
    async fn peers_complete_handshake_upgrade_and_block_transfer() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer.append_batch([b"hello".as_slice(), b"world"]).await.unwrap();
        assert_eq!(reader.length(), 0);

        let handshake_hash = [0x42; 32];
        let mut writer_peer = Peer::new(true, handshake_hash);
        let mut reader_peer = Peer::new(false, handshake_hash);
        let writer_handshake = writer_peer.local_handshake(&writer);
        let reader_handshake = reader_peer.local_handshake(&reader);
        writer_peer.accept_handshake(&writer, &reader_handshake).unwrap();
        reader_peer.accept_handshake(&reader, &writer_handshake).unwrap();

        let writer_sync = writer_peer.sync(&writer, true, false).expect("writer sync");
        let reader_step = reader_peer.on_message(&mut reader, writer_sync).await.unwrap();
        let upgrade_request = reader_step.outgoing.into_iter().find(|message| matches!(message, WireMessage::Request(_))).expect("upgrade request");
        writer_peer.on_message(&mut writer, upgrade_request).await.unwrap();
        let uploads = writer_peer.drain_uploads(&mut writer, 8).await.unwrap();
        assert_eq!(uploads.len(), 1);
        let applied = reader_peer.on_message(&mut reader, uploads.into_iter().next().unwrap()).await.unwrap();
        assert!(applied.events.iter().any(|event| matches!(event, PeerEvent::Data { applied: true, .. })));
        assert_eq!(reader.length(), 2);
        assert!(!reader.has(0));

        let nodes = reader.missing_nodes(0).await.unwrap();
        let block_request = reader_peer.request_block(&reader, 0, nodes, 0);
        writer_peer.on_message(&mut writer, block_request).await.unwrap();
        let uploads = writer_peer.drain_uploads(&mut writer, 8).await.unwrap();
        assert_eq!(uploads.len(), 1);
        let applied = reader_peer.on_message(&mut reader, uploads.into_iter().next().unwrap()).await.unwrap();
        assert!(applied.events.iter().any(|event| matches!(event, PeerEvent::Data { .. })));
        assert_eq!(reader.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(reader.get(1).await.unwrap(), None);
    }

    #[async_std::test]
    async fn negotiated_push_transfers_unrequested_block() {
        let (mut writer, mut reader) = compatible_writer_and_reader().await;
        writer.append_batch([b"hello".as_slice(), b"world"]).await.unwrap();
        let head = writer.create_proof(None, None, None, Some(RequestUpgrade { start: 0, length: 2 })).await.unwrap().unwrap();
        assert!(reader.verify_and_apply_proof(&head).await.unwrap());
        assert_eq!(reader.length(), 2);
        assert!(!reader.has(0));

        let handshake_hash = [0x24; 32];
        let mut writer_peer = Peer::new(true, handshake_hash);
        let mut reader_peer = Peer::new(false, handshake_hash);
        writer_peer.accept_handshake(&writer, &reader_peer.local_handshake(&reader)).unwrap();
        reader_peer.accept_handshake(&reader, &writer_peer.local_handshake(&writer)).unwrap();

        // Learn each other's current head and explicitly negotiate push from writer to reader.
        let writer_sync = writer_peer.sync(&writer, true, false).unwrap();
        reader_peer.on_message(&mut reader, writer_sync).await.unwrap();
        let reader_sync = reader_peer.sync(&reader, true, true).unwrap();
        writer_peer.on_message(&mut writer, reader_sync).await.unwrap();

        let pushed = writer_peer.push(&mut writer, 0).await.unwrap().expect("push proof");
        let step = reader_peer.on_message(&mut reader, pushed).await.unwrap();
        assert!(step.events.iter().any(|event| matches!(event, PeerEvent::Data { request: 0, .. })));
        assert_eq!(reader.get(0).await.unwrap(), Some(b"hello".to_vec()));
        assert_eq!(reader.get(1).await.unwrap(), None);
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
        let mut peer = Peer::new(false, [0; 32]);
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
    fn remote_request_queue_is_fifo_and_replaces_duplicate_ids() {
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

        let mut peer = Peer::new(false, [0; 32]);
        peer.queue_remote_request(request(1, 9, 1));
        peer.queue_remote_request(request(2, 1, 2));
        peer.queue_remote_request(request(1, 9, 3));
        assert_eq!(peer.queued_uploads(), 2);

        // Priority is requester metadata; Hypercore JS services inbound uploads FIFO.
        // Replacing id=1 moves the new instance behind id=2.
        let first = peer.next_remote_request().expect("first FIFO request");
        assert_eq!((first.id, first.block.expect("block").index), (2, 2));

        let overwritten = peer.next_remote_request().expect("overwritten request");
        assert_eq!((overwritten.id, overwritten.block.expect("block").index), (1, 3));
        assert!(peer.next_remote_request().is_none());

        assert!(peer.cancel_remote_request(1));
        assert!(!peer.cancel_remote_request(1));
        assert_eq!(peer.queued_uploads(), 1); // id=2 is still live until fulfilled
    }

    #[test]
    fn request_zero_is_a_live_conflict_probe_request() {
        let mut peer = Peer::new(false, [0; 32]);
        let request = WireRequest {
            id: 0,
            fork: 3,
            block: None,
            hash: None,
            seek: None,
            upgrade: Some(RequestUpgrade { start: 0, length: 8 }),
            manifest: false,
            priority: 0,
        };
        peer.queue_remote_request(request.clone());
        assert_eq!(peer.queued_uploads(), 1);
        assert_eq!(peer.next_remote_request(), Some(request));
    }

    #[test]
    fn response_matching_allows_partial_proofs_but_not_extra_components() {
        let pending = Pending {
            fork: 4,
            block: Some(RequestBlock { index: 7, nodes: 2 }),
            hash: None,
            seek: None,
            upgrade: Some(RequestUpgrade { start: 0, length: 9 }),
        };
        let partial = crate::messages::WireData {
            request: 11,
            fork: 4,
            block: Some(crate::messages::DataBlock { index: 7, value: Some(vec![1]), nodes: vec![] }),
            hash: None,
            seek: None,
            upgrade: None,
            manifest: None,
        };
        assert!(matches_pending(&pending, &partial));

        let mut extra = partial;
        extra.hash = Some(crate::messages::DataHash { index: 14, nodes: vec![] });
        assert!(!matches_pending(&pending, &extra));
    }

    #[test]
    fn extension_names_are_elided_only_when_repeated() {
        let mut peer = Peer::new(false, [0; 32]);
        let WireMessage::Extension(first) = peer.extension("chat", vec![1]) else { panic!("extension") };
        let WireMessage::Extension(second) = peer.extension("chat", vec![2]) else { panic!("extension") };
        let WireMessage::Extension(third) = peer.extension("other", vec![3]) else { panic!("extension") };
        assert_eq!(first.name, "chat");
        assert!(second.name.is_empty());
        assert_eq!(third.name, "other");
    }

    #[test]
    fn remote_wants_match_js_validation_and_caps() {
        let mut wants = RemoteWants::default();
        assert!(wants.add(WireWant { start: 64, length: 64, any: false }));
        assert!(wants.has(64));
        assert!(wants.has_range(64, 2));
        assert!(wants.remove(WireWant { start: 64, length: 64, any: false }));
        assert!(!wants.has(64));

        // Invalid batch shapes are accepted by JS by promoting the peer to
        // `all`, whereas ranges above MAX_RANGE are rejected outright.
        assert!(wants.add(WireWant { start: 1, length: 63, any: false }));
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
    async fn peers_replicate_upgrade_block_reorg_and_push_end_to_end() -> Result<(), HypercoreError> {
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
        writer.append_batch([b"a".as_slice(), b"b".as_slice(), b"c".as_slice()]).await?;
        let key = *writer.key();
        let mut receiver = HypercoreBuilder::new(Storage::new_memory().await?)
            .key(key)
            .compat(writer.compat())
            .build()
            .await?;

        let handshake_hash = [42; 32];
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
        ).await?;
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
        ).await?;
        assert_eq!(receiver.get(1).await?.as_deref(), Some(b"b".as_slice()));

        writer.truncate(1).await?;
        writer.append_batch([b"B".as_slice(), b"C".as_slice()]).await?;
        let sync = writer_peer.sync(&writer, true, false).expect("fork sync");
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            false,
            sync,
        ).await?;
        assert_eq!((receiver.fork(), receiver.length()), (1, 3));
        assert_eq!(receiver.get(0).await?.as_deref(), None);
        assert_eq!(receiver.get(1).await?.as_deref(), None);

        // Negotiate push in the receiver -> writer sync, then push a newly
        // appended block without a request id. The pushed proof also upgrades
        // the receiver's authenticated length.
        let sync = receiver_peer.sync(&receiver, true, true).expect("receiver sync");
        pump(
            &mut writer,
            &mut writer_peer,
            &mut receiver,
            &mut receiver_peer,
            true,
            sync,
        ).await?;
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
        ).await?;
        assert_eq!((receiver.fork(), receiver.length()), (1, 4));
        assert_eq!(receiver.get(3).await?.as_deref(), Some(b"D".as_slice()));
        Ok(())
    }

}
