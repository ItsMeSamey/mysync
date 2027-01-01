//! Normal provider-owned authenticated LAN rendezvous. No alternate transport,
//! account/credential copying, disk cache or public DHT policy changes.
use super::lan_discovery::{
    self as discovery, DiscoveryOwner, HintBook, LocalInterface, RetiredHint,
};
use super::{
    CenteralService, OwnedServiceTasks, decode_public_key, linked_device_for_account,
    pairing_seed_authority, wait_runtime_stop,
};
use crate::net::Swarm;
use mdns_sd::{DaemonEvent, ServiceEvent};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

const REFRESH: Duration = Duration::from_secs(60);
// DHT already watches native interface fingerprints and mDNS watches its
// own interfaces. No duplicate polling while a healthy daemon is active.
const LINK_DEBOUNCE: Duration = Duration::from_millis(250);
const OWNER_RETRY: Duration = Duration::from_secs(5);
const UNAVAILABLE_RETRY: Duration = Duration::from_secs(30);
const OWNER_DEADLINE: Duration = Duration::from_secs(5);
const PLATFORM_DEADLINE: Duration = Duration::from_secs(25);
const HINT_COMMAND_DEADLINE: Duration = Duration::from_secs(2);
const DECRYPTS_PER_SECOND: u8 = 32;

#[derive(Clone, PartialEq, Eq)]
pub struct AndroidLanAddress {
    pub address: Ipv4Addr,
    pub prefix: u8,
}

#[derive(Clone, PartialEq, Eq)]
pub struct AndroidLanScope {
    pub generation: u64,
    pub interface: String,
    pub addresses: Vec<AndroidLanAddress>,
}

impl AndroidLanScope {
    fn valid(&self) -> bool {
        self.generation != 0
            && !self.interface.is_empty()
            && self.interface.len() <= 64
            && !self.interface.contains('\0')
            && !self.addresses.is_empty()
            && self.addresses.len() <= 4
            && self
                .addresses
                .iter()
                .all(|a| a.prefix > 0 && a.prefix < 32 && !a.address.is_loopback())
            && self
                .addresses
                .iter()
                .map(|a| a.address)
                .collect::<BTreeSet<_>>()
                .len()
                == self.addresses.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AndroidLanAck {
    Active { generation: u64 },
    // Exact original admitted scope still owns multicast resources, but its
    // fresh signed announcement has not yet been observed. Hold the lease.
    Pending { generation: u64 },
    Retired { generation: u64 },
    Stale,
}

/// One original platform handle, one immutable generation. Cancellation is
/// a nonblocking local fence, never a multicast retirement receipt.
pub(super) struct PlatformFence {
    generation: AtomicU64,
    closed: AtomicBool,
    retired: AtomicBool,
    retired_notify: tokio::sync::Notify,
}
impl PlatformFence {
    pub(super) fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            retired_notify: tokio::sync::Notify::new(),
        }
    }
    pub(super) fn bind(&self, generation: u64) -> bool {
        generation != 0 && match self.generation.compare_exchange(
            0, generation, Ordering::AcqRel, Ordering::Acquire
        ) {
            Ok(_) => true,
            Err(existing) => existing == generation,
        }
    }
    pub(super) fn close(&self, generation: u64) -> bool {
        if !self.bind(generation) {
            return false;
        }
        self.closed.store(true, Ordering::Release);
        true
    }
    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    // Only the actor's exact settled-owner path and authoritative Retired
    // acknowledgements call this. A local close alone never completes it.
    fn mark_retired(&self, generation: u64) -> bool {
        if generation == 0 || self.generation.load(Ordering::Acquire) != generation {
            return false;
        }
        self.closed.store(true, Ordering::Release);
        if !self.retired.swap(true, Ordering::AcqRel) {
            self.retired_notify.notify_waiters();
        }
        true
    }
    fn retired_for(&self, generation: u64) -> bool {
        generation != 0
            && self.generation.load(Ordering::Acquire) == generation
            && self.retired.load(Ordering::Acquire)
    }
    fn record_ack<E>(&self, result: &Result<AndroidLanAck, E>) {
        if let Ok(AndroidLanAck::Retired { generation }) = result {
            let _ = self.mark_retired(*generation);
        }
    }
    pub(super) async fn wait_retired(&self, generation: u64) -> Result<AndroidLanAck, String> {
        if !self.bind(generation) {
            return Err("Android original LAN retirement generation mismatch".into());
        }
        loop {
            let notified = self.retired_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.retired_for(generation) {
                return Ok(AndroidLanAck::Retired { generation });
            }
            notified.await;
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Scope {
    Disabled,
    Desktop,
    Android(AndroidLanScope),
}

struct Authority {
    seed: [u8; 32],
    account: String,
    owner_generation: String,
    local: [u8; 32],
    roster: BTreeSet<[u8; 32]>,
}
impl Authority {
    async fn new(service: &CenteralService, network: &Swarm) -> Option<Self> {
        let state = service.state.lock().await;
        if !pairing_seed_authority(service, &state) {
            return None;
        }
        let local = network.local_public_key();
        if state.current_device_id != hex::encode(local)
            || !linked_device_for_account(&state, local, &state.local_public_key)
        {
            return None;
        }
        Some(Self {
            seed: service.pairing_seed?,
            account: state.local_public_key.clone(),
            owner_generation: state.pairing_owner_generation.clone(),
            local,
            roster: state
                .devices
                .iter()
                .filter(|record| !record.revoked)
                .filter_map(|record| decode_public_key(&record.id).ok())
                .filter(|peer| *peer != local)
                .collect(),
        })
    }
    async fn refresh(&mut self, service: &CenteralService) -> bool {
        let state = service.state.lock().await;
        if state.local_public_key != self.account
            || state.pairing_owner_generation != self.owner_generation
            || state.current_device_id != hex::encode(self.local)
            || !linked_device_for_account(&state, self.local, &self.account)
        {
            self.roster.clear();
            return false;
        }
        self.roster = state
            .devices
            .iter()
            .filter(|record| !record.revoked)
            .filter_map(|record| decode_public_key(&record.id).ok())
            .filter(|peer| *peer != self.local)
            .collect();
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    listener: SocketAddrV4,
    interfaces: Vec<LocalInterface>,
}

fn scoped_interfaces(
    scope: &Scope,
    listener: SocketAddrV4,
    mut interfaces: Vec<LocalInterface>,
) -> Vec<LocalInterface> {
    interfaces.retain(|iface| {
        if !listener.ip().is_unspecified() && *listener.ip() != iface.addr {
            return false;
        }
        match scope {
            Scope::Disabled => false,
            Scope::Desktop => true,
            Scope::Android(scope) => {
                iface.name == scope.interface
                    && scope.addresses.iter().any(|address| {
                        address.address == iface.addr
                            && address.prefix == u32::from(iface.mask).count_ones() as u8
                    })
            }
        }
    });
    if let Scope::Android(scope) = scope {
        // A delayed Java link observation may not be silently restamped onto
        // a different native address set, even if one old address remains.
        if !scope.addresses.iter().all(|address| {
            interfaces.iter().any(|iface| {
                iface.name == scope.interface
                    && iface.addr == address.address
                    && u32::from(iface.mask).count_ones() as u8 == address.prefix
            })
        }) {
            return Vec::new();
        }
    }
    // One compact authenticated advertisement. Prefer physical/private
    // addresses over loopback if more than four are available. A loopback-only
    // ordinary provider remains discoverable without public network access.
    interfaces.sort_by_key(|iface| (iface.addr.is_loopback(), iface.index, iface.addr));
    let mut seen = BTreeSet::new();
    interfaces.retain(|iface| seen.insert(iface.addr));
    interfaces.truncate(4);
    interfaces
}

async fn snapshot(scope: &Scope, network: &Swarm) -> Result<Option<Snapshot>, &'static str> {
    if matches!(scope, Scope::Disabled) {
        return Ok(None);
    }
    let listener = network
        .lan_listener()
        .await
        .map_err(|_| "LAN listener unavailable")?;
    let interfaces =
        discovery::local_interfaces().map_err(|_| "LAN interface enumeration failed")?;
    let interfaces = scoped_interfaces(scope, listener, interfaces);
    Ok((!interfaces.is_empty()).then_some(Snapshot {
        listener,
        interfaces,
    }))
}

fn wall_seconds() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn issue_wait(previous: Option<(u64, Instant)>, wall: u64, now: Instant) -> Option<Instant> {
    let (last_wall, at) = previous?;
    let expiry = at + Duration::from_secs(discovery::LIFE);
    if wall > last_wall || now >= expiry {
        return None;
    }
    if wall < last_wall {
        // A real clock rollback must not freeze publication forever. Once the
        // old signed record's monotonic maximum lifetime elapses, a fresh
        // actual wall timestamp and random name may be used. Peers still
        // independently enforce their wall-clock freshness window.
        return Some(expiry);
    }
    // Same-second turnover: first next-second check, then avoid a busy
    // retry loop if the wall clock is frozen.
    let next = if now < at + Duration::from_secs(1) {
        at + Duration::from_secs(1)
    } else {
        now + Duration::from_secs(5)
    };
    Some(next.min(expiry))
}

struct VerificationBudget {
    start: Instant,
    used: u8,
}
impl VerificationBudget {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            used: 0,
        }
    }
    fn allow(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.start) >= Duration::from_secs(1) {
            self.start = now;
            self.used = 0;
        }
        if self.used >= DECRYPTS_PER_SECOND {
            return false;
        }
        self.used += 1;
        true
    }
}

