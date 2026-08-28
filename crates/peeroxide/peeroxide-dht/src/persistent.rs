//! Persistent storage for DHT records published by server nodes.
//!
//! Provides the `Persistent` handler that backs the four record-storing
//! RPC verbs (`ANNOUNCE`, `UNANNOUNCE`, `MUTABLE_PUT`/`GET`, `IMMUTABLE_PUT`/`GET`)
//! with bounded LRU caches sized via `PersistentConfig`. `PersistentStats`
//! exposes per-cache record counts for operators monitoring a running node.
//!
//! The `PersistentConfig` type is part of the public API for callers that
//! run their own DHT node (e.g. the `peeroxide node` CLI). The handler itself
//! is plumbed inside [`crate::rpc::DhtHandle`] and not constructed directly
//! by typical consumers.

#![allow(missing_docs)]
#![deny(clippy::all)]

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::seq::index;

use crate::compact_encoding::{State, decode_uint};
use crate::crypto::{
    NS_ANNOUNCE, NS_MUTABLE_PUT, NS_UNANNOUNCE, ann_signable, hash, mutable_signable,
    verify_detached,
};
use crate::hyperdht::MAX_DHT_VALUE_SIZE;
use crate::hyperdht_messages::{
    HyperPeer, LookupRawReply, MutableGetResponse, decode_announce_from_bytes,
    decode_mutable_get_response_from_bytes, decode_mutable_put_request_from_bytes,
    encode_hyper_peer_to_bytes, encode_lookup_raw_reply_to_bytes,
    encode_mutable_get_response_to_bytes,
};
use crate::messages::Ipv4Peer;
use crate::peer::NodeId;

fn to_hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            use std::fmt::Write;
            write!(s, "{b:02x}").ok();
            s
        })
}

// ── Error codes ───────────────────────────────────────────────────────────────

const SEQ_REUSED: u64 = 16;
const SEQ_TOO_LOW: u64 = 17;
const MAX_RECORDS_PER_LOOKUP: usize = 20;
const MAX_RELAY_ADDRESSES: usize = 3;
const MAX_BUMP_DRIFT_MS: u64 = 60_000;
const DEFAULT_LRU_MAX_AGE: Duration = Duration::from_secs(20 * 60);
const DEFAULT_VALUE_MAX_AGE: Duration = Duration::from_secs(48 * 60 * 60);
const ROUTER_ORDER_STALE_SLACK: usize = 1024;

// ── Config ────────────────────────────────────────────────────────────────────

/// Configuration for the `Persistent` storage.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PersistentConfig {
    pub max_records: usize,
    pub max_record_age: Duration,
    pub max_per_key: usize,
    pub max_lru_size: usize,
    pub max_lru_age: Duration,
    /// Optional mutable/immutable value TTL. When unset, the official
    /// HyperDHT defaults are used (48 hours unless `max_lru_age` itself
    /// was changed from its 20-minute default for backwards compatibility).
    pub max_value_age: Option<Duration>,
}

impl Default for PersistentConfig {
    fn default() -> Self {
        Self {
            max_records: 65536,
            max_record_age: Duration::from_secs(20 * 60),
            // HyperDHT limits LOOKUP replies to 20 records, but record-cache
            // itself does not impose a per-topic storage cap. Keep this
            // extension effectively disabled by default so the global cache
            // limit is the storage bound, like the JavaScript reference.
            max_per_key: usize::MAX,
            max_lru_size: 65536,
            max_lru_age: DEFAULT_LRU_MAX_AGE,
            max_value_age: None,
        }
    }
}

// ── Incoming request / reply types ───────────────────────────────────────────

/// Incoming user-facing request forwarded from the DHT layer.
pub struct IncomingHyperRequest {
    pub command: u64,
    pub target: Option<[u8; 32]>,
    pub token: Option<[u8; 32]>,
    pub value: Option<Vec<u8>>,
    pub from: Ipv4Peer,
    pub id: Option<NodeId>,
}

/// What the handler wants to send back.
#[non_exhaustive]
pub enum HandlerReply {
    /// Reply with an optional value and token / closer nodes.
    Value(Option<Vec<u8>>),
    /// Reply with an optional value but *without* token / closer nodes.
    ValueNoToken(Option<Vec<u8>>),
    /// Reply with an error code.
    Error(u64),
    /// Do not reply at all (bad / incomplete request).
    Silent,
}

// ── RecordEntry ───────────────────────────────────────────────────────────────

struct RecordEntry {
    public_key: [u8; 32],
    record: Vec<u8>,
    inserted_at: Instant,
    order: u64,
}

// ── RecordCache ───────────────────────────────────────────────────────────────

/// LRU-style cache for peer announcement records, keyed by topic hex.
pub struct RecordCache {
    entries: HashMap<String, Vec<RecordEntry>>,
    max_size: usize,
    max_age: Duration,
    max_per_key: usize,
    total: usize,
    order: VecDeque<(u64, String, [u8; 32])>,
    next_order: u64,
}

impl RecordCache {
    pub fn new(max_size: usize, max_age: Duration, max_per_key: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_size,
            max_age,
            max_per_key,
            total: 0,
            order: VecDeque::new(),
            next_order: 0,
        }
    }

    pub fn add(&mut self, key: &str, public_key: [u8; 32], record: Vec<u8>) {
        if self.max_size == 0 || self.max_per_key == 0 {
            return;
        }

        let key_str = key.to_string();
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);

        if let Some(existing) = self
            .entries
            .get_mut(&key_str)
            .and_then(|b| b.iter_mut().find(|e| e.public_key == public_key))
        {
            existing.record = record;
            existing.inserted_at = Instant::now();
            existing.order = order;
            self.order.push_back((order, key_str, public_key));
            self.compact_order_if_needed();
            return;
        }

        let bucket_len = self.entries.get(&key_str).map_or(0, |b| b.len());
        if bucket_len >= self.max_per_key {
            if let Some(oldest_idx) = self.entries.get(&key_str).and_then(|b| {
                b.iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.inserted_at)
                    .map(|(i, _)| i)
            }) {
                self.entries.get_mut(&key_str).map(|b| b.remove(oldest_idx));
                self.total = self.total.saturating_sub(1);
            }
        }

        if self.total >= self.max_size {
            self.evict_oldest();
        }

        self.entries.entry(key_str).or_default().push(RecordEntry {
            public_key,
            record,
            inserted_at: Instant::now(),
            order,
        });
        self.order.push_back((order, key.to_string(), public_key));
        self.total += 1;
        self.compact_order_if_needed();
    }

    /// Remove the record for `(key, public_key)`.
    pub fn remove(&mut self, key: &str, public_key: &[u8; 32]) {
        if let Some(bucket) = self.entries.get_mut(key) {
            let before = bucket.len();
            bucket.retain(|e| &e.public_key != public_key);
            let removed = before - bucket.len();
            self.total = self.total.saturating_sub(removed);
            if bucket.is_empty() {
                self.entries.remove(key);
            }
        }
    }

    /// Get up to `max` live records for `key`.
    pub fn get(&mut self, key: &str, max: usize) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let max_age = self.max_age;
        let mut remove_bucket = false;

        let records = if let Some(bucket) = self.entries.get_mut(key) {
            let before = bucket.len();
            bucket.retain(|e| now.duration_since(e.inserted_at) < max_age);
            let removed = before - bucket.len();
            self.total = self.total.saturating_sub(removed);
            remove_bucket = bucket.is_empty();

            let sample_len = max.min(bucket.len());
            let mut rng = rand::rng();
            index::sample(&mut rng, bucket.len(), sample_len)
                .iter()
                .map(|i| bucket[i].record.clone())
                .collect()
        } else {
            vec![]
        };

        if remove_bucket {
            self.entries.remove(key);
        }
        records
    }

    /// Evict all entries.
    pub fn destroy(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total = 0;
    }

    pub fn record_count(&self) -> usize {
        self.total
    }

    pub fn topic_count(&self) -> usize {
        self.entries.len()
    }

    fn evict_oldest(&mut self) {
        while let Some((order, key, public_key)) = self.order.pop_front() {
            let Some(bucket) = self.entries.get_mut(&key) else {
                continue;
            };
            let Some(index) = bucket
                .iter()
                .position(|entry| entry.public_key == public_key && entry.order == order)
            else {
                continue;
            };
            bucket.swap_remove(index);
            self.total = self.total.saturating_sub(1);
            if bucket.is_empty() {
                self.entries.remove(&key);
            }
            break;
        }
    }

    fn compact_order_if_needed(&mut self) {
        let threshold = self.total.saturating_mul(2).saturating_add(1024);
        if self.order.len() <= threshold {
            return;
        }

        let mut live: Vec<_> = self
            .entries
            .iter()
            .flat_map(|(key, bucket)| {
                bucket
                    .iter()
                    .map(move |entry| (entry.order, key.clone(), entry.public_key))
            })
            .collect();
        live.sort_unstable_by_key(|entry| entry.0);
        self.order = live.into();
    }
}

