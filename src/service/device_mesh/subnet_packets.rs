//! Explicit same-account subnet packet admission. No OS route or forwarding owner.
use super::*;
use centeral_sdk::protocol::{AppRecord, SessionRecord, SessionStatus, SessionTransport};
use centeral_sdk::subnet::Ipv4Prefix;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc},
    task::JoinHandle,
};
#[path = "subnet_packet_codec.rs"]
mod codec;
use crate::service::device_mesh::owner::Gate;
pub(in crate::service::device_mesh) use codec::Terms as SessionTerms;
use codec::{Control, Negotiation, Terms};
#[path = "subnet_native.rs"]
mod native;
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use native::{
    DeviceSubnetConsumerHandle, DeviceSubnetConsumerPhase, DeviceSubnetConsumerSnapshot,
};
pub use native::{
    DeviceSubnetNativeCleanup, DeviceSubnetNativeLease, DeviceSubnetNativePlan,
    DeviceSubnetNativePrepared, DeviceSubnetNativeRole, DeviceSubnetNativeStatus,
    DeviceSubnetNativeWrite, DeviceSubnetWriteOutcome,
};
const MAX_SESSIONS: usize = 64;
const QUEUE: usize = 32;

/// Canonical comparison addresses, not an endpoint or forwarding permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetPacketAddresses {
    pub local: std::net::Ipv4Addr,
    pub peer: std::net::Ipv4Addr,
    pub book_revision: u64,
    pub changed: bool,
}
#[derive(Clone)]
pub struct DeviceSubnetPacketAddressReview {
    addresses: DeviceSubnetPacketAddresses,
    reviewed: Arc<Mutex<Option<AddressReviewBinding>>>,
}
struct AddressReviewBinding {
    binding: Binding,
    checkpoint: store::SubnetCheckpoint,
    next: super::super::super::addressing::AddressBook,
}
impl DeviceSubnetPacketAddressReview {
    pub fn addresses(&self) -> &DeviceSubnetPacketAddresses {
        &self.addresses
    }
}
fn address_change_quiet(slot: &SlotState, binding: &Binding, changed: bool) -> Result<()> {
    if !changed {
        return Ok(());
    }
    if !binding.owned.is_empty() || !slot.coordinators.is_empty() || slot.platform.is_some() {
        return Err("Finish existing endpoint ownership before assigning packet addresses".into());
    }
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    if slot.native.is_some() {
        return Err("Finish existing native ownership before assigning packet addresses".into());
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if !slot.subnets.connections.is_empty() {
        return Err("Finish existing subnet ownership before assigning packet addresses".into());
    }
    if !slot.subnets.selected.is_empty() {
        return Err(
            "Clear selected subnet grants before assigning additional packet addresses".into(),
        );
    }
    if slot.subnets.packets.values().any(|peer| {
        !peer.gate.closed()
            || peer.gate.count() != 0
            || !peer.native_settled()
            || !peer
                .worker
                .try_lock()
                .is_ok_and(|worker| worker.joined && worker.debt.is_none())
    }) {
        return Err("Finish existing subnet packet ownership before assigning addresses".into());
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct ConnectionAuthority {
    pub(super) binding: Binding,
    pub(super) checkpoint: store::SubnetCheckpoint,
    cache: Arc<store::SubnetCheckpoint>,
    pub(super) terms: Terms,
    pub(super) consumer: bool,
    protected: Vec<Ipv4Prefix>,
    observation: Option<Arc<AtomicBool>>,
}
#[derive(Clone)]
struct Reviewed {
    authority: ConnectionAuthority,
    session: SessionRecord,
}
impl std::ops::Deref for Reviewed {
    type Target = ConnectionAuthority;
    fn deref(&self) -> &Self::Target {
        &self.authority
    }
}
pub struct DeviceSubnetPacketReview(Mutex<Option<Reviewed>>);
/// A retained original Provider capability; not serializable and never restored.
pub struct DeviceSubnetPacketLease {
    controller: super::super::DeviceMeshController,
    peer: Arc<Enrollment>,
}
impl Drop for DeviceSubnetPacketLease {
    fn drop(&mut self) {
        self.peer.gate.close();
    }
}
pub struct DeviceSubnetPacket {
    bytes: Vec<u8>,
    _count: Count,
    _controller: super::super::DeviceMeshController,
}
impl DeviceSubnetPacket {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
#[derive(Clone, Debug)]
pub struct DeviceSubnetPacketStatus {
    pub negotiated: bool,
    pub stopping: bool,
    pub in_flight: usize,
    pub error: Option<String>,
    pub transit: DeviceSubnetTransit,
}
struct Count(Arc<Gate>);
impl Drop for Count {
    fn drop(&mut self) {
        self.0.leave();
    }
}
struct Close(Arc<Gate>);
impl Drop for Close {
    fn drop(&mut self) {
        self.0.close();
    }
}
struct Work {
    bytes: Arc<[u8]>,
    control: Option<Control>,
    _count: Count,
}
#[derive(Default)]
struct Worker {
    join: Option<JoinHandle<Result<()>>>,
    joined: bool,
    debt: Option<String>,
}
pub(super) struct Enrollment {
    reviewed: Reviewed,
    gate: Arc<Gate>,
    _watch: crate::net::ConnectionGenerationGuard,
    machine: Mutex<Negotiation>,
    outgoing: mpsc::Sender<Work>,
    incoming: Mutex<VecDeque<Vec<u8>>>,
    worker: AsyncMutex<Worker>,
    error: Mutex<Option<String>>,
    native_writer: Mutex<Option<Arc<native::Writer>>>,
}
impl Enrollment {
    pub(super) fn stopping(&self) -> bool {
        self.gate.closed()
    }
    fn native_settled(&self) -> bool {
        self.native_writer
            .lock()
            .is_ok_and(|writer| writer.as_ref().is_none_or(|w| w.settled()))
    }
    pub(super) fn state_changed(&self, state: &ServiceState) {
        if session_current(state, &self.reviewed.binding, &self.reviewed.session.id).is_err() {
            self.close();
        }
    }
    pub(super) fn reclaimable(&self, state: &ServiceState) -> bool {
        self.gate.closed()
            && self.gate.count() == 0
            && self.native_settled()
            && self
                .worker
                .try_lock()
                .is_ok_and(|worker| worker.joined && worker.debt.is_none())
            && terminal_same(
                &self.reviewed.session,
                state
                    .sessions
                    .iter()
                    .find(|row| row.id == self.reviewed.session.id),
            )
    }

    pub(super) fn remote(&self) -> [u8; 32] {
        self.reviewed.binding.remote
    }
    fn fail(&self, error: String) {
        *self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
        self.gate.close();
        self.incoming
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
    pub(super) fn close(&self) {
        self.gate.close();
        if let Ok(owned) = self.native_writer.lock()
            && let Some(writer) = owned.as_ref()
        {
            writer.abandon_prepared();
        }
    }
    fn enqueue(&self, bytes: Vec<u8>, control: Option<Control>) -> Result<()> {
        self.gate.enter()?;
        self.outgoing
            .try_send(Work {
                bytes: bytes.into(),
                control,
                _count: Count(self.gate.clone()),
            })
            .map_err(|_| {
                let error = "Subnet packet queue closed or full".to_owned();
                self.fail(error.clone());
                error
            })
    }
    pub(super) async fn join(&self) -> Result<()> {
        let mut worker = self.worker.lock().await;
        if let Some(error) = &worker.debt {
            return Err(error.clone());
        }
        if !worker.joined {
            if let Some(join) = &mut worker.join
                && let Err(error) = join.await
            {
                let debt = format!("Subnet packet worker ownership unresolved: {error}");
                worker.debt = Some(debt.clone());
                return Err(debt);
            }
            worker.join = None;
            worker.joined = true;
        }
        drop(worker);
        let native = self
            .native_writer
            .lock()
            .map_err(|_| "Subnet native owner poisoned")?
            .clone();
        if let Some(native) = native {
            if self.gate.closed() {
                native.abandon_prepared();
            }
            native.wait_settled().await?;
        }
        self.gate.drained().await;
        Ok(())
    }
}

fn terminal_same(original: &SessionRecord, current: Option<&SessionRecord>) -> bool {
    let Some(current) = current else {
        return false;
    };
    if !matches!(
        current.status,
        SessionStatus::Closed | SessionStatus::Rejected
    ) {
        return false;
    }
    let mut identity = current.clone();
    identity.status = original.status;
    identity == *original
}
pub(super) async fn drain_snapshot(peers: Vec<Arc<Enrollment>>) -> Result<()> {
    let mut errors = Vec::new();
    for peer in peers {
        if let Err(error) = peer.join().await {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub(in crate::service::device_mesh) fn registration() -> AppRecord {
    AppRecord {
        id: codec::APP.into(),
        display_name: codec::NAME.into(),
        protocols: vec![codec::PROTOCOL.into()],
    }
}
pub(super) fn connection_authority(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
    remote: [u8; 32],
    prefix: Ipv4Prefix,
    grant_revision: u64,
    consumer: bool,
) -> Result<ConnectionAuthority> {
    let binding = binding_locked(service, state, slot, remote)?;
    let checkpoint = control::checkpoint(service, state, slot)?;
    let protected = protected_endpoints(service)?;
    let (publication, observation) = if consumer {
        let observed =
            slot.subnets
                .observation(&binding, &checkpoint, crate::service::unix_millis())?;
        let grant = checkpoint
            .policy()
            .grants()
            .find(|g| g.revision == grant_revision && !g.revoked)
            .ok_or("Subnet packet grant absent or revoked")?;
        if grant.proposal.prefix() != prefix
            || grant.proposal.router() != remote
            || grant.proposal.consumer() != binding.local
            || grant.proposal.advertisement_revision() != observed.publication.revision()
            || grant.proposal.expires_at_ms() != observed.publication.expires_at_ms()
        {
            return Err("Subnet packet grant tuple changed".into());
        }
        (observed.publication.clone(), Some(observed.live.clone()))
    } else {
        (
            checkpoint
                .publication()
                .ok_or("Router has no saved subnet publication")?
                .clone(),
            None,
        )
    };
    if !publication.prefixes().contains(&prefix) {
        return Err("Prefix not in exact router publication".into());
    }
    let consumer_device = if consumer { binding.local } else { remote };
    let terms = Terms {
        account: binding.account,
        router: if consumer { remote } else { binding.local },
        consumer: consumer_device,
        consumer_address: binding
            .book
            .as_ref()
            .ok_or("Original address book absent")?
            .address(consumer_device)
            .map_err(|e| format!("Subnet consumer address: {e:?}"))?,
        prefix,
        grant_revision,
        publication_revision: publication.revision(),
        expires_at_ms: publication.expires_at_ms(),
    };
    let cache = slot
        .owner
        .as_ref()
        .ok_or("Subnet owner absent")?
        .subnet_packet_snapshot_locked(service, state)?
        .1;
    let authority = ConnectionAuthority {
        cache,
        binding,
        checkpoint,
        terms,
        consumer,
        protected,
        observation,
    };
    connection_current(service, state, slot, &authority)?;
    Ok(authority)
}

fn session_current(state: &ServiceState, binding: &Binding, id: &str) -> Result<SessionRecord> {
    if state.apps.iter().find(|app| app.id == codec::APP) != Some(&registration()) {
        return Err("Subnet packet capability is not explicitly registered".into());
    }
    let record = state
        .sessions
        .iter()
        .find(|record| {
            record.id == id
                && record.owner_app == codec::APP
                && record.protocol == codec::PROTOCOL
                && record.transport == SessionTransport::Datagram
                && record.status == SessionStatus::Open
        })
        .ok_or("Distinct subnet packet session is not open")?;
    let routes = state
        .session_routes
        .get(id)
        .ok_or("Subnet session has no authenticated route")?;
    let [route] = routes.as_slice() else {
        return Err("Subnet session route is ambiguous".into());
    };
    if route.status != SessionStatus::Open
        || crate::service::decode_public_key(&route.account_public_key)? != binding.account
        || route.device_id.as_deref() != Some(hex::encode(binding.remote).as_str())
    {
        return Err("Subnet session authenticated peer differs".into());
    }
    let expected = hex::encode(if route.initiated_by_local {
        binding.remote
    } else {
        binding.local
    });
    let target = match &record.target {
        Target::Device { device_id } => device_id,
        Target::AccountDevice {
            public_key,
            device_id,
        } if crate::service::decode_public_key(public_key)? == binding.account => device_id,
        _ => return Err("Subnet packet session requires one same-account device".into()),
    };
    if target != &expected {
        return Err("Subnet packet session target changed".into());
    }
    Ok(record.clone())
}
pub(super) fn connection_current(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
    original: &ConnectionAuthority,
) -> Result<()> {
    let now = crate::service::unix_millis();
    let current = binding_locked(service, state, slot, original.binding.remote)?;
    let saved = control::checkpoint(service, state, slot)?;
    if current != original.binding
        || saved != original.checkpoint
        || !control::current_generation(service, &current)
        || protected_endpoints(service)? != original.protected
    {
        return Err("Original subnet packet authority changed".into());
    }
    let cache = slot
        .owner
        .as_ref()
        .ok_or("Original subnet owner absent")?
        .subnet_packet_snapshot_locked(service, state)?
        .1;
    if !Arc::ptr_eq(&cache, &original.cache) {
        return Err("Original reviewed checkpoint ownership changed".into());
    }
    original.terms.validate_live(now, &original.protected)?;
    if original.consumer {
        let observed = slot.subnets.observation(&current, &saved, now)?;
        if original
            .observation
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &observed.live))
        {
            return Err("Original subnet packet publication replaced".into());
        }
        let selected = slot
            .subnets
            .selected
            .get(&current.remote)
            .ok_or("Subnet grant is no longer selected")?;
        if selected.binding != current
            || !Arc::ptr_eq(&selected.observation, &observed.live)
            || !selected
                .selection
                .contains_revision(original.terms.grant_revision)
            || !selected
                .selection
                .unsupported_plan(saved.policy(), &current, &original.protected, now)
                .map_err(|e| format!("Subnet selection: {e:?}"))?
                .prefixes
                .contains(&original.terms.prefix)
        {
            return Err("Subnet packet selection changed".into());
        }
    } else {
        let publication = saved.publication().ok_or("Router publication withdrawn")?;
        publication
            .eligible_at(now)
            .map_err(|_| "Router publication expired")?;
        if publication.revision() != original.terms.publication_revision
            || publication.expires_at_ms() != original.terms.expires_at_ms
            || !publication.prefixes().contains(&original.terms.prefix)
        {
            return Err("Router publication differs from reviewed packet scope".into());
        }
    }
    Ok(())
}
fn reviewed_current(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
    original: &Reviewed,
) -> Result<()> {
    connection_current(service, state, slot, &original.authority)?;
    if session_current(state, &original.binding, &original.session.id)? != original.session {
        return Err("Original subnet packet session changed".into());
    }
    Ok(())
}

fn live(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
    peer: &Enrollment,
) -> Result<()> {
    if peer.gate.closed() || slot.stopped || slot.debt.is_some() {
        return Err("Subnet packet admission closed".into());
    }
    let original = &peer.reviewed;
    let binding = &original.binding;
    if slot
        .subnets
        .packets
        .get(&original.session.id)
        .is_none_or(|current| !std::ptr::eq(current.as_ref(), peer))
        || slot.caller_epoch != binding.epoch
        || service.persistent_forward_instance != binding.provider
        || crate::service::decode_public_key(&state.local_public_key)? != binding.account
        || crate::service::decode_public_key(&state.current_device_id)? != binding.local
    {
        return Err("Original subnet packet enrollment changed".into());
    }
    owner::require_device(state, binding.local)?;
    owner::require_device(state, binding.remote)?;
    current_registration(state)?;
    let (book_revision, cache, mut owned) = slot
        .owner
        .as_ref()
        .ok_or("Original subnet owner absent")?
        .subnet_packet_snapshot_locked(service, state)?;
    owned.extend(slot.coordinators.keys().copied());
    owned.sort_unstable();
    owned.dedup();
    if owned != binding.owned
        || state.apps.iter().find(|app| app.id == super::super::APP) != binding.app.as_ref()
        || !Arc::ptr_eq(&cache, &original.cache)
        || binding
            .book
            .as_ref()
            .is_none_or(|book| book.revision() != book_revision)
        || !control::current_generation(service, binding)
        || session_current(state, binding, &original.session.id)? != original.session
        || protected_endpoints(service)? != original.protected
    {
        return Err("Original subnet packet policy, session or generation changed".into());
    }
    let now = crate::service::unix_millis();
    original.terms.validate_live(now, &original.protected)?;
    if original.consumer {
        let observed = slot.subnets.observation(binding, &cache, now)?;
        let selected = slot
            .subnets
            .selected
            .get(&binding.remote)
            .ok_or("Subnet selection removed")?;
        if original
            .observation
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &observed.live))
            || selected.binding != *binding
            || !Arc::ptr_eq(&selected.observation, &observed.live)
            || !selected
                .selection
                .contains_revision(original.terms.grant_revision)
            || !selected
                .selection
                .unsupported_plan(cache.policy(), binding, &original.protected, now)
                .map_err(|e| format!("Subnet selection: {e:?}"))?
                .prefixes
                .contains(&original.terms.prefix)
        {
            return Err("Original subnet packet selection changed".into());
        }
    }
    // Router cache identity pins its explicitly reviewed local publication.
    Ok(())
}

impl super::super::DeviceMeshController {
    /// Read-only projection using the canonical saved address book. No implicit
    /// opt-in, registration, address write, grant, session or route is performed.
    pub async fn review_subnet_packet_addresses(
        &self,
        device: &str,
    ) -> Result<DeviceSubnetPacketAddressReview> {
        let service = self.service(false)?;
        let remote = crate::service::decode_public_key(device)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let binding = binding_locked(service, &state, &slot, remote)?;
        let checkpoint = control::checkpoint(service, &state, &slot)?;
        let book = binding
            .book
            .as_ref()
            .ok_or("Original address book absent")?;
        let owner = slot.owner.as_ref().ok_or("Original subnet owner absent")?;
        let next = owner.subnet_address_preview_locked(service, &state, book, remote)?;
        let changed = &next != book;
        address_change_quiet(&slot, &binding, changed)?;
        let addresses = DeviceSubnetPacketAddresses {
            local: next
                .address(binding.local)
                .map_err(|e| format!("Subnet local address: {e:?}"))?,
            peer: next
                .address(remote)
                .map_err(|e| format!("Subnet peer address: {e:?}"))?,
            book_revision: next.revision(),
            changed,
        };
        Ok(DeviceSubnetPacketAddressReview {
            addresses,
            reviewed: Arc::new(Mutex::new(Some(AddressReviewBinding {
                binding,
                checkpoint,
                next,
            }))),
        })
    }
    /// Commit exactly this reviewed assignment while preserving enabled state,
    /// mappings and tombstones. Active work is never stopped or cleared here.
    pub async fn initialize_subnet_packet_addresses(
        &self,
        review: DeviceSubnetPacketAddressReview,
    ) -> Result<DeviceSubnetPacketAddresses> {
        let original = review
            .reviewed
            .lock()
            .map_err(|_| "Address review poisoned")?
            .take()
            .ok_or("Address review already consumed")?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let binding = binding_locked(service, &state, &slot, original.binding.remote)?;
        if binding != original.binding
            || control::checkpoint(service, &state, &slot)? != original.checkpoint
        {
            return Err("Original packet address review changed".into());
        }
        let book = binding
            .book
            .as_ref()
            .ok_or("Original address book absent")?;
        address_change_quiet(&slot, &binding, &original.next != book)?;
        let owner = slot.owner.as_ref().ok_or("Original subnet owner absent")?;
        if owner.subnet_address_preview_locked(service, &state, book, binding.remote)?
            != original.next
        {
            return Err("Canonical packet address projection changed".into());
        }
        let saved =
            owner.initialize_subnet_addresses_locked(service, &state, book, binding.remote)?;
        if saved != original.next {
            return Err("Saved packet address assignment differs".into());
        }
        Ok(review.addresses)
    }
    /// Pure description for the ordinary explicit RegisterApp/session APIs.
    /// This does not mutate registration, start a session, or enable OS routing.
    pub fn subnet_packet_registration(&self) -> AppRecord {
        registration()
    }
    /// Both peers explicitly review the same tuple. On the consumer grant_revision
    /// is a selected local grant; on the router it is comparison data explicitly
    /// accepted with the router's own current publication and exact consumer.
    pub async fn review_subnet_packet_session(
        &self,
        device: &str,
        session: &str,
        prefix: Ipv4Prefix,
        grant_revision: u64,
        consumer: bool,
    ) -> Result<DeviceSubnetPacketReview> {
        let service = self.service(false)?;
        let remote = crate::service::decode_public_key(device)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        slot.subnets.reclaim_packets(&state);
        let authority = connection_authority(
            service,
            &state,
            &slot,
            remote,
            prefix,
            grant_revision,
            consumer,
        )?;
        let session = session_current(&state, &authority.binding, session)?;
        if slot.subnets.packets.contains_key(&session.id) {
            return Err("Subnet packet session already consumed; use a fresh session".into());
        }
        let reviewed = Reviewed { authority, session };
        reviewed_current(service, &state, &slot, &reviewed)?;
        Ok(DeviceSubnetPacketReview(Mutex::new(Some(reviewed))))
    }
    /// Enroll an already-open exact session. Incoming frames never enroll either peer.
    pub async fn start_subnet_packet_session(
        &self,
        review: DeviceSubnetPacketReview,
    ) -> Result<DeviceSubnetPacketLease> {
        let reviewed = review
            .0
            .lock()
            .map_err(|_| "Subnet packet review poisoned")?
            .take()
            .ok_or("Subnet packet review consumed")?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        reviewed_current(service, &state, &slot, &reviewed)?;
        slot.subnets.reclaim_packets(&state);
        if slot.subnets.packets.len() >= MAX_SESSIONS
            || slot.subnets.packets.contains_key(&reviewed.session.id)
        {
            return Err("Subnet packet session consumed or owner bound reached".into());
        }
        let gate = Arc::new(Gate::new());
        let close = gate.clone();
        let watch = service
            .network
            .as_ref()
            .ok_or("Transport unavailable")?
            .watch_connection_generation(
                reviewed.binding.remote,
                reviewed.binding.generation.ok_or("Generation absent")?,
                move || close.close(),
            )?;
        let mut machine = Negotiation::new(
            reviewed.terms.clone(),
            reviewed.consumer,
            rand::random(),
            Instant::now(),
        )?;
        let initial = machine.initial();
        let (outgoing, receiver) = mpsc::channel(QUEUE);
        let peer = Arc::new(Enrollment {
            reviewed,
            gate,
            _watch: watch,
            machine: Mutex::new(machine),
            outgoing,
            incoming: Mutex::new(VecDeque::new()),
            worker: AsyncMutex::new(Worker::default()),
            error: Mutex::new(None),
            native_writer: Mutex::new(None),
        });
        if peer.gate.closed() || !control::current_generation(service, &peer.reviewed.binding) {
            return Err("Original packet generation ended".into());
        }
        slot.subnets
            .packets
            .insert(peer.reviewed.session.id.clone(), peer.clone());
        if let Some(control) = initial
            && let Err(error) = codec::control(&peer.reviewed.session.id, &control)
                .and_then(|bytes| peer.enqueue(bytes, Some(control)))
        {
            peer.fail(error.clone());
            return Err(error);
        }
        let mut worker = peer
            .worker
            .try_lock()
            .map_err(|_| "New subnet packet worker busy")?;
        let owned = peer.clone();
        let service = service.clone();
        let close = Close(peer.gate.clone());
        worker.join = Some(tokio::spawn(async move {
            let _close = close;
            run(service, owned, receiver).await
        }));
        drop(worker);
        Ok(DeviceSubnetPacketLease {
            controller: self.clone(),
            peer,
        })
    }
}
impl DeviceSubnetPacketLease {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn original_enrollment(&self) -> Arc<Enrollment> {
        self.peer.clone()
    }
    pub fn request_stop(&self) {
        self.peer.close();
    }
    pub async fn stop(&self) -> Result<()> {
        self.request_stop();
        self.peer.join().await
    }
    pub fn status(&self) -> Result<DeviceSubnetPacketStatus> {
        Ok(DeviceSubnetPacketStatus {
            negotiated: self
                .peer
                .machine
                .lock()
                .map_err(|_| "Subnet negotiation poisoned")?
                .ready()
                .is_some(),
            stopping: self.peer.gate.closed(),
            in_flight: self.peer.gate.count(),
            error: self
                .peer
                .error
                .lock()
                .map_err(|_| "Subnet error poisoned")?
                .clone(),
            transit: DeviceSubnetTransit::Unsupported,
        })
    }
    pub async fn send_packet(&self, bytes: Vec<u8>) -> Result<()> {
        self.send_packet_ref(&bytes).await
    }
    async fn send_packet_ref(&self, bytes: &[u8]) -> Result<()> {
        let service = self.controller.service(false)?;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        live(service, &state, &slot, &self.peer)?;
        let machine = self
            .peer
            .machine
            .lock()
            .map_err(|_| "Subnet negotiation poisoned")?;
        let agreement = machine.ready().ok_or("Subnet packet negotiation pending")?;
        agreement.terms.packet(bytes, self.peer.reviewed.consumer)?;
        self.peer.enqueue(
            codec::packet(
                &self.peer.reviewed.session.id,
                agreement.consumer_nonce,
                agreement.router_nonce,
                bytes,
            )?,
            None,
        )
    }
    pub async fn receive_packet(&self) -> Result<Option<DeviceSubnetPacket>> {
        let service = self.controller.service(false)?;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        live(service, &state, &slot, &self.peer)?;
        let machine = self
            .peer
            .machine
            .lock()
            .map_err(|_| "Subnet negotiation poisoned")?;
        let Some(agreement) = machine.ready() else {
            return Ok(None);
        };
        let Some(bytes) = self
            .peer
            .incoming
            .lock()
            .map_err(|_| "Subnet receive poisoned")?
            .pop_front()
        else {
            return Ok(None);
        };
        agreement
            .terms
            .packet(&bytes, !self.peer.reviewed.consumer)?;
        self.peer.gate.enter()?;
        Ok(Some(DeviceSubnetPacket {
            bytes,
            _count: Count(self.peer.gate.clone()),
            _controller: self.controller.clone(),
        }))
    }
}

pub(in crate::service::device_mesh) fn recognized(bytes: &[u8]) -> bool {
    codec::recognized(bytes)
}
impl Slot {
    pub(in crate::service::device_mesh) async fn receive_subnet_packet_frame(
        &self,
        service: &CenteralService,
        key: [u8; 32],
        generation: u64,
        bytes: &[u8],
    ) -> Result<()> {
        let frame = codec::decode(bytes)?;
        let state = service.state.lock().await;
        let slot = self.inner.lock().map_err(|_| "Mesh slot poisoned")?;
        let peer = slot
            .subnets
            .packets
            .get(frame.session)
            .ok_or("No explicitly enrolled subnet packet session")?;
        if key != peer.reviewed.binding.remote
            || Some(generation) != peer.reviewed.binding.generation
        {
            return Err("Subnet frame original peer/generation mismatch".into());
        }
        live(service, &state, &slot, peer)?;
        let result: Result<()> = (|| {
            let mut machine = peer
                .machine
                .lock()
                .map_err(|_| "Subnet negotiation poisoned")?;
            match frame.body {
                codec::Body::Control(control) => {
                    if let Some(reply) = machine.receive(control, Instant::now())? {
                        peer.enqueue(codec::control(frame.session, &reply)?, Some(reply))?;
                    }
                }
                codec::Body::Packet {
                    first,
                    second,
                    bytes,
                } => {
                    let agreement = machine
                        .incoming_agreement()
                        .ok_or("Subnet capability not negotiated")?;
                    if first != agreement.consumer_nonce || second != agreement.router_nonce {
                        return Err("Subnet packet nonce mismatch".into());
                    }
                    agreement.terms.packet(bytes, !peer.reviewed.consumer)?;
                    let mut incoming = peer
                        .incoming
                        .lock()
                        .map_err(|_| "Subnet receive poisoned")?;
                    if incoming.len() >= QUEUE {
                        return Err("Subnet receive queue full".into());
                    }
                    incoming.push_back(bytes.to_vec());
                    peer.gate.changed.notify_waiters();
                }
            }
            Ok(())
        })();
        if let Err(error) = &result {
            peer.fail(error.clone());
        }
        result
    }
    pub(in crate::service::device_mesh) async fn stop_subnet_packets(&self) -> Result<()> {
        let peers = {
            let slot = self.inner.lock().map_err(|_| "Mesh slot poisoned")?;
            slot.subnets.packets.values().cloned().collect::<Vec<_>>()
        };
        for peer in &peers {
            peer.close();
        }
        let mut errors = Vec::new();
        for peer in peers {
            if let Err(error) = peer.join().await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
async fn closed(gate: &Gate) {
    loop {
        let changed = gate.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if gate.closed() {
            return;
        }
        changed.await;
    }
}
async fn run(
    service: CenteralService,
    peer: Arc<Enrollment>,
    mut receiver: mpsc::Receiver<Work>,
) -> Result<()> {
    let result = run_inner(&service, &peer, &mut receiver).await;
    receiver.close();
    while receiver.try_recv().is_ok() {}
    peer.incoming
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    if let Err(error) = &result {
        peer.fail(error.clone());
    }
    result
}
async fn run_inner(
    service: &CenteralService,
    peer: &Enrollment,
    receiver: &mut mpsc::Receiver<Work>,
) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let (deadline, ready) = {
            let machine = peer
                .machine
                .lock()
                .map_err(|_| "Subnet negotiation poisoned")?;
            (machine.deadline(), machine.ready().is_some())
        };
        let work = tokio::select! {biased;
            _=closed(&peer.gate)=>return Ok(()),
            _=tokio::time::sleep_until(deadline.into()),if !ready=>{
                if peer.machine.lock().map_err(|_|"Subnet negotiation poisoned")?.ready().is_some(){continue;}
                return Err("Subnet capability unavailable or negotiation expired".into());
            },
            work=receiver.recv()=>match work {Some(work)=>work,None=>return Ok(())},
            _=tick.tick()=>{
                {let state=service.state.lock().await;let slot=service.mesh.inner.lock().map_err(|_|"Mesh slot poisoned")?;live(service,&state,&slot,peer)?;}
                let control=peer.machine.lock().map_err(|_|"Subnet negotiation poisoned")?.replay();
                let Some(control)=control else {continue};
                let bytes=codec::control(&peer.reviewed.session.id,&control)?.into();
                peer.gate.enter()?;
                Work{bytes,control:Some(control),_count:Count(peer.gate.clone())}
            }
        };
        let network = service.network.as_ref().ok_or("Transport absent")?;
        let generation = peer
            .reviewed
            .binding
            .generation
            .ok_or("Generation absent")?;
        let reservation = network.reserve_shared(
            peer.reviewed.binding.remote,
            Some(generation),
            work.bytes.clone(),
        );
        tokio::pin!(reservation);
        let reserved = tokio::select! {biased;
            _=closed(&peer.gate)=>return Ok(()),
            _=tokio::time::sleep(Duration::from_secs(15))=>return Err("Subnet send admission deadline elapsed".into()),
            result=&mut reservation=>result?,
        };
        let mut pending = {
            let state = service.state.lock().await;
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            live(service, &state, &slot, peer)?;
            let machine = peer
                .machine
                .lock()
                .map_err(|_| "Subnet negotiation poisoned")?;
            if machine.ready().is_none() && Instant::now() >= machine.deadline() {
                return Err("Subnet negotiation expired before commit".into());
            }
            reserved.commit()?.retain()
        };
        // Committed work is settled by this retained task, never a cancelable waiter.
        pending.settle().await?;
        if let Some(control) = &work.control {
            peer.machine
                .lock()
                .map_err(|_| "Subnet negotiation poisoned")?
                .written(control, Instant::now())?;
        }
    }
}

#[cfg(test)]
#[path = "subnet_packet_tests.rs"]
mod tests;