struct Epoch {
    snapshot: Snapshot,
    owner: DiscoveryOwner,
    published: Option<String>,
    pending: Option<String>,
    previous: Option<String>,
    published_at: Option<Instant>,
    created_at: Instant,
    retiring: bool,
}
impl Epoch {
    fn ready(&self) -> bool {
        !self.retiring
            && self.published.is_some()
            && self.pending.is_none()
            && self.previous.is_none()
    }
    fn due(&self, now: Instant) -> bool {
        self.published_at
            .is_none_or(|at| now.saturating_duration_since(at) >= REFRESH)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivateDecision {
    New,
    Same,
    AlreadyRetired,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetireDecision {
    Current,
    AlreadyRetired,
    NeverAdmitted,
    Stale,
}

struct State {
    scope: Scope,
    android_owner: Option<u64>,
    android_fence: Option<Arc<PlatformFence>>,
    last_android_generation: u64,
    retired_android: Option<u64>,
    epoch: Option<Epoch>,
    epoch_serial: u64,
    book: HintBook,
    // At most one outstanding removal per roster member. New admission for
    // that exact device waits for its prior removal to be observed.
    removals: BTreeMap<[u8; 32], [u8; 24]>,
    last_issue: Option<(u64, Instant)>,
    issue_retry_at: Option<Instant>,
    retry_at: Option<Instant>,
    link_at: Option<(Instant, Option<u64>)>,
    local_notice: u64,
    budget: VerificationBudget,
    health: Option<&'static str>,
    route_health: BTreeMap<[u8; 32], &'static str>,
}

impl State {
    fn new() -> Self {
        Self {
            scope: if cfg!(target_os = "linux") {
                Scope::Desktop
            } else {
                Scope::Disabled
            },
            android_owner: None,
            android_fence: None,
            last_android_generation: 0,
            retired_android: None,
            epoch: None,
            epoch_serial: 0,
            book: HintBook::default(),
            removals: BTreeMap::new(),
            last_issue: None,
            issue_retry_at: None,
            retry_at: None,
            link_at: None,
            local_notice: 0,
            budget: VerificationBudget::new(),
            health: None,
            route_health: BTreeMap::new(),
        }
    }

    fn queue_link(&mut self, notice: Option<u64>, at: Instant) {
        if let Some(notice) = notice {
            self.local_notice = self.local_notice.max(notice);
        }
        match self.link_at {
            Some((old_at, old_notice)) => {
                self.link_at = Some((old_at.min(at), old_notice.max(notice)));
            }
            None => self.link_at = Some((at, notice)),
        }
    }

    fn publication_deadline(&self) -> Option<Instant> {
        if matches!(self.scope, Scope::Disabled) {
            return None;
        }
        let epoch = self.epoch.as_ref().filter(|epoch| !epoch.retiring)?;
        self.issue_retry_at
            .or_else(|| epoch.published_at.map(|published| published + REFRESH))
            .or(Some(epoch.created_at))
    }

    fn deadline(&self) -> Option<Instant> {
        [
            self.link_at.map(|(at, _)| at),
            self.retry_at,
            self.publication_deadline(),
            self.book.next_expiry(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn record_result(&mut self, result: Result<bool, &'static str>, authority_available: bool) {
        let scope_active = !matches!(self.scope, Scope::Disabled);
        let retry_owner =
            self.epoch.as_ref().is_some_and(|epoch| epoch.retiring) || !self.removals.is_empty();
        let unavailable = self.epoch.is_none() && scope_active && authority_available;
        let next_retry = if retry_owner {
            Some(Instant::now() + OWNER_RETRY)
        } else if unavailable {
            Some(Instant::now() + UNAVAILABLE_RETRY)
        } else {
            None
        };
        self.retry_at = next_retry.map(|next| self.retry_at.map_or(next, |old| old.min(next)));
        match result {
            Ok(true) => self.health("LAN discovery ready"),
            Ok(false) if !scope_active => self.health("LAN discovery disabled"),
            Ok(false) if !authority_available => {
                self.health("LAN current account/device authority unavailable")
            }
            Ok(false) => self.health("LAN local link or announcement unavailable"),
            Err(error) => self.health(error),
        }
    }

    async fn ensure_authority(
        &mut self,
        authority: &mut Option<Authority>,
        service: &CenteralService,
        network: &Swarm,
    ) -> Result<bool, &'static str> {
        if let Some(current) = authority.as_mut() {
            if current.refresh(service).await {
                return Ok(true);
            }
            // Existing durable pairing owner generation changed, even if
            // identities returned A -> B -> A before Notify was consumed.
            *authority = None;
            self.fence_android_authority_loss();
        }
        if self.epoch.is_some() || !self.removals.is_empty() {
            self.retire_epoch(network).await?;
        }
        if matches!(self.scope, Scope::Disabled) {
            self.finish_android_retirement()?;
        }
        *authority = Authority::new(service, network).await;
        Ok(authority.is_some())
    }

    // Android's multicast lease authorizes one exact native authority owner.
    // A later account/device owner needs a new platform generation, even if
    // the same account identity returns before the roster event is consumed.
    fn fence_android_authority_loss(&mut self) {
        if matches!(self.scope, Scope::Android(_)) {
            self.scope = Scope::Disabled;
        }
    }

    async fn retire_lost_authority(&mut self, network: &Swarm) -> Result<(), &'static str> {
        self.fence_android_authority_loss();
        self.retire_epoch(network).await?;
        if matches!(self.scope, Scope::Disabled) {
            self.finish_android_retirement()?;
        }
        Ok(())
    }

    fn route_health(&mut self, peer: [u8; 32], stage: Option<&'static str>) {
        if let Some(stage) = stage {
            if self.route_health.insert(peer, stage) != Some(stage) {
                tracing::warn!(
                    stage,
                    "MySync local route status; Internet discovery unchanged"
                );
            }
        } else {
            self.route_health.remove(&peer);
        }
    }

    fn fenced_generation(&self) -> Option<u64> {
        self.android_owner.filter(|_| self.android_fence.as_ref().is_some_and(|f| f.closed()))
    }

    fn check_platform_fence(&self) -> Result<(), &'static str> {
        if self.fenced_generation().is_some() {
            Err("LAN Android original scope fenced")
        } else {
            Ok(())
        }
    }

    fn matching_platform_handle(&self, generation: u64, fence: &Arc<PlatformFence>) -> bool {
        self.android_owner != Some(generation)
            || self.android_fence.as_ref().is_some_and(|original| Arc::ptr_eq(original, fence))
    }

    async fn admit_hint(
        &mut self,
        hint: discovery::VerifiedHint,
        network: &Swarm,
    ) -> Result<bool, &'static str> {
        self.check_platform_fence()?;
        let instance = hint.instance.clone();
        let result = tokio::time::timeout(
            HINT_COMMAND_DEADLINE,
            network.update_lan_hint(
                hint.device,
                hint.revision,
                hint.expires,
                hint.endpoints,
                self.local_notice,
            ),
        )
        .await;
        if self.check_platform_fence().is_err() {
            let retired = self.book.remove_instance(&instance);
            self.remember_removals(retired);
            self.flush_removals(network).await?;
            return Err("LAN Android original scope fenced");
        }
        match result {
            Ok(Ok(())) => {
                self.route_health(hint.device, None);
                Ok(true)
            }
            Ok(Err(peeroxide::SwarmError::LocalHintNetworkMismatch { observed })) => {
                // B may not yet have handled the genuine DHT notice, or may
                // already have handled a newer one. Retry only another exact
                // actual notice, bounded by the original signed lifetime.
                let latest = network.lan_network_notice().max(observed);
                if hint.expires > Instant::now() {
                    self.queue_link(
                        Some(latest.max(self.local_notice)),
                        Instant::now() + Duration::from_secs(1),
                    );
                }
                Ok(false)
            }
            Ok(Err(peeroxide::SwarmError::LocalPeerCleanupUnresolved)) => {
                self.route_health(hint.device, Some("LAN exact local route cleanup debt"));
                // This particular hint was processed, not successfully routed.
                // It must not block independent eligible peers.
                Ok(true)
            }
            Ok(Err(_)) => {
                self.route_health(hint.device, Some("LAN local route admission unavailable"));
                Ok(true)
            }
            Err(_) => {
                let retired = self.book.remove_instance(&instance);
                self.remember_removals(retired);
                self.flush_removals(network).await?;
                self.route_health(hint.device, Some("LAN original local route admission timed out"));
                Ok(true)
            }
        }
    }

    async fn expire_without_authority(&mut self, network: &Swarm) -> Result<(), &'static str> {
        let retired = self.book.retire_ineligible(|_| true, Instant::now());
        self.remember_removals(retired);
        self.flush_removals(network).await
    }

    fn health(&mut self, stage: &'static str) {
        if self.health != Some(stage) {
            self.health = Some(stage);
            if stage != "LAN discovery ready" && stage != "LAN discovery disabled" {
                tracing::warn!(
                    stage,
                    "MySync local discovery status; Internet discovery unchanged"
                );
            }
        }
    }

    fn remember_removals(&mut self, retired: Vec<RetiredHint>) {
        for (peer, revision) in retired {
            self.removals.entry(peer).or_insert(revision);
        }
    }

    async fn flush_removals(&mut self, network: &Swarm) -> Result<(), &'static str> {
        // Bound outstanding commands by the already bounded account roster;
        // no global retry or app/network payload involved.
        let pending: Vec<_> = self
            .removals
            .iter()
            .map(|(peer, rev)| (*peer, *rev))
            .collect();
        for (peer, revision) in pending {
            match tokio::time::timeout(
                HINT_COMMAND_DEADLINE,
                network.remove_lan_hint(peer, revision),
            )
            .await
            {
                Ok(Ok(())) => {
                    self.removals.remove(&peer);
                }
                // The same original swarm actor has closed command admission.
                // It can no longer schedule local hints. Its actual transport
                // owner remains with the normal runtime retirement path.
                Ok(Err(peeroxide::SwarmError::Destroyed)) => {
                    self.removals.clear();
                    return Ok(());
                }
                _ => return Err("LAN hint retirement unconfirmed"),
            }
        }
        Ok(())
    }