// ── CacheEntry / LruCache ────────────────────────────────────────────────────

struct CacheEntry {
    value: Vec<u8>,
    inserted_at: Instant,
    order: u64,
}

/// Simple TTL cache for mutable/immutable data and bump timestamps.
pub struct LruCache {
    entries: HashMap<String, CacheEntry>,
    max_size: usize,
    max_age: Duration,
    order: VecDeque<(u64, String)>,
    next_order: u64,
}

impl LruCache {
    pub fn new(max_size: usize, max_age: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_size,
            max_age,
            order: VecDeque::new(),
            next_order: 0,
        }
    }

    /// Get a live value, returning `None` if absent or expired.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let entry = self.entries.get(key)?;
        if Instant::now().duration_since(entry.inserted_at) >= self.max_age {
            return None;
        }
        Some(entry.value.clone())
    }

    /// Insert or replace a value.
    pub fn set(&mut self, key: impl Into<String>, value: Vec<u8>) {
        if self.max_size == 0 {
            return;
        }

        let key = key.into();
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        // Replacing an existing key does not consume additional capacity.
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_size {
            self.evict_oldest();
        }
        self.entries.insert(
            key.clone(),
            CacheEntry {
                value,
                inserted_at: Instant::now(),
                order,
            },
        );
        self.order.push_back((order, key));
        self.compact_order_if_needed();
    }

    pub fn delete(&mut self, key: &str) {
        self.entries.remove(key);
    }

    pub fn destroy(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn evict_oldest(&mut self) {
        while let Some((order, key)) = self.order.pop_front() {
            if self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.order == order)
            {
                self.entries.remove(&key);
                break;
            }
        }
    }

    fn compact_order_if_needed(&mut self) {
        let threshold = self.entries.len().saturating_mul(2).saturating_add(1024);
        if self.order.len() <= threshold {
            return;
        }
        let mut live: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.order, key.clone()))
            .collect();
        live.sort_unstable_by_key(|entry| entry.0);
        self.order = live.into();
    }
}

// ── RefreshCache ─────────────────────────────────────────────────────────────

#[derive(Clone)]
struct RefreshState {
    target_key: String,
    public_key: [u8; 32],
    record: Vec<u8>,
    announce_self: bool,
}

struct RefreshEntry {
    state: RefreshState,
    inserted_at: Instant,
    order: u64,
}

struct RefreshCache {
    entries: HashMap<String, RefreshEntry>,
    max_size: usize,
    max_age: Duration,
    order: VecDeque<(u64, String)>,
    next_order: u64,
}

impl RefreshCache {
    fn new(max_size: usize, max_age: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_size,
            max_age,
            order: VecDeque::new(),
            next_order: 0,
        }
    }

    fn get(&self, key: &str) -> Option<RefreshState> {
        let entry = self.entries.get(key)?;
        if Instant::now().duration_since(entry.inserted_at) >= self.max_age {
            return None;
        }
        Some(entry.state.clone())
    }

    fn set(&mut self, key: impl Into<String>, state: RefreshState) {
        if self.max_size == 0 {
            return;
        }

        let key = key.into();
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_size {
            self.evict_oldest();
        }
        self.entries.insert(
            key.clone(),
            RefreshEntry {
                state,
                inserted_at: Instant::now(),
                order,
            },
        );
        self.order.push_back((order, key));
        self.compact_order_if_needed();
    }

    fn delete(&mut self, key: &str) {
        self.entries.remove(key);
    }

    fn destroy(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn evict_oldest(&mut self) {
        while let Some((order, key)) = self.order.pop_front() {
            if self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.order == order)
            {
                self.entries.remove(&key);
                break;
            }
        }
    }

    fn compact_order_if_needed(&mut self) {
        let threshold = self.entries.len().saturating_mul(2).saturating_add(1024);
        if self.order.len() <= threshold {
            return;
        }
        let mut live: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.order, key.clone()))
            .collect();
        live.sort_unstable_by_key(|entry| entry.0);
        self.order = live.into();
    }
}

// ── RouterEntry ───────────────────────────────────────────────────────────────

struct RouterEntry {
    #[allow(dead_code)]
    relay: Ipv4Peer,
    record: Vec<u8>,
    inserted_at: Instant,
}

// ── PersistentStats ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PersistentStats {
    pub records: usize,
    pub record_topics: usize,
    pub mutables: usize,
    pub immutables: usize,
    pub router_entries: usize,
}

// ── Persistent ────────────────────────────────────────────────────────────────

/// Server-side persistent storage for HyperDHT commands.
pub struct Persistent {
    records: RecordCache,
    bumps: LruCache,
    refreshes: RefreshCache,
    mutables: LruCache,
    immutables: LruCache,
    router: HashMap<String, RouterEntry>,
    router_order: BinaryHeap<Reverse<(Instant, String)>>,
    router_max_size: usize,
    router_max_age: Duration,
}

fn value_cache_max_age(configured_lru: Duration, configured_value: Option<Duration>) -> Duration {
    configured_value.unwrap_or_else(|| {
        if configured_lru == DEFAULT_LRU_MAX_AGE {
            DEFAULT_VALUE_MAX_AGE
        } else {
            configured_lru
        }
    })
}

impl Persistent {
    pub fn new(config: PersistentConfig) -> Self {
        Self {
            records: RecordCache::new(
                config.max_records,
                config.max_record_age,
                config.max_per_key,
            ),
            bumps: LruCache::new(config.max_lru_size, config.max_lru_age),
            refreshes: RefreshCache::new(config.max_lru_size, config.max_lru_age),
            mutables: LruCache::new(
                config.max_lru_size / 2,
                value_cache_max_age(config.max_lru_age, config.max_value_age),
            ),
            immutables: LruCache::new(
                config.max_lru_size / 2,
                value_cache_max_age(config.max_lru_age, config.max_value_age),
            ),
            router: HashMap::new(),
            router_order: BinaryHeap::new(),
            router_max_size: config.max_lru_size,
            router_max_age: config.max_lru_age,
        }
    }

    fn router_entry_live(&self, key: &str) -> Option<&RouterEntry> {
        self.router
            .get(key)
            .filter(|entry| entry.inserted_at.elapsed() < self.router_max_age)
    }

