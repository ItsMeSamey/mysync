//! Current Provider registry admission only. No TUN/session setup or native closure claim.
use super::{addressing::HostPacketPolicy, store::Store};
use crate::service::{CenteralService, ServiceState};
use centeral_sdk::protocol::{SessionStatus, SessionTransport};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;
#[path = "lane.rs"]
mod lane;

const PROTOCOL: &str = "centeral.mesh.ip.v1";
const CLOSED: usize = 1usize << (usize::BITS - 1);
const MAX_PACKETS: usize = 256;
type Result<T> = std::result::Result<T, String>;

pub(super) struct Owner {
    account: [u8; 32],
    local: [u8; 32],
    provider: String,
    inner: Mutex<Inner>,
}
struct Inner {
    store: Store,
    subnet_current: Option<Arc<super::store::SubnetCheckpoint>>,
    subnet_journal_devices: Option<Vec<[u8; 32]>>,
    peers: BTreeMap<u64, Arc<Peer>>,
    seen_sessions: BTreeSet<String>,
    next_id: u64,
    stopped: bool,
    debt: Option<String>,
}
struct Peer {
    key: [u8; 32],
    generation: u64,
    session: String,
    app: String,
    policy: HostPacketPolicy,
    gate: Arc<Gate>,
    // Only the matching fresh control exchange can establish readiness.
    negotiated: AtomicBool,
    lane: std::sync::OnceLock<Arc<lane::Lane>>,
    _watch: crate::net::ConnectionGenerationGuard,
    native_route: std::sync::OnceLock<crate::net::NativeRouteGuard>,
}
impl Peer {
    fn validate_native_route(&self) -> Result<()> {
        if let Some(route) = self.native_route.get() {
            route.validate()?;
        }
        Ok(())
    }
}
/// Data for the fixed helper request, never a helper/TUN/readiness receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NativeBinding {
    pub account: [u8; 32],
    pub local_device: [u8; 32],
    pub peer_device: [u8; 32],
    pub provider_instance: String,
    pub session: String,
    pub generation: u64,
    pub policy_revision: u64,
    pub agreement: super::negotiation::Agreement,
    pub underlays: Vec<std::net::IpAddr>,
}
pub(super) struct Gate {
    value: AtomicUsize,
    pub(super) changed: Notify,
}
impl Gate {
    pub(super) fn closed(&self) -> bool {
        self.value.load(Ordering::Acquire) & CLOSED != 0
    }
    pub(super) fn new() -> Self {
        Self {
            value: AtomicUsize::new(0),
            changed: Notify::new(),
        }
    }
    pub(super) fn close(&self) {
        self.value.fetch_or(CLOSED, Ordering::AcqRel);
        self.changed.notify_waiters();
    }
    pub(super) fn enter(&self) -> Result<()> {
        let mut value = self.value.load(Ordering::Acquire);
        loop {
            if value & CLOSED != 0 || value >= MAX_PACKETS {
                return Err("mesh admission closed or full".into());
            }
            match self.value.compare_exchange_weak(
                value,
                value + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(current) => value = current,
            }
        }
    }
    pub(super) fn leave(&self) {
        self.value.fetch_sub(1, Ordering::AcqRel);
        self.changed.notify_waiters();
    }
    pub(super) fn count(&self) -> usize {
        self.value.load(Ordering::Acquire) & !CLOSED
    }
    pub(super) async fn drained(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count() == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Keeps the actual owner/lock and counted packet admission until the consumer
/// finishes or drops this packet. Not Clone; callers must retain it across I/O.
pub(super) struct Packet {
    bytes: Vec<u8>,
    peer: Arc<Peer>,
    _owner: Arc<Owner>,
}
impl Packet {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
impl Drop for Packet {
    fn drop(&mut self) {
        self.peer.gate.leave();
    }
}

/// Opaque exact peer enrollment, not a cached permission or route-ready receipt.
pub(super) struct PeerHandle {
    owner: Arc<Owner>,
    id: u64,
    gate: Arc<Gate>,
}
impl Drop for PeerHandle {
    fn drop(&mut self) {
        // Close only this enrollment. Counted work remains in the original
        // owner until drained; losing the handle is not a cleanup receipt.
        self.gate.close();
    }
}

impl Owner {
    pub(super) fn status(&self) -> super::Status {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let book = inner.store.book();
        super::Status {
            enabled: book.as_ref().is_ok_and(|book| book.enabled()),
            revision: book.as_ref().ok().map(|book| book.revision()),
            admission_closed: inner.stopped
                || inner.debt.is_some()
                || !book.as_ref().is_ok_and(|book| book.enabled()),
            in_flight: inner.peers.values().map(|peer| peer.gate.count()).sum(),
            debt: inner
                .debt
                .clone()
                .or_else(|| if inner.stopped { None } else { book.err() }),
        }
    }
    /// create=true is explicit opt-in store initialization. Both paths leave
    /// enablement unchanged; neither opens a session, route or new endpoint.
    pub(super) async fn open(service: &CenteralService, create: bool) -> Result<Arc<Self>> {
        Self::open_bound(service, create, None).await
    }
    pub(super) async fn open_subnet_reviewed(
        service: &CenteralService,
        account: [u8; 32],
        local: [u8; 32],
        provider: &str,
        epoch: u64,
    ) -> Result<Arc<Self>> {
        Self::open_bound(service, true, Some((account, local, provider, epoch))).await
    }
    async fn open_bound(
        service: &CenteralService,
        create: bool,
        expected_binding: Option<([u8; 32], [u8; 32], &str, u64)>,
    ) -> Result<Arc<Self>> {
        let state = service.state.lock().await;
        let account = crate::service::decode_public_key(&state.local_public_key)?;
        let local = crate::service::decode_public_key(&state.current_device_id)?;
        require_device(&state, local)?;
        let expected = service
            .unregister_store
            .as_ref()
            .map_err(Clone::clone)?
            .directory_identity()?;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        if slot.stopped || slot.owner.is_some() {
            return Err("mesh slot closed or already owned".into());
        }
        if expected_binding.is_some_and(|expected| {
            expected
                != (
                    account,
                    local,
                    service.persistent_forward_instance.as_str(),
                    slot.caller_epoch,
                )
        }) {
            return Err("Subnet setup identity changed before store creation".into());
        }
        let store = match if create {
            Store::create(&service.base_path, account, expected)
        } else {
            Store::open(&service.base_path, account, expected)
        } {
            Ok(store) => store,
            Err(error) => {
                let error =
                    format!("mesh store unavailable; retained state was not removed: {error}");
                slot.debt = Some(error.clone());
                return Err(error);
            }
        };
        let owner = Arc::new(Self {
            account,
            local,
            provider: service.persistent_forward_instance.clone(),
            inner: Mutex::new(Inner {
                store,
                subnet_current: None,
                subnet_journal_devices: None,
                peers: BTreeMap::new(),
                seen_sessions: state
                    .sessions
                    .iter()
                    .filter(|session| session.protocol == PROTOCOL)
                    .map(|session| session.id.clone())
                    .collect(),
                next_id: 1,
                stopped: false,
                debt: None,
            }),
        });
        owner.state_changed(&state);
        slot.owner = Some(owner.clone());
        slot.debt = None;
        Ok(owner)
    }

    fn current_identity(&self, service: &CenteralService, state: &ServiceState) -> Result<()> {
        if self.provider != service.persistent_forward_instance
            || crate::service::decode_public_key(&state.local_public_key)? != self.account
            || crate::service::decode_public_key(&state.current_device_id)? != self.local
        {
            return Err("mesh account, local device or Provider changed".into());
        }
        Ok(())
    }
    fn current(&self, service: &CenteralService, state: &ServiceState) -> Result<()> {
        self.current_identity(service, state)?;
        require_device(state, self.local)
    }

    pub(super) fn validate_coordinator(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        revision: u64,
        remote: [u8; 32],
    ) -> Result<()> {
        self.current(service, state)?;
        require_device(state, remote)?;
        let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh owner closed or has cleanup debt".into());
        }
        let book = inner.store.book()?;
        if book.revision() != revision {
            return Err("mesh policy review changed".into());
        }
        book.packet_policy(self.local, remote).map_err(debug)?;
        if !lane::account_proof(service, remote, self.account) {
            return Err("mesh authenticated account proof missing".into());
        }
        Ok(())
    }
    pub(super) fn fresh_session(&self, session: &str) -> bool {
        self.inner
            .lock()
            .is_ok_and(|inner| !inner.seen_sessions.contains(session))
    }

    /// Control path only. Keep registry -> mesh lock order and publish only after durability.
    pub(super) async fn save_enabled(
        &self,
        service: &CenteralService,
        expected_revision: u64,
        enabled: bool,
    ) -> Result<super::Status> {
        let state = service.state.lock().await;
        self.current(service, &state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped {
            return Err("mesh owner stopped".into());
        }
        let book = inner.store.book()?.clone();
        if book.revision() != expected_revision {
            return Err("mesh review changed".into());
        }
        close_all(&inner);
        let result = inner
            .store
            .commit(&book.with_enabled(enabled).map_err(debug)?);
        if let Err(error) = &result {
            inner.debt = Some(error.clone());
        }
        result?;
        drop(inner);
        Ok(self.status()) // Saved policy; nonzero in_flight is explicitly not completed disable.
    }

    /// Durable address assignment, never enrollment from peer metadata.
    pub(super) async fn include_device(
        &self,
        service: &CenteralService,
        expected_revision: u64,
        peer: [u8; 32],
    ) -> Result<()> {
        let state = service.state.lock().await;
        self.current(service, &state)?;
        require_device(&state, peer)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped {
            return Err("mesh owner stopped".into());
        }
        let book = inner.store.book()?.clone();
        if book.revision() != expected_revision {
            return Err("mesh review changed".into());
        }
        close_all(&inner);
        let result = inner.store.commit(&book.with_device(peer).map_err(debug)?);
        if let Err(error) = &result {
            inner.debt = Some(error.clone());
        }
        result
    }

    /// Called after successful actual ServiceState persistence under its lock.
    /// No await, network call or reverse lock acquisition. Failure stays local
    /// debt; it must not make the already-successful registry persist look failed.
    pub(super) fn state_changed(&self, state: &ServiceState) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.stopped {
            return;
        }
        let account_valid = crate::service::decode_public_key(&state.local_public_key).ok()
            == Some(self.account)
            && crate::service::decode_public_key(&state.current_device_id).ok() == Some(self.local)
            && require_device(state, self.local).is_ok();
        if !account_valid {
            inner.stopped = true;
            close_all(&inner);
            return;
        }
        for peer in inner.peers.values() {
            if registry_peer(state, self.account, &peer.app, &peer.session, peer.key).is_err() {
                peer.gate.close();
            }
        }
        let book = match inner.store.book() {
            Ok(book) => book.clone(),
            Err(error) => {
                inner.debt = Some(error);
                close_all(&inner);
                return;
            }
        };
        let revoked: Vec<_> = book
            .devices()
            .filter(|(key, already)| !already && require_device(state, *key).is_err())
            .map(|(key, _)| key)
            .collect();
        for key in revoked {
            close_all(&inner);
            let result = inner
                .store
                .book()
                .and_then(|book| book.with_revoked(key).map_err(debug))
                .and_then(|next| inner.store.commit(&next));
            if let Err(error) = result {
                inner.debt = Some(error);
                return;
            }
        }
    }

    pub(super) async fn recover_checkpoint(&self, service: &CenteralService) -> Result<()> {
        let state = service.state.lock().await;
        self.current(service, &state)?;
        {
            let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
            if inner.stopped {
                return Err("mesh owner stopped".into());
            }
            close_all(&inner);
            let result = inner.store.recover_checkpoint();
            inner.debt = result.as_ref().err().cloned();
            result?;
        }
        self.state_changed(&state);
        let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if let Some(error) = &inner.debt {
            return Err(error.clone());
        }
        Ok(())
    }

    pub(super) async fn peer(
        self: &Arc<Self>,
        service: &CenteralService,
        app: &str,
        session: &str,
        key: [u8; 32],
        generation: u64,
    ) -> Result<PeerHandle> {
        self.reap_closed_lanes().await?;
        let state = service.state.lock().await;
        self.current(service, &state)?;
        registry_peer(&state, self.account, app, session, key)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() || inner.peers.len() >= 256 {
            return Err("mesh owner closed or at bound".into());
        }
        if inner.seen_sessions.contains(session) || inner.seen_sessions.len() >= 4096 {
            return Err(
                "mesh requires a fresh session; restored or consumed session refused".into(),
            );
        }
        if inner.peers.values().any(|peer| {
            peer.key == key
                && (peer.gate.value.load(Ordering::Acquire) & CLOSED == 0 || peer.gate.count() != 0)
        }) {
            return Err("original mesh peer admission is still owned".into());
        }
        inner.store.check_named()?; // Control path, not each packet.
        let policy = inner
            .store
            .book()?
            .packet_policy(self.local, key)
            .map_err(debug)?;
        let network = service
            .network
            .as_ref()
            .ok_or("mesh transport unavailable")?;
        let gate = Arc::new(Gate::new());
        let closed = gate.clone();
        let watch = network.watch_connection_generation(key, generation, move || closed.close())?;
        if !network.is_current_generation(&key, generation) {
            return Err("mesh generation changed".into());
        }
        let id = inner.next_id;
        inner.next_id = id
            .checked_add(1)
            .ok_or("mesh admission identity exhausted")?;
        inner.seen_sessions.insert(session.to_owned());
        inner.peers.insert(
            id,
            Arc::new(Peer {
                key,
                generation,
                session: session.into(),
                app: app.into(),
                policy,
                gate: gate.clone(),
                negotiated: AtomicBool::new(false),
                lane: std::sync::OnceLock::new(),
                _watch: watch,
                native_route: std::sync::OnceLock::new(),
            }),
        );
        Ok(PeerHandle {
            owner: self.clone(),
            id,
            gate,
        })
    }

    /// Closes new admissions immediately; cancellation retains every peer/guard
    /// in the original owner. Completion proves counted admission drain only.
    pub(super) async fn retire(&self) -> Result<()> {
        let peers = {
            let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
            inner.stopped = true;
            close_all(&inner);
            inner.peers.values().cloned().collect::<Vec<_>>()
        };
        let mut errors = Vec::new();
        for peer in &peers {
            if let Some(lane) = peer.lane.get()
                && let Err(error) = lane.join().await
            {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        for peer in &peers {
            peer.gate.drained().await;
        }
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        inner.peers.clear();
        inner.store.release_after_subnet_sessions(self.local)?;
        Ok(())
    }

    pub(super) fn stop_admission(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.stopped = true;
        close_all(&inner);
    }
}

impl PeerHandle {
    /// Call only after both endpoints negotiated and before creating the host address.
    /// Recheck after helper installation and at each native dequeue/send. A changed route
    /// closes this enrollment; it never silently rebinds a live native peer to another route.
    pub(super) async fn bind_native(&self, service: &CenteralService) -> Result<NativeBinding> {
        let agreement = self
            .agreement(service)
            .await?
            .ok_or("mesh agreement pending")?;
        let state = service.state.lock().await;
        self.owner.current(service, &state)?;
        let inner = self
            .owner
            .inner
            .lock()
            .map_err(|_| "mesh owner lock poisoned")?;
        let peer = inner.peers.get(&self.id).ok_or("mesh peer retired")?;
        registry_peer(
            &state,
            self.owner.account,
            &peer.app,
            &peer.session,
            peer.key,
        )?;
        let book = inner.store.book()?;
        if inner.stopped
            || inner.debt.is_some()
            || !book.enabled()
            || book.revision() != peer.policy.revision()
            || peer.gate.value.load(Ordering::Acquire) & CLOSED != 0
            || !lane::account_proof(service, peer.key, self.owner.account)
        {
            return Err("native mesh live policy/account proof changed".into());
        }
        let network = service.network.as_ref().ok_or("mesh network unavailable")?;
        if peer.native_route.get().is_none() {
            let gate = peer.gate.clone();
            let route =
                network.bind_native_route(peer.key, peer.generation, move || gate.close())?;
            peer.native_route
                .set(route)
                .map_err(|_| "native route already bound")?;
        }
        peer.validate_native_route()?;
        let underlays = network.native_underlay_destinations()?;
        peer.validate_native_route()?;
        Ok(NativeBinding {
            account: self.owner.account,
            local_device: self.owner.local,
            peer_device: peer.key,
            provider_instance: service.persistent_forward_instance.clone(),
            session: peer.session.clone(),
            generation: peer.generation,
            policy_revision: peer.policy.revision(),
            agreement,
            underlays,
        })
    }
    pub(super) fn close_admission(&self) {
        self.gate.close();
    }
    pub(super) fn admission_closer(&self) -> Arc<dyn Fn() + Send + Sync> {
        let gate = self.gate.clone();
        Arc::new(move || gate.close())
    }
    pub(super) async fn retire(&self) -> Result<()> {
        let peer = {
            let inner = self
                .owner
                .inner
                .lock()
                .map_err(|_| "mesh owner lock poisoned")?;
            inner.peers.get(&self.id).cloned()
        };
        if let Some(peer) = peer {
            peer.gate.close();
            if let Some(lane) = peer.lane.get() {
                lane.join().await?;
            }
            peer.gate.drained().await;
            self.owner
                .inner
                .lock()
                .map_err(|_| "mesh owner lock poisoned")?
                .peers
                .remove(&self.id);
        }
        Ok(()) // Only this packet admission and generation watch are retired.
    }
    /// No filesystem access. The actual current registry is held through
    /// counted admission; already-admitted packets remain owned across revocation.
    pub(super) async fn packet(
        &self,
        service: &CenteralService,
        bytes: Vec<u8>,
        incoming: bool,
    ) -> Result<Packet> {
        let state = service.state.lock().await;
        self.owner.current(service, &state)?;
        let inner = self
            .owner
            .inner
            .lock()
            .map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh admission unavailable".into());
        }
        let peer = inner.peers.get(&self.id).ok_or("mesh admission retired")?;
        if !peer.negotiated.load(Ordering::Acquire) {
            return Err("actual mesh negotiation is not established".into());
        }
        let lane = peer.lane.get().ok_or("mesh lane absent")?;
        if !lane.permits_size(bytes.len())? {
            return Err("mesh packet exceeds agreement or negotiation is pending".into());
        }
        registry_peer(
            &state,
            self.owner.account,
            &peer.app,
            &peer.session,
            peer.key,
        )?;
        let book = inner.store.book()?;
        if !book.enabled()
            || book.revision() != peer.policy.revision()
            || book.account() != self.owner.account
        {
            return Err("mesh policy changed".into());
        }
        if !lane::account_proof(service, peer.key, self.owner.account)
            || service
                .network
                .as_ref()
                .is_none_or(|network| !network.is_current_generation(&peer.key, peer.generation))
        {
            return Err("mesh transport generation ended".into());
        }
        peer.validate_native_route()?;
        peer.policy.validate(&bytes, incoming).map_err(debug)?;
        peer.gate.enter()?;
        Ok(Packet {
            bytes,
            peer: peer.clone(),
            _owner: self.owner.clone(),
        })
    }
}
fn close_all(inner: &Inner) {
    for peer in inner.peers.values() {
        peer.gate.close();
    }
}
pub(super) fn require_device(state: &ServiceState, key: [u8; 32]) -> Result<()> {
    let id = hex::encode(key);
    if state
        .devices
        .iter()
        .any(|device| device.id == id && !device.revoked)
    {
        Ok(())
    } else {
        Err("mesh device is not currently linked and unrevoked".into())
    }
}
fn registry_peer(
    state: &ServiceState,
    account: [u8; 32],
    app: &str,
    session: &str,
    key: [u8; 32],
) -> Result<()> {
    require_device(state, key)?;
    if crate::service::decode_public_key(&state.local_public_key)? != account {
        return Err("mesh account changed".into());
    }
    let record = state
        .sessions
        .iter()
        .find(|value| {
            value.id == session
                && value.owner_app == app
                && value.protocol == PROTOCOL
                && value.transport == SessionTransport::Datagram
                && value.status == SessionStatus::Open
        })
        .ok_or("mesh session is not currently open")?;
    let routes = state
        .session_routes
        .get(session)
        .ok_or("mesh authenticated route missing")?;
    let [route] = routes.as_slice() else {
        return Err("mesh route is ambiguous".into());
    };
    if route.status != SessionStatus::Open
        || crate::service::decode_public_key(&route.account_public_key)? != account
        || route.device_id.as_deref() != Some(hex::encode(key).as_str())
    {
        return Err("mesh authenticated route differs".into());
    }
    // Device is the normal implicit-own-account session API. Its actual route
    // account was authenticated above; explicit AccountDevice stays supported
    // for existing exact-binding callers, without admitting Account/Group scopes.
    let device_id = match &record.target {
        centeral_sdk::protocol::Target::Device { device_id } => device_id,
        centeral_sdk::protocol::Target::AccountDevice {
            public_key,
            device_id,
        } if crate::service::decode_public_key(public_key)? == account => device_id,
        _ => return Err("mesh requires an exact own-account/device session target".into()),
    };
    let expected_target = if route.initiated_by_local {
        hex::encode(key)
    } else {
        state.current_device_id.clone()
    };
    if *device_id != expected_target {
        return Err("mesh session target differs from its exact direction".into());
    }
    Ok(())
}
fn debug(error: impl std::fmt::Debug) -> String {
    format!("mesh: {error:?}")
}

fn subnet_address_steps_locked(
    inner: &Inner,
    expected: &super::addressing::AddressBook,
    local: [u8; 32],
    remote: [u8; 32],
) -> Result<Vec<super::addressing::AddressBook>> {
    if inner.stopped || inner.debt.is_some() {
        return Err("Original address owner requires cleanup or recovery".into());
    }
    if inner.store.book()? != expected || local == remote {
        return Err("Original address assignment changed; review again".into());
    }
    let mut next = expected.clone();
    let mut steps = Vec::new();
    for device in [local, remote] {
        let assigned = next.with_device(device).map_err(debug)?;
        if assigned != next {
            steps.push(assigned.clone());
        }
        next = assigned;
    }
    if !steps.is_empty()
        && inner
            .peers
            .values()
            .any(|peer| !peer.gate.closed() || peer.gate.count() != 0)
    {
        return Err("Finish existing endpoint packet ownership before assigning addresses".into());
    }
    Ok(steps)
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;

// Explicit caller control only. The held account store remains the sole writer.
impl Owner {
    // Caller holds the original ServiceState and Slot locks. These methods do
    // not await or acquire either lock again; Store remains the sole writer.
    #[cfg(all(test, target_os = "linux", feature = "linux-vpn"))]
    pub(super) fn inject_subnet_session_fault(&self, fault: super::store::Fault) {
        self.inner.lock().unwrap().store.fault = Some(fault);
    }
    pub(super) fn subnet_binding_snapshot(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<(
        super::addressing::AddressBook,
        Option<super::store::Journal>,
    )> {
        self.current(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        let book = inner.store.book()?.clone();
        let journal = match inner.store.caller_journal(self.local) {
            Ok(value) => value,
            Err(error) => {
                inner.subnet_current = None;
                inner.subnet_journal_devices = None;
                return Err(error);
            }
        };
        let mut devices: Vec<_> = journal
            .as_ref()
            .into_iter()
            .flat_map(|journal| journal.records().map(|intent| intent.device))
            .collect();
        devices.sort_unstable();
        devices.dedup();
        if inner.subnet_journal_devices.as_ref() != Some(&devices) {
            inner.subnet_current = None;
        }
        inner.subnet_journal_devices = Some(devices);
        Ok((book, journal))
    }
    /// Explicit control-path reconciliation. Equal durable state keeps its live
    /// cache identity; uncertainty or replacement invalidates existing admissions.
    pub(super) fn subnet_checkpoint_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<Option<super::store::SubnetCheckpoint>> {
        self.current(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        let checked = inner.store.subnet_checkpoint(self.local);
        match checked {
            Ok(value) => {
                if inner.subnet_current.as_deref() != value.as_ref() {
                    inner.subnet_current = value.clone().map(Arc::new);
                }
                Ok(value)
            }
            Err(error) => {
                inner.subnet_current = None;
                Err(error)
            }
        }
    }
    /// Packet-path state from this held writer only. External file replacement is
    /// reconciled on explicit control/start/recovery, not detected per packet.
    pub(super) fn subnet_packet_snapshot_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<(u64, Arc<super::store::SubnetCheckpoint>, Vec<[u8; 32]>)> {
        self.current(service, state)?;
        let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        Ok((
            inner.store.book()?.revision(),
            inner
                .subnet_current
                .clone()
                .ok_or("Subnet checkpoint is unreconciled")?,
            inner
                .subnet_journal_devices
                .clone()
                .ok_or("Subnet caller binding is unreconciled")?,
        ))
    }
    /// Prevalidate the full canonical assignment without mutating saved state.
    pub(super) fn subnet_address_preview_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        expected: &super::addressing::AddressBook,
        remote: [u8; 32],
    ) -> Result<super::addressing::AddressBook> {
        self.current(service, state)?;
        require_device(state, remote)?;
        let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        let steps = subnet_address_steps_locked(&inner, expected, self.local, remote)?;
        if !steps.is_empty()
            && inner
                .store
                .subnet_sessions(self.local)?
                .is_some_and(|journal| journal.records().next().is_some())
        {
            return Err("Reconcile original subnet operations before assigning addresses".into());
        }
        Ok(steps.last().cloned().unwrap_or_else(|| expected.clone()))
    }
    /// Explicit reviewed address assignment only. Never enables endpoint mesh.
    pub(super) fn initialize_subnet_addresses_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        expected: &super::addressing::AddressBook,
        remote: [u8; 32],
    ) -> Result<super::addressing::AddressBook> {
        self.current(service, state)?;
        require_device(state, remote)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        let steps = subnet_address_steps_locked(&inner, expected, self.local, remote)?;
        if steps.is_empty() {
            return Ok(expected.clone());
        }
        if inner
            .store
            .subnet_sessions(self.local)?
            .is_some_and(|journal| journal.records().next().is_some())
        {
            return Err("Reconcile original subnet operations before assigning addresses".into());
        }
        // Every planned successor was validated before the first write. An I/O
        // failure can retain a partial monotonic assignment, never live authority.
        inner.subnet_current = None;
        for next in steps {
            if let Err(error) = inner.store.commit(&next) {
                inner.debt = Some(error.clone());
                return Err(error);
            }
        }
        Ok(inner.store.book()?.clone())
    }
    pub(super) fn initialize_subnet_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<super::store::SubnetCheckpoint> {
        self.current(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        inner.subnet_current = None;
        let value = inner.store.initialize_subnet(self.local)?;
        inner.subnet_current = Some(Arc::new(value.clone()));
        Ok(value)
    }
    pub(super) fn recover_subnet_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<()> {
        self.current(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        inner.subnet_current = None;
        inner.store.recover_subnet(self.local)?;
        inner.subnet_current = inner.store.subnet_checkpoint(self.local)?.map(Arc::new);
        Ok(())
    }
    pub(super) fn save_subnet_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        previous: Option<&super::store::SubnetCheckpoint>,
        next: &super::store::SubnetCheckpoint,
    ) -> Result<()> {
        self.current(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        inner.subnet_current = None;
        inner.store.save_subnet(self.local, previous, next)?;
        inner.subnet_current = Some(Arc::new(next.clone()));
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn inject_subnet_save_fault(&self, fault: super::store::Fault) -> Result<()> {
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.store.fault.is_some() {
            return Err("original Store fault is already armed".into());
        }
        inner.store.fault = Some(fault);
        Ok(())
    }
    pub(super) async fn caller_book(
        &self,
        service: &CenteralService,
    ) -> Result<super::addressing::AddressBook> {
        let state = service.state.lock().await;
        self.current(service, &state)?;
        let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("mesh policy cleanup requires retry".into());
        }
        Ok(inner.store.book()?.clone())
    }
    pub(super) async fn caller_journal(
        &self,
        service: &CenteralService,
        recover: bool,
    ) -> Result<Option<super::store::Journal>> {
        let state = service.state.lock().await;
        self.current_identity(service, &state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if recover {
            inner.subnet_current = None;
            inner.subnet_journal_devices = None;
            inner.store.recover_caller(self.local)?;
        }
        inner.store.caller_journal(self.local)
    }
    pub(super) async fn save_caller(
        &self,
        service: &CenteralService,
        previous: Option<&super::store::Journal>,
        next: &super::store::Journal,
    ) -> Result<()> {
        let state = service.state.lock().await;
        self.current_identity(service, &state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        inner.subnet_current = None;
        inner.subnet_journal_devices = None;
        inner.store.save_caller(self.local, previous, next)
    }
    pub(super) fn subnet_sessions_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        recover: bool,
    ) -> Result<Option<super::store::SubnetSessionJournal>> {
        self.current_identity(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if recover {
            inner.subnet_current = None;
            inner.store.recover_subnet_sessions(self.local)?;
        }
        inner.store.subnet_sessions(self.local)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn initialize_subnet_sessions_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<super::store::SubnetSessionJournal> {
        self.current(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        if inner.stopped || inner.debt.is_some() {
            return Err("Mesh cleanup must finish before subnet session setup".into());
        }
        inner.store.initialize_subnet_sessions(self.local)
    }
    /// Cleanup may publish an original terminal intent after admission stopped.
    /// It cannot change identity or resume a session through this storage method.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn save_subnet_sessions_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        previous: &super::store::SubnetSessionJournal,
        next: &super::store::SubnetSessionJournal,
    ) -> Result<()> {
        self.current_identity(service, state)?;
        let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        let result = inner
            .store
            .save_subnet_sessions(self.local, Some(previous), next);
        if result.is_err() {
            inner.subnet_current = None;
        }
        result
    }
}