    async fn expire(&mut self, authority: &Authority, network: &Swarm) -> Result<(), &'static str> {
        self.route_health.retain(|peer, _| authority.roster.contains(peer));
        let retired = self
            .book
            .retire_ineligible(|peer| authority.roster.contains(peer), Instant::now());
        self.remember_removals(retired);
        self.flush_removals(network).await
    }

    async fn retire_epoch(&mut self, network: &Swarm) -> Result<(), &'static str> {
        let retired = self.book.invalidate_network();
        self.remember_removals(retired);
        let hint_result = self.flush_removals(network).await;
        let daemon_result = if let Some(epoch) = self.epoch.as_mut() {
            epoch.retiring = true;
            match tokio::time::timeout(OWNER_DEADLINE, epoch.owner.retire()).await {
                Ok(Ok(())) => {
                    self.epoch = None;
                    self.issue_retry_at = None;
                    Ok(())
                }
                _ => Err("LAN original multicast daemon retirement unconfirmed"),
            }
        } else {
            Ok(())
        };
        let result = daemon_result.and(hint_result);
        if result.is_ok() {
            self.route_health.clear();
        }
        result
    }

    async fn publish(
        &mut self,
        authority: &Authority,
        network: &Swarm,
    ) -> Result<bool, &'static str> {
        self.check_platform_fence()?;
        let platform_fence = self.android_fence.clone();
        let Some(epoch) = self.epoch.as_mut() else {
            return Ok(false);
        };
        if epoch.retiring {
            return Err("LAN original multicast daemon is retiring");
        }
        if !epoch.due(Instant::now()) {
            return Ok(epoch.ready());
        }
        if epoch.pending.is_some() || epoch.previous.is_some() {
            return Err("LAN previous publication ownership unresolved");
        }
        let issued = wall_seconds().ok_or("LAN discovery wall clock unavailable")?;
        // Distinct same-second revisions cannot supersede one another.
        // Never fabricate a timestamp; next one-second tick retries promptly.
        let now = Instant::now();
        if let Some(wait) = issue_wait(self.last_issue, issued, now) {
            self.issue_retry_at = Some(wait);
            return Ok(epoch.ready());
        }
        self.issue_retry_at = None;
        let instance = discovery::instance_name(&rand::random());
        let addresses: Vec<_> = epoch
            .snapshot
            .interfaces
            .iter()
            .map(|iface| iface.addr)
            .collect();
        let port = epoch.snapshot.listener.port();
        let wire = discovery::seal(
            &authority.seed,
            &instance,
            authority.local,
            issued,
            port,
            &addresses,
            |message| network.sign_device_message(message),
        )
        .ok_or("LAN record signing unavailable")?;
        if platform_fence.as_ref().is_some_and(|f| f.closed()) {
            return Err("LAN Android original scope fenced");
        }
        let name = epoch
            .owner
            .publish(&instance, &wire, port, &epoch.snapshot.interfaces)
            .map_err(|_| "LAN multicast registration rejected")?;
        self.last_issue = Some((issued, now));
        epoch.pending = Some(name.clone());
        match tokio::time::timeout(OWNER_DEADLINE, epoch.owner.wait_published(&name)).await {
            Ok(Ok(())) => {}
            _ => return Err("LAN multicast announcement not observed"),
        }
        if platform_fence.as_ref().is_some_and(|f| f.closed()) {
            return Err("LAN Android original scope fenced");
        }
        epoch.previous = epoch.published.replace(name);
        epoch.pending = None;
        epoch.published_at = Some(Instant::now());
        if let Some(previous) = &epoch.previous {
            match tokio::time::timeout(OWNER_DEADLINE, epoch.owner.withdraw(previous)).await {
                Ok(Ok(())) => epoch.previous = None,
                _ => return Err("LAN prior multicast announcement retirement unconfirmed"),
            }
        }
        if platform_fence.as_ref().is_some_and(|f| f.closed()) {
            return Err("LAN Android original scope fenced");
        }
        Ok(true)
    }

    async fn reconcile(
        &mut self,
        authority: &mut Authority,
        service: &CenteralService,
        network: &Swarm,
        notice: Option<u64>,
    ) -> Result<bool, &'static str> {
        let allowed = authority.refresh(service).await;
        if let Some(generation) = self.fenced_generation() {
            self.retire_platform(generation, network).await?;
            return Ok(false);
        }
        if !allowed || matches!(self.scope, Scope::Disabled) {
            if !allowed {
                self.retire_lost_authority(network).await?;
            } else {
                self.retire_epoch(network).await?;
            }
            if matches!(self.scope, Scope::Disabled) {
                self.finish_android_retirement()?;
                return Ok(false);
            }
            return Err("LAN current account/device authority unavailable");
        }
        if self.epoch.as_ref().is_some_and(|epoch| epoch.retiring) {
            self.retire_epoch(network).await?;
        }
        self.expire(authority, network).await?;
        let current = match snapshot(&self.scope, network).await {
            Ok(value) => value,
            Err(error) => {
                self.retire_epoch(network).await?;
                return Err(error);
            }
        };
        let Some(current) = current else {
            self.retire_epoch(network).await?;
            return Ok(false);
        };
        self.check_platform_fence()?;
        let changed = self
            .epoch
            .as_ref()
            .is_some_and(|epoch| epoch.snapshot != current);
        if changed {
            self.retire_epoch(network).await?;
        } else if notice.is_some() && self.epoch.is_some() {
            // Exact native scope unchanged. The normal actor cleared its
            // local hints on this real notification; revalidate only the
            // still-live authenticated records, with their original expiry.
            for hint in self
                .book
                .live_hints(|peer| authority.roster.contains(peer), Instant::now())
            {
                if !self.removals.contains_key(&hint.device)
                    && !self.admit_hint(hint, network).await?
                {
                    break;
                }
            }
        }
        self.check_platform_fence()?;
        if self.epoch.is_none() {
            // Store exact owner synchronously before any configure/browse
            // operation. A panic/cancel leaves it in the retained runtime.
            let next_serial = self.epoch_serial.checked_add(1).ok_or("LAN daemon generation exhausted")?;
            let owner = DiscoveryOwner::new().map_err(|_| "LAN multicast daemon unavailable")?;
            self.epoch_serial = next_serial;
            self.epoch = Some(Epoch {
                snapshot: current,
                owner,
                published: None,
                pending: None,
                previous: None,
                published_at: None,
                created_at: Instant::now(),
                retiring: false,
            });
            let epoch = self.epoch.as_mut().expect("original discovery owner");
            if epoch.owner.configure(&epoch.snapshot.interfaces).is_err()
                || epoch.owner.browse().is_err()
            {
                self.retire_epoch(network).await?;
                return Err("LAN multicast interface or browse setup failed");
            }
        }
        match self.publish(authority, network).await {
            Ok(ready) => Ok(ready),
            Err(error) => {
                // Exact daemon retirement settles any ambiguity (including a
                // name conflict) before a replacement can publish.
                self.retire_epoch(network).await?;
                Err(error)
            }
        }
    }

    async fn on_event(
        &mut self,
        event: ServiceEvent,
        authority: &mut Authority,
        service: &CenteralService,
        network: &Swarm,
    ) -> Result<(), &'static str> {
        self.check_platform_fence()?;
        match event {
            ServiceEvent::ServiceRemoved(_, name) => {
                let retired = self.book.remove_instance(&name);
                self.remember_removals(retired);
                self.flush_removals(network).await?;
            }
            ServiceEvent::ServiceResolved(record) => {
                let now = Instant::now();
                if !self.budget.allow(now) {
                    return Ok(());
                }
                if !authority.refresh(service).await {
                    self.retire_lost_authority(network).await?;
                    return Err("LAN current account/device authority unavailable");
                }
                if let Some((_, notice)) = self.link_at.take() {
                    // A single fresh advert may be all we get for 60 seconds.
                    // Spend the existing verification budget and reconcile
                    // the actual native snapshot now rather than discard it.
                    // A replacement daemon must see its own fresh Resolve.
                    let original = self.epoch_serial;
                    self.reconcile(authority, service, network, notice).await?;
                    if self.epoch.is_none() || self.epoch_serial != original {
                        return Ok(());
                    }
                    if !authority.refresh(service).await {
                        self.retire_lost_authority(network).await?;
                        return Err("LAN current account/device authority unavailable");
                    }
                }
                let now = Instant::now();
                let Some(wall) = wall_seconds() else {
                    return Ok(());
                };
                self.expire(authority, network).await?;
                let Some(epoch) = self.epoch.as_ref().filter(|epoch| !epoch.retiring) else {
                    return Ok(());
                };
                let Some(hint) = discovery::open_resolved(
                    &authority.seed,
                    authority.local,
                    |peer| authority.roster.contains(peer),
                    &record,
                    &epoch.snapshot.interfaces,
                    wall,
                    now,
                ) else {
                    return Ok(());
                };
                self.check_platform_fence()?;
                if self.removals.contains_key(&hint.device) {
                    return Ok(());
                }
                if self
                    .book
                    .accept(hint.clone(), |peer| authority.roster.contains(peer), now)
                {
                    let _ = self.admit_hint(hint, network).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn finish_android_retirement(&mut self) -> Result<(), &'static str> {
        if self.epoch.is_some() || !self.removals.is_empty() {
            return Err("LAN original platform retirement still owns resources");
        }
        if let Some(generation) = self.android_owner {
            let fence = self.android_fence.as_ref().ok_or("LAN original platform retirement token unavailable")?;
            if !fence.mark_retired(generation) {
                return Err("LAN original platform retirement token mismatch");
            }
            self.android_owner = None;
            self.android_fence = None;
            self.retired_android = Some(generation);
            self.link_at = None;
            self.retry_at = None;
        }
        Ok(())
    }

    fn activation_decision(&self, scope: &AndroidLanScope) -> ActivateDecision {
        let generation = scope.generation;
        if self.retired_android == Some(generation) {
            return ActivateDecision::AlreadyRetired;
        }
        if generation > self.last_android_generation {
            return ActivateDecision::New;
        }
        if generation == self.last_android_generation
            && self.android_owner == Some(generation)
            && self.scope == Scope::Android(scope.clone())
        {
            return ActivateDecision::Same;
        }
        ActivateDecision::Stale
    }

    fn retirement_decision(&self, generation: u64) -> RetireDecision {
        if self.retired_android == Some(generation) {
            RetireDecision::AlreadyRetired
        } else if self.android_owner == Some(generation) {
            RetireDecision::Current
        } else if generation > self.last_android_generation
            && self.android_owner.is_none()
            && self.epoch.is_none()
            && self.removals.is_empty()
            && matches!(self.scope, Scope::Disabled)
        {
            RetireDecision::NeverAdmitted
        } else {
            RetireDecision::Stale
        }
    }

    fn fence_never_admitted(&mut self, generation: u64) -> bool {
        if self.retirement_decision(generation) != RetireDecision::NeverAdmitted {
            return false;
        }
        self.last_android_generation = generation;
        self.retired_android = Some(generation);
        true
    }

    async fn activate_without_authority(
        &mut self,
        scope: AndroidLanScope,
        network: &Swarm,
    ) -> Result<AndroidLanAck, &'static str> {
        if !scope.valid() {
            return Err("invalid Android LAN scope");
        }
        let generation = scope.generation;
        match self.activation_decision(&scope) {
            ActivateDecision::AlreadyRetired => return Ok(AndroidLanAck::Retired { generation }),
            ActivateDecision::Stale => return Ok(AndroidLanAck::Stale),
            _ => {}
        }
        self.scope = Scope::Disabled;
        self.retire_epoch(network).await?;
        self.finish_android_retirement()?;
        self.last_android_generation = generation;
        self.retired_android = Some(generation);
        Ok(AndroidLanAck::Retired { generation })
    }

    async fn activate(
        &mut self,
        scope: AndroidLanScope,
        fence: Arc<PlatformFence>,
        authority: &mut Authority,
        service: &CenteralService,
        network: &Swarm,
    ) -> Result<AndroidLanAck, &'static str> {
        if !scope.valid() {
            return Err("invalid Android LAN scope");
        }
        let generation = scope.generation;
        let decision = self.activation_decision(&scope);
        match decision {
            ActivateDecision::AlreadyRetired => return Ok(AndroidLanAck::Retired { generation }),
            ActivateDecision::Stale => return Ok(AndroidLanAck::Stale),
            _ => {}
        }
        if decision == ActivateDecision::New {
            if self.android_owner.is_some() {
                self.scope = Scope::Disabled;
                self.retire_epoch(network).await?;
                self.finish_android_retirement()?;
            }
            self.last_android_generation = generation;
            self.android_owner = Some(generation);
            self.android_fence = Some(fence);
            self.scope = Scope::Android(scope);
        }
        if self.fenced_generation() == Some(generation) {
            return self.retire_platform(generation, network).await;
        }
        let mut ready = match self.reconcile(authority, service, network, None).await {
            Ok(ready) => ready,
            Err(error) if self.epoch.is_none() && self.removals.is_empty() => {
                self.health(error);
                self.scope = Scope::Disabled;
                self.finish_android_retirement()?;
                return Ok(AndroidLanAck::Retired { generation });
            }
            Err(error) => return Err(error),
        };
        if !ready && self.epoch.is_some() {
            // Same-second rotation: wait one genuine wall second, never stamp
            // a fictitious time or claim an announcement before its receipt.
            tokio::time::sleep(Duration::from_secs(1)).await;
            ready = match self.reconcile(authority, service, network, None).await {
                Ok(ready) => ready,
                Err(error) if self.epoch.is_none() && self.removals.is_empty() => {
                    self.health(error);
                    self.scope = Scope::Disabled;
                    self.finish_android_retirement()?;
                    return Ok(AndroidLanAck::Retired { generation });
                }
                Err(error) => return Err(error),
            };
        }
        if self.fenced_generation() == Some(generation) {
            return self.retire_platform(generation, network).await;
        }
        if ready && self.android_owner == Some(generation) && matches!(self.scope, Scope::Android(_)) {
            return Ok(AndroidLanAck::Active { generation });
        }
        if self.retired_android == Some(generation) {
            return Ok(AndroidLanAck::Retired { generation });
        }
        if self.android_owner == Some(generation)
            && matches!(self.scope, Scope::Android(_))
            && self.epoch.as_ref().is_some_and(|epoch| !epoch.retiring)
            && self.issue_retry_at.is_some()
        {
            // Exact original daemon remains owned. Pending is not an
            // unknown command timeout, cleanup debt, or successful publish.
            return Ok(AndroidLanAck::Pending { generation });
        }
        self.scope = Scope::Disabled;
        self.retire_epoch(network).await?;
        self.finish_android_retirement()?;
        Ok(AndroidLanAck::Retired { generation })
    }

    async fn retire_platform(
        &mut self,
        generation: u64,
        network: &Swarm,
    ) -> Result<AndroidLanAck, &'static str> {
        match self.retirement_decision(generation) {
            RetireDecision::AlreadyRetired => return Ok(AndroidLanAck::Retired { generation }),
            RetireDecision::Stale => return Ok(AndroidLanAck::Stale),
            RetireDecision::NeverAdmitted => {
                if self.fence_never_admitted(generation) {
                    return Ok(AndroidLanAck::Retired { generation });
                }
                return Err("LAN never-admitted retirement fence changed");
            }
            RetireDecision::Current => {}
        }
        self.scope = Scope::Disabled;
        self.retire_epoch(network).await?;
        self.finish_android_retirement()?;
        Ok(AndroidLanAck::Retired { generation })
    }
}