    fn gc_router(&mut self) {
        while let Some(Reverse((inserted, key))) = self.router_order.peek().cloned() {
            if inserted.elapsed() < self.router_max_age {
                break;
            }
            self.router_order.pop();
            if self
                .router
                .get(&key)
                .is_some_and(|entry| entry.inserted_at == inserted)
            {
                self.router.remove(&key);
            }
        }
    }

    fn compact_router_order_if_needed(&mut self) {
        let max_len = self
            .router
            .len()
            .saturating_mul(2)
            .saturating_add(ROUTER_ORDER_STALE_SLACK);
        if self.router_order.len() <= max_len {
            return;
        }

        self.router_order = self
            .router
            .iter()
            .map(|(key, entry)| Reverse((entry.inserted_at, key.clone())))
            .collect();
    }

    fn set_router(&mut self, key: String, relay: Ipv4Peer, record: Vec<u8>) {
        self.gc_router();
        if self.router_max_size == 0 {
            self.router.remove(&key);
            return;
        }

        if !self.router.contains_key(&key) {
            while self.router.len() >= self.router_max_size {
                let Some(Reverse((inserted, oldest_key))) = self.router_order.pop() else {
                    break;
                };
                if self
                    .router
                    .get(&oldest_key)
                    .is_some_and(|entry| entry.inserted_at == inserted)
                {
                    self.router.remove(&oldest_key);
                    break;
                }
            }
        }

        let inserted_at = Instant::now();
        self.router.insert(
            key.clone(),
            RouterEntry {
                relay,
                record,
                inserted_at,
            },
        );
        self.router_order.push(Reverse((inserted_at, key)));
        self.compact_router_order_if_needed();
    }

    pub(crate) fn has_router_entry(&self, target: &[u8; 32]) -> bool {
        self.router_entry_live(&to_hex(target)).is_some()
    }

    // ── FIND_PEER ─────────────────────────────────────────────────────────────

    /// Handle an incoming FIND_PEER request.
    pub fn on_find_peer(&self, req: &IncomingHyperRequest) -> HandlerReply {
        let target = match &req.target {
            Some(t) => t,
            None => return HandlerReply::Silent,
        };

        let key = to_hex(target);
        if let Some(entry) = self.router_entry_live(&key) {
            HandlerReply::Value(Some(entry.record.clone()))
        } else {
            HandlerReply::Value(None)
        }
    }

    // ── LOOKUP ────────────────────────────────────────────────────────────────

    /// Handle an incoming LOOKUP request.
    pub fn on_lookup(&mut self, req: &IncomingHyperRequest) -> HandlerReply {
        let target = match &req.target {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };

        self.gc_router();
        let key = to_hex(target);
        let mut peers: Vec<HyperPeer> = self
            .records
            .get(&key, MAX_RECORDS_PER_LOOKUP)
            .into_iter()
            .filter_map(|bytes| crate::hyperdht_messages::decode_hyper_peer_from_bytes(&bytes).ok())
            .collect();

        // Append self-announce from router if we haven't hit the max.
        if peers.len() < MAX_RECORDS_PER_LOOKUP {
            if let Some(entry) = self.router_entry_live(&key) {
                if let Ok(peer) =
                    crate::hyperdht_messages::decode_hyper_peer_from_bytes(&entry.record)
                {
                    peers.push(peer);
                }
            }
        }

        let bump_bytes = self.bumps.get(&key);
        let bump: u64 = bump_bytes
            .as_deref()
            .and_then(|b| {
                let mut s = State::from_buffer(b);
                decode_uint(&mut s).ok()
            })
            .unwrap_or(0);

        if peers.is_empty() {
            return HandlerReply::Value(None);
        }

        let reply = LookupRawReply { peers, bump };
        match encode_lookup_raw_reply_to_bytes(&reply) {
            Ok(bytes) => HandlerReply::Value(Some(bytes)),
            Err(_) => HandlerReply::Value(None),
        }
    }

    // ── ANNOUNCE ──────────────────────────────────────────────────────────────

    /// Handle an incoming ANNOUNCE request.
    pub fn on_announce(&mut self, req: &IncomingHyperRequest, node_id: &[u8; 32]) -> HandlerReply {
        let target = match &req.target {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };
        let token = match &req.token {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };
        let value = match &req.value {
            Some(v) => v,
            None => return HandlerReply::Silent,
        };

        let msg = match decode_announce_from_bytes(value) {
            Ok(m) => m,
            Err(_) => return HandlerReply::Silent,
        };

        // HyperDHT refresh requests intentionally contain only a refresh token.
        // The token is the preimage of the previously stored refresh key.
        if msg.peer.is_none() {
            return match msg.refresh {
                Some(refresh) => self.on_refresh(&refresh, req),
                None => HandlerReply::Silent,
            };
        }

        let peer = msg.peer.as_ref().expect("peer checked above");
        let signature = match msg.signature {
            Some(signature) => signature,
            None => return HandlerReply::Silent,
        };

        let peer_encoded = match encode_hyper_peer_to_bytes(peer) {
            Ok(bytes) => bytes,
            Err(_) => return HandlerReply::Silent,
        };
        let refresh_bytes = msg.refresh.as_ref().map_or(&[][..], |r| r.as_slice());
        let signable = ann_signable(
            &target,
            &token,
            node_id,
            &peer_encoded,
            refresh_bytes,
            &NS_ANNOUNCE,
        );
        if !verify_detached(&signature, &signable, &peer.public_key) {
            return HandlerReply::Silent;
        }

        let mut stored_peer = peer.clone();
        stored_peer.relay_addresses.truncate(MAX_RELAY_ADDRESSES);
        let record = match encode_hyper_peer_to_bytes(&stored_peer) {
            Ok(bytes) => bytes,
            Err(_) => return HandlerReply::Silent,
        };

        let target_key = to_hex(target);
        let announce_self = hash(&stored_peer.public_key) == target;
        if announce_self {
            self.set_router(target_key.clone(), req.from.clone(), record.clone());
            self.records.remove(&target_key, &stored_peer.public_key);
        } else {
            let current_bump = self
                .bumps
                .get(&target_key)
                .and_then(|bytes| {
                    let mut state = State::from_buffer(&bytes);
                    decode_uint(&mut state).ok()
                })
                .unwrap_or(0);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            if msg.bump > current_bump && msg.bump <= now_ms.saturating_add(MAX_BUMP_DRIFT_MS) {
                let mut bump_state = State::new();
                crate::compact_encoding::preencode_uint(&mut bump_state, msg.bump);
                bump_state.alloc();
                crate::compact_encoding::encode_uint(&mut bump_state, msg.bump);
                self.bumps.set(target_key.clone(), bump_state.buffer);
            }
            self.records
                .add(&target_key, stored_peer.public_key, record.clone());
        }

        if let Some(refresh) = msg.refresh {
            self.refreshes.set(
                to_hex(refresh),
                RefreshState {
                    target_key,
                    public_key: stored_peer.public_key,
                    record,
                    announce_self,
                },
            );
        }

        HandlerReply::ValueNoToken(None)
    }

    fn on_refresh(&mut self, token: &[u8; 32], req: &IncomingHyperRequest) -> HandlerReply {
        let active_refresh = to_hex(hash(token));
        let Some(state) = self.refreshes.get(&active_refresh) else {
            return HandlerReply::Silent;
        };

        if state.announce_self {
            self.set_router(
                state.target_key.clone(),
                req.from.clone(),
                state.record.clone(),
            );
            self.records.remove(&state.target_key, &state.public_key);
        } else {
            self.records
                .add(&state.target_key, state.public_key, state.record.clone());
        }

        self.refreshes.delete(&active_refresh);
        self.refreshes.set(to_hex(token), state);
        HandlerReply::ValueNoToken(None)
    }