enum Command {
    Activate(
        AndroidLanScope,
        Arc<PlatformFence>,
        oneshot::Sender<Result<AndroidLanAck, String>>,
    ),
    Retire(u64, Arc<PlatformFence>, oneshot::Sender<Result<AndroidLanAck, String>>),
}

pub(super) struct Runtime {
    state: Mutex<State>,
    tx: mpsc::Sender<Command>,
    rx: std::sync::Mutex<Option<mpsc::Receiver<Command>>>,
    started: AtomicBool,
    admission_closed: AtomicBool,
    close_notify: tokio::sync::Notify,
    fence_notify: tokio::sync::Notify,
}

impl Runtime {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(4);
        Self {
            state: Mutex::new(State::new()),
            tx,
            rx: std::sync::Mutex::new(Some(rx)),
            started: AtomicBool::new(false),
            admission_closed: AtomicBool::new(false),
            close_notify: tokio::sync::Notify::new(),
            fence_notify: tokio::sync::Notify::new(),
        }
    }

    pub fn close_admission(&self) {
        self.admission_closed.store(true, Ordering::Release);
        self.close_notify.notify_one();
    }

    pub fn start(
        self: &Arc<Self>,
        service: CenteralService,
        tasks: &OwnedServiceTasks,
        stopped: watch::Receiver<bool>,
    ) -> Result<(), String> {
        if !cfg!(any(target_os = "linux", target_os = "android")) {
            return Ok(());
        }
        if self.admission_closed.load(Ordering::Acquire) {
            return Err("LAN runtime admission closed".into());
        }
        let rx = self
            .rx
            .lock()
            .map_err(|_| "LAN runtime owner unavailable")?
            .take()
            .ok_or("LAN runtime already started")?;
        self.started.store(true, Ordering::Release);
        let owner = self.clone();
        if !tasks.spawn(async move {
            owner.run(service, rx, stopped).await;
        }) {
            self.started.store(false, Ordering::Release);
            return Err("LAN runtime start admission closed".into());
        }
        Ok(())
    }

    async fn request(
        &self,
        command: Command,
        reply: oneshot::Receiver<Result<AndroidLanAck, String>>,
    ) -> Result<AndroidLanAck, String> {
        tokio::time::timeout(PLATFORM_DEADLINE, async {
            self.tx
                .send(command)
                .await
                .map_err(|_| "LAN provider actor stopped")?;
            reply
                .await
                .map_err(|_| "LAN original platform acknowledgement unavailable")?
        })
        .await
        .map_err(|_| "LAN platform acknowledgement pending".to_string())?
    }

    async fn absent_activation_receipt(&self, generation: u64) -> Result<AndroidLanAck, String> {
        let mut state = self.state.lock().await;
        if state.retired_android == Some(generation) {
            return Ok(AndroidLanAck::Retired { generation });
        }
        if state.fence_never_admitted(generation) {
            return Ok(AndroidLanAck::Retired { generation });
        }
        Err("Android original LAN provider actor unavailable or retirement unconfirmed".into())
    }

    pub(super) fn fence_platform(&self, fence: &PlatformFence, generation: u64) -> bool {
        if !cfg!(target_os = "android") || !fence.close(generation) {
            return false;
        }
        self.fence_notify.notify_one();
        true
    }

    pub async fn activate(&self, scope: AndroidLanScope, fence: Arc<PlatformFence>) -> Result<AndroidLanAck, String> {
        if !cfg!(target_os = "android") || !scope.valid() || !fence.bind(scope.generation) {
            return Err("Android LAN provider scope unavailable or invalid".into());
        }
        let generation = scope.generation;
        if fence.retired_for(generation) {
            return Ok(AndroidLanAck::Retired { generation });
        }
        if !self.started.load(Ordering::Acquire) || self.admission_closed.load(Ordering::Acquire) {
            let result = self.absent_activation_receipt(generation).await;
            fence.record_ack(&result);
            return result;
        }
        let (tx, rx) = oneshot::channel();
        let result = self.request(Command::Activate(scope, fence.clone(), tx), rx).await;
        if result.is_err() && !self.started.load(Ordering::Acquire) {
            let result = self.absent_activation_receipt(generation).await;
            fence.record_ack(&result);
            return result;
        }
        fence.record_ack(&result);
        result
    }

    pub async fn retire_platform(&self, generation: u64, fence: Arc<PlatformFence>) -> Result<AndroidLanAck, String> {
        // A proven original retirement survives later actor generations and
        // provider shutdown. Never issue another command to a successor.
        if fence.retired_for(generation) {
            return Ok(AndroidLanAck::Retired { generation });
        }
        if !self.fence_platform(&fence, generation) {
            return Err("Android LAN provider actor unavailable".into());
        }
        if !self.started.load(Ordering::Acquire) {
            let result = self.absent_activation_receipt(generation).await;
            fence.record_ack(&result);
            return result;
        }
        let (tx, rx) = oneshot::channel();
        let result = self.request(Command::Retire(generation, fence.clone(), tx), rx).await;
        if result.is_err() && !self.started.load(Ordering::Acquire) {
            let result = self.absent_activation_receipt(generation).await;
            fence.record_ack(&result);
            return result;
        }
        fence.record_ack(&result);
        result
    }

    pub async fn retire_after_join(&self, service: Option<&CenteralService>) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let Some(network) = service.and_then(|service| service.network.as_ref()) else {
            return if state.epoch.is_none() && state.removals.is_empty() {
                state.scope = Scope::Disabled;
                state.finish_android_retirement().map_err(str::to_string)
            } else {
                Err("LAN original provider network owner unavailable".into())
            };
        };
        state.scope = Scope::Disabled;
        state.retire_epoch(network).await.map_err(str::to_string)?;
        state.finish_android_retirement().map_err(str::to_string)?;
        Ok(())
    }

    async fn run(
        self: Arc<Self>,
        service: CenteralService,
        mut rx: mpsc::Receiver<Command>,
        stopped: watch::Receiver<bool>,
    ) {
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _running = Running(&self.started);
        let Some(network) = service.network.as_ref() else {
            return;
        };
        let mut authority = Authority::new(&service, network).await;
        let mut state = self.state.lock().await;
        let mut network_changes = network.network_changes();
        state.local_notice = network.lan_network_notice();
        if !matches!(state.scope, Scope::Disabled) {
            let notice = state.local_notice;
            state.queue_link(Some(notice), Instant::now());
        }
        let stop = wait_runtime_stop(stopped);
        tokio::pin!(stop);
        loop {
            if self.admission_closed.load(Ordering::Acquire) {
                break;
            }
            enum Input {
                Stop,
                Fence,
                Timer,
                Network(u64),
                NetworkClosed,
                Roster,
                Command(Option<Command>),
                Browse(Option<ServiceEvent>),
                Monitor(Option<DaemonEvent>),
            }
            let deadline = state.deadline();
            let input = tokio::select! {
                _ = &mut stop => Input::Stop,
                _ = self.close_notify.notified() => Input::Stop,
                _ = self.fence_notify.notified() => Input::Fence,
                _ = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                        None => std::future::pending::<()>().await,
                    }
                } => Input::Timer,
                change = network_changes.recv() => match change {
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => Input::NetworkClosed,
                    Ok(notice) => Input::Network(notice),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Input::Network(network.lan_network_notice()),
                },
                _ = service.lan_roster_changed.notified() => Input::Roster,
                command = rx.recv() => Input::Command(command),
                event = async {
                    match state.epoch.as_ref().filter(|epoch| !epoch.retiring) {
                        Some(epoch) => epoch.owner.next().await,
                        None => std::future::pending().await,
                    }
                } => Input::Browse(event),
                event = async {
                    match state.epoch.as_ref().filter(|epoch| !epoch.retiring) {
                        Some(epoch) => epoch.owner.next_monitor().await,
                        None => std::future::pending().await,
                    }
                } => Input::Monitor(event),
            };
            if self.admission_closed.load(Ordering::Acquire) {
                // No new application-visible hint/publication enters after
                // the original provider's admission closed. The exact actor
                // below retires any still-owned epoch before its join.
                break;
            }
            let result = match input {
                Input::Stop | Input::NetworkClosed | Input::Command(None) => break,
                Input::Fence => {
                    if let Some(generation) = state.fenced_generation() {
                        state.retire_platform(generation, network).await.map(|_| false)
                    } else {
                        continue;
                    }
                }
                Input::Command(Some(Command::Activate(scope, fence, reply))) => {
                    let generation = scope.generation;
                    if !state.matching_platform_handle(generation, &fence) {
                        let _ = reply.send(Ok(AndroidLanAck::Stale));
                        continue;
                    }
                    if fence.closed() {
                        let result = state.retire_platform(generation, network).await;
                        let ready = state.epoch.as_ref().is_some_and(Epoch::ready);
                        state.record_result(result.map(|_| ready), authority.is_some());
                        fence.record_ack(&result);
                        let _ = reply.send(result.map_err(str::to_string));
                        continue;
                    }
                    if self.admission_closed.load(Ordering::Acquire) {
                        let generation = scope.generation;
                        let result = state.retire_platform(generation, network).await;
                        fence.record_ack(&result);
                        let _ = reply.send(result.map_err(str::to_string));
                        break;
                    }
                    let result = match state
                        .ensure_authority(&mut authority, &service, network)
                        .await
                    {
                        Ok(true) => {
                            state
                                .activate(
                                    scope,
                                    fence.clone(),
                                    authority.as_mut().expect("current authority"),
                                    &service,
                                    network,
                                )
                                .await
                        }
                        Ok(false) => state.activate_without_authority(scope, network).await,
                        Err(error) => Err(error),
                    };
                    let result = if self.admission_closed.load(Ordering::Acquire) || fence.closed() {
                        match result {
                            Ok(AndroidLanAck::Active { generation } | AndroidLanAck::Pending { generation }) => {
                                state.retire_platform(generation, network).await
                            }
                            other => other,
                        }
                    } else {
                        result
                    };
                    let ready = state.epoch.as_ref().is_some_and(Epoch::ready);
                    state.record_result(result.map(|_| ready), authority.is_some());
                    fence.record_ack(&result);
                    let _ = reply.send(result.map_err(str::to_string));
                    continue;
                }
                Input::Command(Some(Command::Retire(generation, fence, reply))) => {
                    let result = if state.matching_platform_handle(generation, &fence) {
                        state.retire_platform(generation, network).await
                    } else {
                        Ok(AndroidLanAck::Stale)
                    };
                    let ready = state.epoch.as_ref().is_some_and(Epoch::ready);
                    state.record_result(result.map(|_| ready), authority.is_some());
                    fence.record_ack(&result);
                    let _ = reply.send(result.map_err(str::to_string));
                    continue;
                }
                Input::Network(notice) => {
                    if notice >= state.local_notice
                        && (!matches!(state.scope, Scope::Disabled) || state.epoch.is_some())
                    {
                        state.queue_link(Some(notice), Instant::now() + LINK_DEBOUNCE);
                    } else {
                        state.local_notice = state.local_notice.max(notice);
                    }
                    continue;
                }
                Input::Monitor(Some(DaemonEvent::IpAdd(_) | DaemonEvent::IpDel(_))) => {
                    state.queue_link(None, Instant::now() + LINK_DEBOUNCE);
                    continue;
                }
                Input::Timer => {
                    let now = Instant::now();
                    let link = state.link_at.filter(|(at, _)| *at <= now);
                    if link.is_some() {
                        state.link_at = None;
                    }
                    let retry = state.retry_at.is_some_and(|at| at <= now);
                    if retry {
                        state.retry_at = None;
                    }
                    if link.is_some()
                        || retry
                        || state.publication_deadline().is_some_and(|at| at <= now)
                    {
                        match state
                            .ensure_authority(&mut authority, &service, network)
                            .await
                        {
                            Ok(true) => {
                                state
                                    .reconcile(
                                        authority.as_mut().expect("current authority"),
                                        &service,
                                        network,
                                        link.and_then(|(_, notice)| notice),
                                    )
                                    .await
                            }
                            Ok(false) => {
                                state.expire_without_authority(network).await.map(|_| false)
                            }
                            Err(error) => Err(error),
                        }
                    } else if let Some(current) = authority.as_ref() {
                        state
                            .expire(current, network)
                            .await
                            .map(|_| state.epoch.as_ref().is_some_and(Epoch::ready))
                    } else {
                        state.expire_without_authority(network).await.map(|_| false)
                    }
                }
                Input::Roster => {
                    match state
                        .ensure_authority(&mut authority, &service, network)
                        .await
                    {
                        Ok(true)
                            if state.epoch.is_none() && !matches!(state.scope, Scope::Disabled) =>
                        {
                            state
                                .reconcile(
                                    authority.as_mut().expect("current authority"),
                                    &service,
                                    network,
                                    None,
                                )
                                .await
                        }
                        Ok(true) => state
                            .expire(authority.as_ref().expect("current authority"), network)
                            .await
                            .map(|_| state.epoch.as_ref().is_some_and(Epoch::ready)),
                        Ok(false) => Ok(false),
                        Err(error) => Err(error),
                    }
                }
                Input::Browse(Some(event)) => {
                    if let Some(current) = authority.as_mut() {
                        state
                            .on_event(event, current, &service, network)
                            .await
                            .map(|_| state.epoch.as_ref().is_some_and(Epoch::ready))
                    } else {
                        Ok(false)
                    }
                }
                Input::Browse(None) | Input::Monitor(None) => {
                    state.retire_epoch(network).await.map(|_| false)
                }
                Input::Monitor(Some(DaemonEvent::NameChange(change))) => {
                    let exact = state.epoch.as_ref().is_some_and(|epoch| {
                        epoch
                            .published
                            .as_ref()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&change.original))
                    });
                    if exact {
                        state.retire_epoch(network).await.map(|_| false)
                    } else {
                        Ok(state.epoch.as_ref().is_some_and(Epoch::ready))
                    }
                }
                Input::Monitor(Some(_)) => continue,
            };
            state.record_result(result, authority.is_some());
        }
        state.scope = Scope::Disabled;
        if state.retire_epoch(network).await.is_ok() {
            let _ = state.finish_android_retirement();
        }
        // Any unresolved original daemon/hint owner remains in self.state.
        // ServiceRuntimeTasks explicitly retries it after this task joins.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn iface(index: u32, name: &str, address: Ipv4Addr) -> LocalInterface {
        LocalInterface {
            index,
            name: name.into(),
            addr: address,
            mask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: None,
        }
    }
    #[test]
    fn native_scope_filters_actual_listener_and_android_interface() {
        let wifi = iface(4, "wlan0", Ipv4Addr::new(192, 168, 1, 5));
        let wrong = iface(8, "tun0", Ipv4Addr::new(10, 1, 1, 2));
        let loopback = iface(1, "lo", Ipv4Addr::LOCALHOST);
        let scope = Scope::Android(AndroidLanScope {
            generation: 5,
            interface: "wlan0".into(),
            addresses: vec![AndroidLanAddress {
                address: wifi.addr,
                prefix: 24,
            }],
        });
        assert!(matches!(&scope, Scope::Android(s) if s.valid()));
        let all = vec![wifi.clone(), wrong.clone(), loopback.clone()];
        assert!(
            scoped_interfaces(
                &scope,
                SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3000),
                all.clone()
            ) == vec![wifi.clone()]
        );
        assert!(
            scoped_interfaces(&scope, SocketAddrV4::new(wrong.addr, 3000), all.clone()).is_empty()
        );
        assert!(
            scoped_interfaces(
                &Scope::Desktop,
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3000),
                all
            ) == vec![loopback]
        );
        assert!(
            scoped_interfaces(
                &Scope::Disabled,
                SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3000),
                vec![wifi]
            )
            .is_empty()
        );
    }
    #[test]
    fn same_native_snapshot_can_reuse_exact_hints_but_changed_scope_cannot() {
        let link = iface(4, "wlan0", Ipv4Addr::new(192, 168, 1, 5));
        let current = Snapshot {
            listener: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3000),
            interfaces: vec![link.clone()],
        };
        assert!(current == current.clone());
        let mut moved = current.clone();
        moved.interfaces[0].addr = Ipv4Addr::new(192, 168, 2, 5);
        assert!(current != moved);
        let mut port = current.clone();
        port.listener.set_port(3001);
        assert!(current != port);
        let mut index = current.clone();
        index.interfaces[0].index = 5;
        assert!(current != index);
    }

    #[test]
    fn old_platform_generation_never_retires_successor_and_exact_ack_is_idempotent() {
        let scope = AndroidLanScope {
            generation: 7,
            interface: "wlan0".into(),
            addresses: vec![AndroidLanAddress {
                address: Ipv4Addr::new(192, 168, 1, 7),
                prefix: 24,
            }],
        };
        let mut state = State::new();
        state.scope = Scope::Android(scope.clone());
        state.android_owner = Some(7);
        let fence = Arc::new(PlatformFence::new());
        assert!(fence.bind(7));
        state.android_fence = Some(fence);
        state.last_android_generation = 7;
        assert_eq!(state.activation_decision(&scope), ActivateDecision::Same);
        let mut changed = scope.clone();
        changed.interface = "wlan1".into();
        assert_eq!(state.activation_decision(&changed), ActivateDecision::Stale);
        assert_eq!(state.retirement_decision(6), RetireDecision::Stale);
        assert_eq!(state.retirement_decision(7), RetireDecision::Current);
        state.finish_android_retirement().unwrap();
        assert_eq!(state.retirement_decision(7), RetireDecision::AlreadyRetired);
        let mut successor = scope.clone();
        successor.generation = 8;
        assert_eq!(state.activation_decision(&successor), ActivateDecision::New);
        state.scope = Scope::Android(successor.clone());
        state.android_owner = Some(8);
        state.last_android_generation = 8;
        assert_eq!(state.retirement_decision(7), RetireDecision::AlreadyRetired);
        assert_eq!(state.retirement_decision(8), RetireDecision::Current);
        assert_eq!(state.android_owner, Some(8));
    }

    #[tokio::test]
    async fn no_native_actor_receipt_is_exact_and_does_not_guess_a_partial_owner() {
        let runtime = Runtime::new();
        runtime.state.lock().await.scope = Scope::Disabled;
        assert_eq!(
            runtime.absent_activation_receipt(7).await.unwrap(),
            AndroidLanAck::Retired { generation: 7 }
        );
        assert_eq!(
            runtime.absent_activation_receipt(7).await.unwrap(),
            AndroidLanAck::Retired { generation: 7 }
        );
        runtime.state.lock().await.android_owner = Some(8);
        assert!(runtime.absent_activation_receipt(8).await.is_err());
    }

    #[test]
    fn rollback_waits_only_original_signed_monotonic_lifetime() {
        let start = Instant::now();
        let previous = Some((1000, start));
        assert_eq!(
            issue_wait(previous, 1000, start),
            Some(start + Duration::from_secs(1))
        );
        assert_eq!(
            issue_wait(previous, 900, start + Duration::from_secs(2)),
            Some(start + Duration::from_secs(discovery::LIFE))
        );
        assert_eq!(
            issue_wait(previous, 900, start + Duration::from_secs(discovery::LIFE)),
            None
        );
        assert_eq!(
            issue_wait(previous, 1001, start + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn idle_disabled_has_no_poll_and_link_notices_coalesce_exactly() {
        let mut state = State::new();
        state.scope = Scope::Disabled;
        assert!(state.deadline().is_none());
        let now = Instant::now();
        state.queue_link(Some(4), now + LINK_DEBOUNCE);
        state.queue_link(None, now + Duration::from_secs(1));
        state.queue_link(Some(7), now + Duration::from_secs(1));
        assert_eq!(state.link_at, Some((now + LINK_DEBOUNCE, Some(7))));
        assert_eq!(state.local_notice, 7);
    }

    #[test]
    fn retire_before_activate_fences_delayed_generation_without_touching_newer_owner() {
        let mut state = State::new();
        state.scope = Scope::Disabled;
        assert!(state.fence_never_admitted(9));
        let scope = AndroidLanScope {
            generation: 9,
            interface: "wlan0".into(),
            addresses: vec![AndroidLanAddress {
                address: Ipv4Addr::new(192, 168, 2, 7),
                prefix: 24,
            }],
        };
        assert_eq!(
            state.activation_decision(&scope),
            ActivateDecision::AlreadyRetired
        );
        assert_eq!(state.retirement_decision(9), RetireDecision::AlreadyRetired);
        state.android_owner = Some(10);
        state.last_android_generation = 10;
        assert!(!state.fence_never_admitted(11));
        assert_eq!(state.android_owner, Some(10));
    }

    #[test]
    fn authority_loss_disables_original_android_scope_before_retirement() {
        let mut state = State::new();
        let scope = AndroidLanScope {
            generation: 7,
            interface: "wlan0".into(),
            addresses: vec![AndroidLanAddress {
                address: Ipv4Addr::new(192,168,1,7),
                prefix: 24,
            }],
        };
        state.scope = Scope::Android(scope.clone());
        state.android_owner = Some(7);
        let fence = Arc::new(PlatformFence::new());
        assert!(fence.bind(7));
        state.android_fence = Some(fence);
        state.last_android_generation = 7;
        state.fence_android_authority_loss();
        assert!(matches!(state.scope, Scope::Disabled));
        assert_eq!(state.android_owner, Some(7));
        assert_eq!(state.activation_decision(&scope), ActivateDecision::Stale);
        state.finish_android_retirement().unwrap();
        assert_eq!(state.activation_decision(&scope), ActivateDecision::AlreadyRetired);
        let mut successor = scope;
        successor.generation = 8;
        assert_eq!(state.activation_decision(&successor), ActivateDecision::New);
    }

    #[test]
    fn ready_multicast_does_not_clear_independent_route_error() {
        let mut state = State::new();
        let peer = [1;32];
        let other = [2;32];
        state.route_health(peer, Some("exact route failure"));
        state.route_health(other, Some("other failure"));
        state.record_result(Ok(true), true);
        assert_eq!(state.route_health.get(&peer), Some(&"exact route failure"));
        state.route_health(peer, Some("exact route failure"));
        state.route_health(other, None);
        assert_eq!(state.route_health.len(), 1);
        state.route_health(peer, None);
        assert!(state.route_health.is_empty());
    }

    #[tokio::test]
    async fn original_platform_handle_fences_inflight_effect_without_touching_successor() {
        let original = Arc::new(PlatformFence::new());
        assert!(original.bind(7));
        let successor = Arc::new(PlatformFence::new());
        assert!(successor.bind(8));
        let mut state = State::new();
        state.android_owner = Some(7);
        state.android_fence = Some(original.clone());
        assert!(state.matching_platform_handle(7, &original));
        assert!(!state.matching_platform_handle(7, &successor));
        assert!(state.check_platform_fence().is_ok());
        let (ready, waiting) = oneshot::channel();
        let fence = original.clone();
        let task = tokio::spawn(async move {
            assert!(fence.close(7));
            let _ = ready.send(());
        });
        waiting.await.unwrap();
        task.await.unwrap();
        assert_eq!(state.fenced_generation(), Some(7));
        assert!(state.check_platform_fence().is_err());
        assert!(!original.close(8));
        assert!(!successor.closed());
        state.finish_android_retirement().unwrap();
        state.android_owner = Some(8);
        state.android_fence = Some(successor.clone());
        assert!(original.close(7));
        assert!(state.check_platform_fence().is_ok());
        assert!(state.matching_platform_handle(8, &successor));
    }

    #[tokio::test]
    async fn passive_retirement_receipt_only_after_exact_owner_cleanup() {
        let mut state = State::new();
        let original = Arc::new(PlatformFence::new());
        assert!(original.bind(7));
        state.android_owner = Some(7);
        state.android_fence = Some(original.clone());
        state.scope = Scope::Disabled;
        // An unresolved exact hint removal must retain the original owner.
        state.removals.insert([1; 32], [2; 24]);
        assert!(original.close(7));
        assert!(state.finish_android_retirement().is_err());
        assert_eq!(state.android_owner, Some(7));
        let wait = original.wait_retired(7);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(Duration::from_millis(1), &mut wait).await.is_err());
        assert!(original.wait_retired(8).await.is_err());
        state.removals.clear();
        state.finish_android_retirement().unwrap();
        assert_eq!(wait.await.unwrap(), AndroidLanAck::Retired { generation: 7 });
        assert_eq!(original.wait_retired(7).await.unwrap(), AndroidLanAck::Retired { generation: 7 });
        let successor = Arc::new(PlatformFence::new());
        assert!(successor.bind(8));
        state.android_owner = Some(8);
        state.android_fence = Some(successor.clone());
        assert!(original.mark_retired(7));
        assert!(!original.mark_retired(8));
        let stopped = Runtime::new();
        assert_eq!(
            stopped.retire_platform(7, original.clone()).await.unwrap(),
            AndroidLanAck::Retired { generation: 7 }
        );
        assert!(tokio::time::timeout(Duration::from_millis(1), successor.wait_retired(8)).await.is_err());
    }

    #[tokio::test]
    async fn never_admitted_exact_ack_completes_passive_receipt_without_lost_wake() {
        let fence = PlatformFence::new();
        let waiting = fence.wait_retired(9);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(1), &mut waiting).await.is_err());
        assert!(!fence.bind(10));
        let mut state = State::new();
        state.scope = Scope::Disabled;
        assert!(state.fence_never_admitted(9));
        let ack: Result<AndroidLanAck, &str> = Ok(AndroidLanAck::Retired { generation: 9 });
        fence.record_ack(&ack);
        assert_eq!(waiting.await.unwrap(), AndroidLanAck::Retired { generation: 9 });
        assert_eq!(fence.wait_retired(9).await.unwrap(), AndroidLanAck::Retired { generation: 9 });
    }

    #[test]
    fn verification_budget_is_bounded_per_monotonic_window() {
        let mut budget = VerificationBudget::new();
        let start = budget.start;
        for _ in 0..DECRYPTS_PER_SECOND {
            assert!(budget.allow(start));
        }
        assert!(!budget.allow(start));
        assert!(budget.allow(start + Duration::from_secs(1)));
    }
}