    // ── UNANNOUNCE ────────────────────────────────────────────────────────────

    /// Handle an incoming UNANNOUNCE request.
    pub fn on_unannounce(
        &mut self,
        req: &IncomingHyperRequest,
        node_id: &[u8; 32],
    ) -> HandlerReply {
        let target = match &req.target {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };
        let token = match &req.token {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };

        let value = match &req.value {
            Some(v) => v.clone(),
            None => return HandlerReply::Silent,
        };

        let msg = match decode_announce_from_bytes(&value) {
            Ok(m) => m,
            Err(_) => return HandlerReply::Silent,
        };

        let peer = match &msg.peer {
            Some(p) => p.clone(),
            None => return HandlerReply::Silent,
        };

        let signature = match &msg.signature {
            Some(s) => *s,
            None => return HandlerReply::Silent,
        };

        let peer_encoded = match encode_hyper_peer_to_bytes(&peer) {
            Ok(b) => b,
            Err(_) => return HandlerReply::Silent,
        };

        let refresh_bytes: &[u8] = msg.refresh.as_ref().map(|r| r.as_slice()).unwrap_or(&[]);

        let signable = ann_signable(
            &target,
            &token,
            node_id,
            &peer_encoded,
            refresh_bytes,
            &NS_UNANNOUNCE,
        );

        if !verify_detached(&signature, &signable, &peer.public_key) {
            return HandlerReply::Silent;
        }

        let target_key = to_hex(target);
        self.records.remove(&target_key, &peer.public_key);
        if hash(&peer.public_key) == target {
            self.router.remove(&target_key);
        }

        HandlerReply::ValueNoToken(None)
    }

    // ── MUTABLE_PUT ───────────────────────────────────────────────────────────

    /// Handle an incoming MUTABLE_PUT request.
    pub fn on_mutable_put(&mut self, req: &IncomingHyperRequest) -> HandlerReply {
        let target = match &req.target {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };
        if req.token.is_none() {
            return HandlerReply::Silent;
        }

        let value = match &req.value {
            Some(v) => v.clone(),
            None => return HandlerReply::Silent,
        };

        let put = match decode_mutable_put_request_from_bytes(&value) {
            Ok(p) => p,
            Err(_) => return HandlerReply::Silent,
        };
        if put.value.len() > MAX_DHT_VALUE_SIZE {
            return HandlerReply::Silent;
        }

        // Verify target == hash(publicKey).
        if hash(&put.public_key) != target {
            return HandlerReply::Silent;
        }

        // Verify signature.
        let signable = mutable_signable(&NS_MUTABLE_PUT, put.seq, &put.value);
        if !verify_detached(&put.signature, &signable, &put.public_key) {
            return HandlerReply::Silent;
        }

        let target_key = to_hex(target);

        // Check seq against existing stored value.
        if let Some(existing_bytes) = self.mutables.get(&target_key) {
            if let Ok(existing) = decode_mutable_get_response_from_bytes(&existing_bytes) {
                if existing.seq == put.seq && existing.value != put.value {
                    return HandlerReply::Error(SEQ_REUSED);
                }
                if existing.seq > put.seq {
                    return HandlerReply::Error(SEQ_TOO_LOW);
                }
            }
        }

        let response = MutableGetResponse {
            seq: put.seq,
            value: put.value,
            signature: put.signature,
        };

        match encode_mutable_get_response_to_bytes(&response) {
            Ok(encoded) => {
                self.mutables.set(target_key, encoded);
                HandlerReply::Value(None)
            }
            Err(_) => HandlerReply::Silent,
        }
    }

    // ── MUTABLE_GET ───────────────────────────────────────────────────────────

    /// Handle an incoming MUTABLE_GET request.
    pub fn on_mutable_get(&self, req: &IncomingHyperRequest) -> HandlerReply {
        let target = match &req.target {
            Some(t) => t,
            None => return HandlerReply::Silent,
        };

        let value = match &req.value {
            Some(v) => v.clone(),
            None => return HandlerReply::Silent,
        };

        // Decode requested seq (compact uint).
        let requested_seq = {
            let mut s = State::from_buffer(&value);
            match decode_uint(&mut s) {
                Ok(seq) => seq,
                Err(_) => return HandlerReply::Silent,
            }
        };

        let target_key = to_hex(target);
        if let Some(stored_bytes) = self.mutables.get(&target_key) {
            if let Ok(stored) = decode_mutable_get_response_from_bytes(&stored_bytes) {
                if stored.seq >= requested_seq {
                    return HandlerReply::Value(Some(stored_bytes));
                }
            }
        }

        HandlerReply::Value(None)
    }

    // ── IMMUTABLE_PUT ────────────────────────────────────────────────────────

    /// Handle an incoming IMMUTABLE_PUT request.
    pub fn on_immutable_put(&mut self, req: &IncomingHyperRequest) -> HandlerReply {
        let target = match &req.target {
            Some(t) => *t,
            None => return HandlerReply::Silent,
        };
        if req.token.is_none() {
            return HandlerReply::Silent;
        }

        let value = match &req.value {
            Some(v) => v.clone(),
            None => return HandlerReply::Silent,
        };
        if value.len() > MAX_DHT_VALUE_SIZE {
            return HandlerReply::Silent;
        }

        // Verify target == hash(value).
        if hash(&value) != target {
            return HandlerReply::Silent;
        }

        let target_key = to_hex(target);
        self.immutables.set(target_key, value);

        HandlerReply::Value(None)
    }

    // ── IMMUTABLE_GET ────────────────────────────────────────────────────────

    /// Handle an incoming IMMUTABLE_GET request.
    pub fn on_immutable_get(&self, req: &IncomingHyperRequest) -> HandlerReply {
        let target = match &req.target {
            Some(t) => t,
            None => return HandlerReply::Silent,
        };

        let target_key = to_hex(target);
        HandlerReply::Value(self.immutables.get(&target_key))
    }

    pub fn stats(&self) -> PersistentStats {
        PersistentStats {
            records: self.records.record_count(),
            record_topics: self.records.topic_count(),
            mutables: self.mutables.len(),
            immutables: self.immutables.len(),
            router_entries: self
                .router
                .values()
                .filter(|entry| entry.inserted_at.elapsed() < self.router_max_age)
                .count(),
        }
    }

    pub fn destroy(&mut self) {
        self.records.destroy();
        self.bumps.destroy();
        self.refreshes.destroy();
        self.mutables.destroy();
        self.immutables.destroy();
        self.router.clear();
        self.router_order.clear();
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    fn make_persistent() -> Persistent {
        Persistent::new(PersistentConfig::default())
    }

    fn make_keypair() -> ([u8; 32], [u8; 64]) {
        let seed = [0x42u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let pk: [u8; 32] = sk.verifying_key().to_bytes();
        let mut secret = [0u8; 64];
        secret[..32].copy_from_slice(&seed);
        secret[32..].copy_from_slice(&pk);
        (pk, secret)
    }

    fn dummy_peer() -> Ipv4Peer {
        Ipv4Peer {
            host: "127.0.0.1".to_string(),
            port: 1234,
        }
    }

    // ── RecordCache tests ─────────────────────────────────────────────────────

    #[test]
    fn record_cache_add_get() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        cache.add("topic1", [0xaau8; 32], b"record1".to_vec());
        let records = cache.get("topic1", 10);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0], b"record1");
    }

    #[test]
    fn record_cache_replace_same_pubkey() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        cache.add("topic1", [0xaau8; 32], b"v1".to_vec());
        cache.add("topic1", [0xaau8; 32], b"v2".to_vec());
        let records = cache.get("topic1", 10);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0], b"v2");
    }

    #[test]
    fn record_cache_replacement_metadata_stays_bounded() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        for i in 0..10_000u32 {
            cache.add("topic1", [0xaau8; 32], i.to_le_bytes().to_vec());
        }
        assert_eq!(cache.record_count(), 1);
        assert!(
            cache.order.len() <= 1026,
            "stale order metadata grew unbounded"
        );
    }

    #[test]
    fn record_cache_remove() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        cache.add("topic1", [0xaau8; 32], b"record1".to_vec());
        cache.remove("topic1", &[0xaau8; 32]);
        let records = cache.get("topic1", 10);
        assert!(records.is_empty());
    }

    #[test]
    fn record_cache_ttl_expired() {
        let mut cache = RecordCache::new(100, Duration::from_nanos(1), 20);
        cache.add("topic1", [0xaau8; 32], b"record1".to_vec());
        // Sleep a tiny bit so TTL expires.
        std::thread::sleep(Duration::from_millis(2));
        let records = cache.get("topic1", 10);
        assert!(records.is_empty());
    }

    #[test]
    fn record_cache_max_per_key() {
        let mut cache = RecordCache::new(1000, Duration::from_secs(60), 3);
        for i in 0u8..5 {
            cache.add("topic1", [i; 32], vec![i]);
        }
        let records = cache.get("topic1", 10);
        assert!(records.len() <= 3);
    }

    #[test]
    fn default_persistent_storage_does_not_cap_topic_at_lookup_limit() {
        let mut p = make_persistent();
        let key = "topic";
        for i in 0u8..25 {
            p.records.add(key, [i; 32], vec![i]);
        }
        assert_eq!(p.records.record_count(), 25);
        assert_eq!(p.records.get(key, MAX_RECORDS_PER_LOOKUP).len(), 20);
    }

    #[test]
    fn record_cache_lookup_samples_across_records() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), usize::MAX);
        for i in 0u8..25 {
            cache.add("topic", [i; 32], vec![i]);
        }

        let mut seen = [false; 25];
        for _ in 0..32 {
            for record in cache.get("topic", 20) {
                seen[record[0] as usize] = true;
            }
        }
        assert!(
            seen.iter().all(|seen| *seen),
            "random lookup sampling must not pin one 20-peer subset"
        );
    }

    #[test]
    fn record_cache_zero_capacity_stores_nothing() {
        let mut cache = RecordCache::new(0, Duration::from_secs(60), 20);
        cache.add("topic", [1u8; 32], vec![1]);
        assert!(cache.get("topic", 10).is_empty());
        assert_eq!(cache.record_count(), 0);
        assert_eq!(cache.topic_count(), 0);
    }

    #[test]
    fn record_cache_zero_per_key_stores_nothing() {
        let mut cache = RecordCache::new(10, Duration::from_secs(60), 0);
        cache.add("topic", [1u8; 32], vec![1]);
        assert!(cache.get("topic", 10).is_empty());
        assert_eq!(cache.record_count(), 0);
    }

    #[test]
    fn record_cache_expiry_removes_empty_topic_bucket() {
        let mut cache = RecordCache::new(10, Duration::from_nanos(1), 10);
        cache.add("topic", [1u8; 32], vec![1]);
        std::thread::sleep(Duration::from_millis(2));
        assert!(cache.get("topic", 10).is_empty());
        assert_eq!(cache.record_count(), 0);
        assert_eq!(cache.topic_count(), 0);
    }

    #[test]
    fn record_cache_destroy() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        cache.add("topic1", [0xaau8; 32], b"record1".to_vec());
        cache.destroy();
        assert!(cache.get("topic1", 10).is_empty());
    }

    // ── LruCache tests ────────────────────────────────────────────────────────

    #[test]
    fn lru_cache_set_get() {
        let mut cache = LruCache::new(100, Duration::from_secs(60));
        cache.set("k1", b"value".to_vec());
        assert_eq!(cache.get("k1"), Some(b"value".to_vec()));
    }

    #[test]
    fn lru_cache_miss() {
        let cache = LruCache::new(100, Duration::from_secs(60));
        assert_eq!(cache.get("nonexistent"), None);
    }

    #[test]
    fn lru_cache_delete() {
        let mut cache = LruCache::new(100, Duration::from_secs(60));
        cache.set("k1", b"value".to_vec());
        cache.delete("k1");
        assert_eq!(cache.get("k1"), None);
    }

    #[test]
    fn lru_cache_ttl() {
        let mut cache = LruCache::new(100, Duration::from_nanos(1));
        cache.set("k1", b"value".to_vec());
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(cache.get("k1"), None);
    }

    #[test]
    fn lru_cache_zero_capacity_stores_nothing() {
        let mut cache = LruCache::new(0, Duration::from_secs(60));
        cache.set("k", vec![1]);
        assert!(cache.is_empty());
        assert_eq!(cache.get("k"), None);
    }

    #[test]
    fn lru_cache_replace_at_capacity_does_not_evict_other_key() {
        let mut cache = LruCache::new(2, Duration::from_secs(60));
        cache.set("old", vec![1]);
        std::thread::sleep(Duration::from_millis(1));
        cache.set("replace", vec![2]);
        cache.set("replace", vec![3]);
        assert_eq!(cache.get("old"), Some(vec![1]));
        assert_eq!(cache.get("replace"), Some(vec![3]));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn lru_cache_replacement_metadata_stays_bounded() {
        let mut cache = LruCache::new(2, Duration::from_secs(60));
        for i in 0..10_000u32 {
            cache.set("same", i.to_le_bytes().to_vec());
        }
        assert_eq!(cache.len(), 1);
        assert!(
            cache.order.len() <= 1026,
            "stale order metadata grew unbounded"
        );
    }

    #[test]
    fn refresh_cache_zero_capacity_stores_nothing() {
        let mut cache = RefreshCache::new(0, Duration::from_secs(60));
        cache.set(
            "r",
            RefreshState {
                target_key: "t".into(),
                public_key: [1u8; 32],
                record: vec![1],
                announce_self: false,
            },
        );
        assert!(cache.get("r").is_none());
    }

    #[test]
    fn refresh_cache_replace_at_capacity_does_not_evict_other_key() {
        let mut cache = RefreshCache::new(2, Duration::from_secs(60));
        let state = |byte| RefreshState {
            target_key: format!("t{byte}"),
            public_key: [byte; 32],
            record: vec![byte],
            announce_self: false,
        };
        cache.set("old", state(1));
        std::thread::sleep(Duration::from_millis(1));
        cache.set("replace", state(2));
        cache.set("replace", state(3));
        assert!(cache.get("old").is_some());
        assert_eq!(cache.get("replace").unwrap().public_key, [3u8; 32]);
        assert_eq!(cache.entries.len(), 2);
    }

    // ── on_lookup tests ───────────────────────────────────────────────────────

    #[test]
    fn on_lookup_no_target_is_silent() {
        let mut p = make_persistent();
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::LOOKUP,
            target: None,
            token: None,
            value: None,
            from: dummy_peer(),
            id: None,
        };
        matches!(p.on_lookup(&req), HandlerReply::Silent);
    }

    #[test]
    fn on_lookup_empty_returns_none_value() {
        let mut p = make_persistent();
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::LOOKUP,
            target: Some([0u8; 32]),
            token: None,
            value: None,
            from: dummy_peer(),
            id: None,
        };
        matches!(p.on_lookup(&req), HandlerReply::Value(None));
    }

    // ── on_immutable_put/get round-trip ───────────────────────────────────────

    #[test]
    fn immutable_put_get_roundtrip() {
        let mut p = make_persistent();
        let data = b"hello world".to_vec();
        let target = hash(&data);

        let put_req = IncomingHyperRequest {
            command: crate::hyperdht_messages::IMMUTABLE_PUT,
            target: Some(target),
            token: Some([0xbbu8; 32]),
            value: Some(data.clone()),
            from: dummy_peer(),
            id: None,
        };
        let reply = p.on_immutable_put(&put_req);
        assert!(matches!(reply, HandlerReply::Value(None)));

        let get_req = IncomingHyperRequest {
            command: crate::hyperdht_messages::IMMUTABLE_GET,
            target: Some(target),
            token: None,
            value: None,
            from: dummy_peer(),
            id: None,
        };
        let reply = p.on_immutable_get(&get_req);
        if let HandlerReply::Value(Some(v)) = reply {
            assert_eq!(v, data);
        } else {
            panic!("expected Value(Some(...))");
        }
    }

    #[test]
    fn immutable_put_rejects_oversized_value() {
        let mut p = make_persistent();
        let data = vec![0xabu8; MAX_DHT_VALUE_SIZE + 1];
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::IMMUTABLE_PUT,
            target: Some(hash(&data)),
            token: Some([0xbbu8; 32]),
            value: Some(data),
            from: dummy_peer(),
            id: None,
        };
        assert!(matches!(p.on_immutable_put(&req), HandlerReply::Silent));
        assert_eq!(p.immutables.len(), 0);
    }

    #[test]
    fn immutable_put_bad_hash_is_silent() {
        let mut p = make_persistent();
        let put_req = IncomingHyperRequest {
            command: crate::hyperdht_messages::IMMUTABLE_PUT,
            target: Some([0xffu8; 32]),
            token: Some([0xbbu8; 32]),
            value: Some(b"wrong".to_vec()),
            from: dummy_peer(),
            id: None,
        };
        assert!(matches!(p.on_immutable_put(&put_req), HandlerReply::Silent));
    }

    // ── on_mutable_put/get round-trip ─────────────────────────────────────────

    #[test]
    fn mutable_put_get_roundtrip() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let target = hash(&pk);
        let value = b"my value".to_vec();
        let seq: u64 = 1;

        let signable = mutable_signable(&NS_MUTABLE_PUT, seq, &value);
        let sig = crate::crypto::sign_detached(&signable, &sk);

        let put_msg = crate::hyperdht_messages::MutablePutRequest {
            public_key: pk,
            seq,
            value: value.clone(),
            signature: sig,
        };
        let put_bytes =
            crate::hyperdht_messages::encode_mutable_put_request_to_bytes(&put_msg).unwrap();

        let put_req = IncomingHyperRequest {
            command: crate::hyperdht_messages::MUTABLE_PUT,
            target: Some(target),
            token: Some([0u8; 32]),
            value: Some(put_bytes),
            from: dummy_peer(),
            id: None,
        };

        let reply = p.on_mutable_put(&put_req);
        assert!(matches!(reply, HandlerReply::Value(None)));

        // Get with seq=0 (any seq >= 0 matches).
        let mut seq_state = crate::compact_encoding::State::new();
        crate::compact_encoding::preencode_uint(&mut seq_state, 0u64);
        seq_state.alloc();
        crate::compact_encoding::encode_uint(&mut seq_state, 0u64);

        let get_req = IncomingHyperRequest {
            command: crate::hyperdht_messages::MUTABLE_GET,
            target: Some(target),
            token: None,
            value: Some(seq_state.buffer),
            from: dummy_peer(),
            id: None,
        };

        let reply = p.on_mutable_get(&get_req);
        if let HandlerReply::Value(Some(v)) = reply {
            let decoded =
                crate::hyperdht_messages::decode_mutable_get_response_from_bytes(&v).unwrap();
            assert_eq!(decoded.seq, seq);
            assert_eq!(decoded.value, value);
        } else {
            panic!("expected Value(Some(...))");
        }
    }

    #[test]
    fn mutable_put_rejects_oversized_value() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let target = hash(&pk);
        let value = vec![0x5au8; MAX_DHT_VALUE_SIZE + 1];
        let seq = 1;
        let signable = mutable_signable(&NS_MUTABLE_PUT, seq, &value);
        let signature = crate::crypto::sign_detached(&signable, &sk);
        let put = crate::hyperdht_messages::MutablePutRequest {
            public_key: pk,
            seq,
            value,
            signature,
        };
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::MUTABLE_PUT,
            target: Some(target),
            token: Some([0u8; 32]),
            value: Some(
                crate::hyperdht_messages::encode_mutable_put_request_to_bytes(&put).unwrap(),
            ),
            from: dummy_peer(),
            id: None,
        };
        assert!(matches!(p.on_mutable_put(&req), HandlerReply::Silent));
        assert_eq!(p.mutables.len(), 0);
    }

    #[test]
    fn mutable_get_malformed_sequence_is_silent() {
        let p = make_persistent();
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::MUTABLE_GET,
            target: Some([0xabu8; 32]),
            token: None,
            value: Some(Vec::new()),
            from: dummy_peer(),
            id: None,
        };
        assert!(matches!(p.on_mutable_get(&req), HandlerReply::Silent));
    }

    #[test]
    fn mutable_put_seq_too_low() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let target = hash(&pk);

        let put_with_seq = |seq: u64| {
            let signable = mutable_signable(&NS_MUTABLE_PUT, seq, b"v");
            let sig = crate::crypto::sign_detached(&signable, &sk);
            let put_msg = crate::hyperdht_messages::MutablePutRequest {
                public_key: pk,
                seq,
                value: b"v".to_vec(),
                signature: sig,
            };
            crate::hyperdht_messages::encode_mutable_put_request_to_bytes(&put_msg).unwrap()
        };

        let req = |put_bytes: Vec<u8>| IncomingHyperRequest {
            command: crate::hyperdht_messages::MUTABLE_PUT,
            target: Some(target),
            token: Some([0u8; 32]),
            value: Some(put_bytes),
            from: dummy_peer(),
            id: None,
        };

        // Store seq=5.
        p.on_mutable_put(&req(put_with_seq(5)));

        // Try seq=3 → TOO_LOW.
        assert!(matches!(
            p.on_mutable_put(&req(put_with_seq(3))),
            HandlerReply::Error(17)
        ));
    }

    #[test]
    fn mutable_put_same_seq_same_value_is_idempotent() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let target = hash(&pk);
        let value = b"v".to_vec();
        let seq = 5;

        let signable = mutable_signable(&NS_MUTABLE_PUT, seq, &value);
        let sig = crate::crypto::sign_detached(&signable, &sk);
        let put = crate::hyperdht_messages::MutablePutRequest {
            public_key: pk,
            seq,
            value,
            signature: sig,
        };
        let bytes = crate::hyperdht_messages::encode_mutable_put_request_to_bytes(&put).unwrap();
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::MUTABLE_PUT,
            target: Some(target),
            token: Some([0u8; 32]),
            value: Some(bytes),
            from: dummy_peer(),
            id: None,
        };

        assert!(matches!(p.on_mutable_put(&req), HandlerReply::Value(None)));
        assert!(matches!(p.on_mutable_put(&req), HandlerReply::Value(None)));
    }

    #[test]
    fn mutable_put_same_seq_different_value_is_reused() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let target = hash(&pk);
        let seq = 5;

        let make_req = |value: &[u8]| {
            let signable = mutable_signable(&NS_MUTABLE_PUT, seq, value);
            let sig = crate::crypto::sign_detached(&signable, &sk);
            let put = crate::hyperdht_messages::MutablePutRequest {
                public_key: pk,
                seq,
                value: value.to_vec(),
                signature: sig,
            };
            IncomingHyperRequest {
                command: crate::hyperdht_messages::MUTABLE_PUT,
                target: Some(target),
                token: Some([0u8; 32]),
                value: Some(
                    crate::hyperdht_messages::encode_mutable_put_request_to_bytes(&put).unwrap(),
                ),
                from: dummy_peer(),
                id: None,
            }
        };

        assert!(matches!(
            p.on_mutable_put(&make_req(b"v1")),
            HandlerReply::Value(None)
        ));
        assert!(matches!(
            p.on_mutable_put(&make_req(b"v2")),
            HandlerReply::Error(SEQ_REUSED)
        ));
    }

    #[test]
    fn on_announce_invalid_signature_is_silent() {
        let mut p = make_persistent();
        let (pk, _sk) = make_keypair();
        let node_id = [0x00u8; 32];
        let target = hash(&pk);

        let peer = crate::hyperdht_messages::HyperPeer {
            public_key: pk,
            relay_addresses: vec![],
        };

        // Use a bad signature.
        let ann = crate::hyperdht_messages::AnnounceMessage {
            peer: Some(peer),
            refresh: None,
            signature: Some([0xffu8; 64]),
            bump: 0,
        };
        let ann_bytes = crate::hyperdht_messages::encode_announce_to_bytes(&ann).unwrap();

        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::ANNOUNCE,
            target: Some(target),
            token: Some([0u8; 32]),
            value: Some(ann_bytes),
            from: dummy_peer(),
            id: Some(node_id),
        };

        assert!(matches!(
            p.on_announce(&req, &node_id),
            HandlerReply::Silent
        ));
    }

    #[test]
    fn persistent_defaults_match_hyperdht_value_retention() {
        let cfg = PersistentConfig::default();
        assert_eq!(cfg.max_lru_age, Duration::from_secs(20 * 60));
        let p = Persistent::new(cfg.clone());
        assert_eq!(p.mutables.max_age, Duration::from_secs(48 * 60 * 60));
        assert_eq!(p.immutables.max_age, Duration::from_secs(48 * 60 * 60));
        assert_eq!(p.mutables.max_size, cfg.max_lru_size / 2);
        assert_eq!(p.immutables.max_size, cfg.max_lru_size / 2);
    }

    #[test]
    fn configured_lru_age_applies_to_value_caches_like_hyperdht_max_age() {
        let mut cfg = PersistentConfig::default();
        cfg.max_lru_age = Duration::from_secs(3600);
        let p = Persistent::new(cfg);
        assert_eq!(p.mutables.max_age, Duration::from_secs(3600));
        assert_eq!(p.immutables.max_age, Duration::from_secs(3600));
    }

    #[test]
    fn explicit_value_age_overrides_lru_age() {
        let mut cfg = PersistentConfig::default();
        cfg.max_lru_age = Duration::from_secs(3600);
        cfg.max_value_age = Some(Duration::from_secs(90));
        let p = Persistent::new(cfg);
        assert_eq!(p.mutables.max_age, Duration::from_secs(90));
        assert_eq!(p.immutables.max_age, Duration::from_secs(90));
        assert_eq!(p.router_max_age, Duration::from_secs(3600));
    }

    fn signed_announce_request(
        target: [u8; 32],
        token: [u8; 32],
        node_id: [u8; 32],
        public_key: [u8; 32],
        secret_key: &[u8; 64],
        refresh: Option<[u8; 32]>,
        bump: u64,
        namespace: &[u8; 32],
    ) -> IncomingHyperRequest {
        let peer = crate::hyperdht_messages::HyperPeer {
            public_key,
            relay_addresses: vec![],
        };
        let peer_encoded = crate::hyperdht_messages::encode_hyper_peer_to_bytes(&peer).unwrap();
        let refresh_bytes = refresh.as_ref().map_or(&[][..], |r| r.as_slice());
        let signable = ann_signable(
            &target,
            &token,
            &node_id,
            &peer_encoded,
            refresh_bytes,
            namespace,
        );
        let signature = crate::crypto::sign_detached(&signable, secret_key);
        let msg = crate::hyperdht_messages::AnnounceMessage {
            peer: Some(peer),
            refresh,
            signature: Some(signature),
            bump,
        };
        IncomingHyperRequest {
            command: crate::hyperdht_messages::ANNOUNCE,
            target: Some(target),
            token: Some(token),
            value: Some(crate::hyperdht_messages::encode_announce_to_bytes(&msg).unwrap()),
            from: dummy_peer(),
            id: Some(node_id),
        }
    }

    fn lookup_bump(p: &mut Persistent, target: [u8; 32]) -> Option<u64> {
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::LOOKUP,
            target: Some(target),
            token: None,
            value: None,
            from: dummy_peer(),
            id: None,
        };
        match p.on_lookup(&req) {
            HandlerReply::Value(Some(bytes)) => Some(
                crate::hyperdht_messages::decode_lookup_raw_reply_from_bytes(&bytes)
                    .unwrap()
                    .bump,
            ),
            _ => None,
        }
    }

    #[test]
    fn announce_bump_is_monotonic_and_rejects_far_future_values() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let node_id = [0x33; 32];
        let target = hash(b"group-topic");
        let token = [0x44; 32];

        for bump in [1, 2, 1] {
            let req =
                signed_announce_request(target, token, node_id, pk, &sk, None, bump, &NS_ANNOUNCE);
            assert!(matches!(
                p.on_announce(&req, &node_id),
                HandlerReply::ValueNoToken(None)
            ));
        }
        assert_eq!(lookup_bump(&mut p, target), Some(2));

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let future = now_ms + 24 * 60 * 60 * 1000;
        let req =
            signed_announce_request(target, token, node_id, pk, &sk, None, future, &NS_ANNOUNCE);
        assert!(matches!(
            p.on_announce(&req, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert_eq!(lookup_bump(&mut p, target), Some(2));

        let req =
            signed_announce_request(target, token, node_id, pk, &sk, None, now_ms, &NS_ANNOUNCE);
        assert!(matches!(
            p.on_announce(&req, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert_eq!(lookup_bump(&mut p, target), Some(now_ms));
    }

    #[test]
    fn lookup_with_only_bump_returns_null_like_hyperdht() {
        let mut p = make_persistent();
        let target = hash(b"empty-bump-topic");
        let mut state = State::new();
        crate::compact_encoding::preencode_uint(&mut state, 42);
        state.alloc();
        crate::compact_encoding::encode_uint(&mut state, 42);
        p.bumps.set(to_hex(target), state.buffer);

        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::LOOKUP,
            target: Some(target),
            token: None,
            value: None,
            from: dummy_peer(),
            id: None,
        };
        assert!(matches!(p.on_lookup(&req), HandlerReply::Value(None)));
    }

    #[test]
    fn refresh_only_announce_uses_preimage_chain_without_signature() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let node_id = [0x21; 32];
        let target = hash(b"refresh-topic");
        let token = [0x22; 32];
        let next_refresh = [0x23; 32];
        let active_refresh = hash(&next_refresh);

        let initial = signed_announce_request(
            target,
            token,
            node_id,
            pk,
            &sk,
            Some(active_refresh),
            0,
            &NS_ANNOUNCE,
        );
        assert!(matches!(
            p.on_announce(&initial, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert!(p.refreshes.get(&to_hex(active_refresh)).is_some());

        let refresh_msg = crate::hyperdht_messages::AnnounceMessage {
            peer: None,
            refresh: Some(next_refresh),
            signature: None,
            bump: 0,
        };
        let refresh_req = IncomingHyperRequest {
            command: crate::hyperdht_messages::ANNOUNCE,
            target: Some(target),
            token: Some(token),
            value: Some(crate::hyperdht_messages::encode_announce_to_bytes(&refresh_msg).unwrap()),
            from: Ipv4Peer {
                host: "127.0.0.2".into(),
                port: 4321,
            },
            id: Some(node_id),
        };
        assert!(matches!(
            p.on_announce(&refresh_req, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert!(p.refreshes.get(&to_hex(active_refresh)).is_none());
        assert!(p.refreshes.get(&to_hex(next_refresh)).is_some());
        assert_eq!(p.records.get(&to_hex(target), 20).len(), 1);
    }

    #[test]
    fn expired_self_route_is_not_returned_or_counted() {
        let mut cfg = PersistentConfig::default();
        cfg.max_lru_age = Duration::from_millis(1);
        let mut p = Persistent::new(cfg);
        let target = [0x55u8; 32];
        let key = to_hex(target);
        let inserted_at = Instant::now() - Duration::from_secs(1);
        p.router.insert(
            key.clone(),
            RouterEntry {
                relay: dummy_peer(),
                record: vec![1, 2, 3],
                inserted_at,
            },
        );
        p.router_order.push(Reverse((inserted_at, key)));

        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::FIND_PEER,
            target: Some(target),
            token: None,
            value: None,
            from: dummy_peer(),
            id: None,
        };
        assert!(matches!(p.on_find_peer(&req), HandlerReply::Value(None)));
        assert_eq!(p.stats().router_entries, 0);
        p.gc_router();
        assert!(p.router.is_empty());
    }

    #[test]
    fn self_route_cache_respects_configured_max_size() {
        let mut cfg = PersistentConfig::default();
        cfg.max_lru_size = 2;
        let mut p = Persistent::new(cfg);

        p.set_router(to_hex([0x61; 32]), dummy_peer(), vec![1]);
        p.set_router(to_hex([0x62; 32]), dummy_peer(), vec![2]);
        p.set_router(to_hex([0x63; 32]), dummy_peer(), vec![3]);

        assert_eq!(p.router.len(), 2);
        assert!(!p.router.contains_key(&to_hex([0x61; 32])));
        assert!(p.router.contains_key(&to_hex([0x62; 32])));
        assert!(p.router.contains_key(&to_hex([0x63; 32])));
    }

    #[test]
    fn repeated_self_route_refreshes_do_not_grow_expiry_heap_without_bound() {
        let mut cfg = PersistentConfig::default();
        cfg.max_lru_size = 8;
        let mut p = Persistent::new(cfg);
        let key = to_hex([0x64; 32]);

        for i in 0..(ROUTER_ORDER_STALE_SLACK * 3) {
            p.set_router(key.clone(), dummy_peer(), i.to_le_bytes().to_vec());
        }

        assert_eq!(p.router.len(), 1);
        assert!(
            p.router_order.len() <= ROUTER_ORDER_STALE_SLACK + 2,
            "stale expiry entries should be periodically compacted"
        );
    }

    #[test]
    fn only_self_announces_create_router_entries() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let node_id = [0x31; 32];
        let token = [0x32; 32];
        let group_target = hash(b"group");
        let self_target = hash(&pk);

        let group =
            signed_announce_request(group_target, token, node_id, pk, &sk, None, 0, &NS_ANNOUNCE);
        assert!(matches!(
            p.on_announce(&group, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert!(!p.has_router_entry(&group_target));

        let self_ann =
            signed_announce_request(self_target, token, node_id, pk, &sk, None, 0, &NS_ANNOUNCE);
        assert!(matches!(
            p.on_announce(&self_ann, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert!(p.has_router_entry(&self_target));
    }

    #[test]
    fn unannounce_only_removes_router_for_self_target() {
        let mut p = make_persistent();
        let (pk, sk) = make_keypair();
        let node_id = [0x41; 32];
        let token = [0x42; 32];
        let group_target = hash(b"other-target");
        p.router.insert(
            to_hex(group_target),
            RouterEntry {
                relay: dummy_peer(),
                record: vec![1, 2, 3],
                inserted_at: Instant::now(),
            },
        );

        let mut req = signed_announce_request(
            group_target,
            token,
            node_id,
            pk,
            &sk,
            None,
            0,
            &NS_UNANNOUNCE,
        );
        req.command = crate::hyperdht_messages::UNANNOUNCE;
        assert!(matches!(
            p.on_unannounce(&req, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert!(p.has_router_entry(&group_target));

        let self_target = hash(&pk);
        p.router.insert(
            to_hex(self_target),
            RouterEntry {
                relay: dummy_peer(),
                record: vec![4, 5, 6],
                inserted_at: Instant::now(),
            },
        );
        let mut self_req = signed_announce_request(
            self_target,
            token,
            node_id,
            pk,
            &sk,
            None,
            0,
            &NS_UNANNOUNCE,
        );
        self_req.command = crate::hyperdht_messages::UNANNOUNCE;
        assert!(matches!(
            p.on_unannounce(&self_req, &node_id),
            HandlerReply::ValueNoToken(None)
        ));
        assert!(!p.has_router_entry(&self_target));
    }

    // ── stats tests ───────────────────────────────────────────────────────────

    #[test]
    fn lru_cache_len_empty() {
        let cache = LruCache::new(100, Duration::from_secs(60));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn lru_cache_len_after_set() {
        let mut cache = LruCache::new(100, Duration::from_secs(60));
        cache.set("k1", b"v1".to_vec());
        cache.set("k2", b"v2".to_vec());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn record_cache_record_count() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        assert_eq!(cache.record_count(), 0);
        cache.add("topic1", [0x01u8; 32], b"r1".to_vec());
        cache.add("topic1", [0x02u8; 32], b"r2".to_vec());
        cache.add("topic2", [0x03u8; 32], b"r3".to_vec());
        assert_eq!(cache.record_count(), 3);
    }

    #[test]
    fn record_cache_topic_count() {
        let mut cache = RecordCache::new(100, Duration::from_secs(60), 20);
        assert_eq!(cache.topic_count(), 0);
        cache.add("topic1", [0x01u8; 32], b"r1".to_vec());
        cache.add("topic2", [0x02u8; 32], b"r2".to_vec());
        assert_eq!(cache.topic_count(), 2);
        cache.add("topic1", [0x03u8; 32], b"r3".to_vec());
        assert_eq!(cache.topic_count(), 2);
    }

    #[test]
    fn persistent_stats_empty() {
        let p = make_persistent();
        let s = p.stats();
        assert_eq!(s.records, 0);
        assert_eq!(s.record_topics, 0);
        assert_eq!(s.mutables, 0);
        assert_eq!(s.immutables, 0);
        assert_eq!(s.router_entries, 0);
    }

    #[test]
    fn persistent_stats_after_immutable_put() {
        let mut p = make_persistent();
        let data = b"stats test data".to_vec();
        let target = hash(&data);
        let req = IncomingHyperRequest {
            command: crate::hyperdht_messages::IMMUTABLE_PUT,
            target: Some(target),
            token: Some([0u8; 32]),
            value: Some(data),
            from: dummy_peer(),
            id: None,
        };
        p.on_immutable_put(&req);
        let s = p.stats();
        assert_eq!(s.immutables, 1);
    }
}
