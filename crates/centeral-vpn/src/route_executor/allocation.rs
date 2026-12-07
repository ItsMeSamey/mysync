//! Private child module of route_executor. Root-owned allocation and actual authority construction.
//! No function is called at module import. The dispatcher retains every job/owner through closure.
#![forbid(unsafe_code)]
use super::*;
use crate::client_helper_dispatcher::{
    AuthenticatedAttachment, AuthenticatedUnderlayEvidence, AuthenticatedUnderlayRelease,
    ClientAccess,
};
use crate::underlay_wire::{AllocatedPolicy, LeaseBinding};
use centeral_sdk::vpn::{ClientConfiguration, ClientDnsPolicy};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Seek, SeekFrom};
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tun_rs::DeviceBuilder;

#[path = "mesh.rs"]
pub(crate) mod mesh;

#[path = "subnet_consumer.rs"]
pub(crate) mod subnet_consumer;

const CONFIG: &str = "/etc/centeral/vpn-helper.json";
const ROOT: &str = "/run/centeral-vpn";
const CLIENTS: &str = "/run/centeral-vpn/clients";
const ALLOCATION_FORMAT: &str = "centeral.vpn.client-allocation.v1";
const MAX_RECORD: u64 = 32 * 1024;
const MAX_ALLOCATIONS: usize = 1024;
const POLICY_SLOTS: u32 = 64;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AllocatedClientPolicy {
    pub allocation_id: [u8; 16],
    pub binding: LeaseBinding,
    pub policy: AllocatedPolicy,
    pub expires_at_unix_seconds: u64,
}

/// Identity only; this DTO cannot authorize registration or configure DNS.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OwnedClientLink {
    pub binding: LeaseBinding,
    pub policy: AllocatedPolicy,
    pub ifindex: u32,
    pub name: String,
}
/// Minted from this allocation's actual down TUN. A possibly delivered request retains its TUN
/// until the dispatcher observes the exact remote acknowledgment or joined rejection.
#[must_use = "retain a possibly delivered registration through its actual terminal acknowledgment"]
pub struct OwnedClientLinkRegistration {
    owned: OwnedClientLink,
    completion: Option<oneshot::Sender<Result<OwnedClientLink, String>>>,
    _device: Arc<AsyncDevice>,
}
impl OwnedClientLinkRegistration {
    pub fn owned(&self) -> &OwnedClientLink {
        &self.owned
    }
    pub fn acknowledge(
        mut self,
        observed: OwnedClientLink,
    ) -> Result<(), RetainedStartFailure<Self>> {
        if observed != self.owned {
            return Err(RetainedStartFailure {
                reason: "Owned-link acknowledgment belongs to another registration".into(),
                value: Box::new(self),
            });
        }
        if let Some(completion) = self.completion.take() {
            let _ = completion.send(Ok(observed));
        }
        Ok(())
    }
    /// Stops the bind waiter without releasing this request's link-lifetime hold. The dispatcher
    /// must retain a possibly written request until its actual acknowledgment, even after Stop.
    pub fn fail(&mut self, reason: String) {
        if let Some(completion) = self.completion.take() {
            let _ = completion.send(Err(reason));
        }
    }
}
struct LinkRegistrationWait {
    owned: OwnedClientLink,
    response: Option<oneshot::Receiver<Result<OwnedClientLink, String>>>,
    result: Option<Result<OwnedClientLink, String>>,
    deadline: tokio::time::Instant,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstalledConfiguration {
    pool_base: std::net::Ipv4Addr,
    pool_prefix: u8,
    max_lease_seconds: u32,
    #[serde(default)]
    ipv6_pool: Option<crate::protocol::Ipv6Pool>,
}
impl InstalledConfiguration {
    fn validate(&self) -> Result<(), String> {
        let [a, b, _, _] = self.pool_base.octets();
        if !(24..=30).contains(&self.pool_prefix)
            || self.max_lease_seconds == 0
            || self.max_lease_seconds > crate::protocol::MAX_LEASE_SECONDS
            || !(self.pool_base.is_private() || (a == 100 && (64..=127).contains(&b)))
            || u32::from(self.pool_base) & !(u32::MAX << (32 - self.pool_prefix)) != 0
        {
            return Err("Invalid installed helper configuration".into());
        }
        if let Some(pool) = self.ipv6_pool {
            pool.validate().map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

#[must_use = "wait for the original allocation job and retain any returned partial owner"]
pub struct ReservationJob {
    task: Option<JoinHandle<Result<ClientReservation, ReservationFailure>>>,
}
#[must_use = "partial allocation ownership must be closed by the original helper actor"]
pub struct ReservationFailure {
    // Retain the allocator diagnostic with its partial owner. The current wire
    // reports stable error codes; do not discard details or expose them there.
    #[allow(dead_code)]
    pub reason: String,
    pub owner: Option<ClientReservation>,
    never_allocated: Option<Box<NeverAllocated>>,
}
/// Original joined reservation failed before attempting its allocation directory or any network
/// mutation. Missing ownership, a panic, or a consumed result cannot construct this proof.
#[must_use = "consume only for the exact original pre-offer preparation closure"]
pub struct NeverAllocated {
    binding: LeaseBinding,
}
impl NeverAllocated {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
}
impl ReservationFailure {
    pub fn take_never_allocated(&mut self) -> Option<NeverAllocated> {
        self.never_allocated.take().map(|proof| *proof)
    }
}

/// An authenticated attachment can reserve numbers; it cannot create TUN/routes until real Ready.
/// Starting the job immediately produces the join owner that the dispatcher must store.
pub fn start_reserve(
    attachment: Arc<AuthenticatedAttachment>,
    configuration: ClientConfiguration,
) -> ReservationJob {
    ReservationJob {
        task: Some(tokio::spawn(async move {
            reserve(attachment, configuration).await
        })),
    }
}
impl ReservationJob {
    pub async fn wait(&mut self) -> Result<ClientReservation, ReservationFailure> {
        let Some(task) = self.task.as_mut() else {
            return Err(ReservationFailure {
                reason: "Original reservation result was already consumed".into(),
                owner: None,
                never_allocated: None,
            });
        };
        let result = task.await;
        self.task.take();
        match result {
            Ok(result) => result,
            Err(error) => Err(ReservationFailure {
                reason: format!(
                    "Allocation worker failed; root journal requires reconciliation: {error}"
                ),
                owner: None,
                never_allocated: None,
            }),
        }
    }
}

#[must_use = "retain the common allocator and any partial TUN/route ownership"]
pub struct ClientReservation {
    offer: Box<AllocatedClientPolicy>,
    state: Option<Arc<Mutex<AllocationState>>>,
    bind: Option<JoinHandle<Result<(), String>>>,
    bind_joined: bool,
    reserved: bool,
}
#[must_use = "close network, settle actual underlay, then release the original allocation"]
pub struct ClientNetworkAllocation {
    offer: Box<AllocatedClientPolicy>,
    state: Arc<Mutex<AllocationState>>,
    cleanup: Option<JoinHandle<Result<(), String>>>,
    closure: Option<NetworkClosure>,
    activation_start: Option<JoinHandle<Result<(), String>>>,
    release_task: Option<JoinHandle<Result<ReleasedClientAllocation, String>>>,
    closing: Arc<AtomicBool>,
    activation_error: Option<String>,
}
#[must_use = "a rejected start retains its original one-use proof"]
pub struct RetainedStartFailure<T> {
    pub reason: String,
    pub value: Box<T>,
}
/// Minted only after actual joined cleanup and original-link/route observations.
/// A deserialized GUI CleanupStatus cannot construct it.
pub struct NetworkClosure {
    offer: Box<AllocatedClientPolicy>,
}
impl NetworkClosure {
    pub fn offer(&self) -> &AllocatedClientPolicy {
        &self.offer
    }
}
/// Exact joined fail-closed observation for one allocation. It is not deserializable and
/// cannot be manufactured from a public PolicyReceipt or reused after policy change/close.
pub struct SuspendedClientPolicy {
    offer: AllocatedClientPolicy,
    current: watch::Receiver<Option<u64>>,
    revision: u64,
    closing: Arc<AtomicBool>,
}
impl SuspendedClientPolicy {
    pub fn offer(&self) -> &AllocatedClientPolicy {
        &self.offer
    }
    pub fn validate_current(&self) -> Result<(), String> {
        if self.closing.load(Ordering::Acquire)
            || *self.current.borrow() != Some(self.revision)
            || self.current.has_changed().is_err()
        {
            Err("Original joined suspension was superseded or closed".into())
        } else {
            Ok(())
        }
    }
}
/// Only minted after the exact root terminal receipt is fsynced and allocator is released.
pub struct ReleasedClientAllocation {
    offer: AllocatedClientPolicy,
}
impl ReleasedClientAllocation {
    pub fn binding(&self) -> &LeaseBinding {
        &self.offer.binding
    }
    pub fn allocation_id(&self) -> [u8; 16] {
        self.offer.allocation_id
    }
    pub fn policy(&self) -> &AllocatedPolicy {
        &self.offer.policy
    }
}
/// Must be obtained before the dispatcher's retained writer can enqueue PolicyOffer.
/// Issuance alone conservatively requires actual underlay cleanup, even if delivery is lost.
pub struct PolicyOfferPermit {
    offer: AllocatedClientPolicy,
}
impl PolicyOfferPermit {
    pub fn offer(&self) -> &AllocatedClientPolicy {
        &self.offer
    }
}

/// Issued once, only after this actual allocation's route preparation has joined successfully.
/// The real packet actor retains it; neither DTO deserialization nor a GUI flag can mint it.
pub struct PreparedClientPolicy {
    offer: AllocatedClientPolicy,
    configuration: ClientConfiguration,
    device: Arc<AsyncDevice>,
    link: OwnedLinkName,
    evidence: Arc<AuthenticatedUnderlayEvidence>,
    deadline: tokio::time::Instant,
    permission: watch::Receiver<bool>,
    allocation: Arc<Mutex<AllocationState>>,
}
impl PreparedClientPolicy {
    pub fn offer(&self) -> &AllocatedClientPolicy {
        &self.offer
    }
    pub fn configuration(&self) -> &ClientConfiguration {
        &self.configuration
    }
    pub fn device(&self) -> &Arc<AsyncDevice> {
        &self.device
    }
    pub fn revocation(&self) -> watch::Receiver<bool> {
        self.permission.clone()
    }
    pub fn runtime_watch(&self) -> watch::Receiver<crate::client_helper_dispatcher::RuntimeState> {
        self.evidence.runtime_watch()
    }
    /// The original actor owns this token throughout the operation. Waiting for the allocation
    /// mutex is the only await; after it succeeds, intent/setter/result/readback are synchronous.
    pub async fn enable_owned_link(&self, stop: &watch::Receiver<bool>) -> Result<(), String> {
        let mut state = self.allocation.lock().await;
        if *stop.borrow() || stop.has_changed().is_err() {
            return Err("Original packet actor stopped before link activation".into());
        }
        self.validate_current()?;
        if state.network_closed || !state.packet_start_issued {
            return Err("Original packet allocation is no longer prepared".into());
        }
        if !state.packet_enable_attempted {
            state.check_owned_link(true)?;
            let intent = json!({"format":ALLOCATION_FORMAT,"offer":state.offer,"ifindex":self.link.index,
                "ifname":self.link.name,"phase":"owned-link-enable-intent"});
            state.journal.record("packet-enable-intent.json", &intent)?;
            self.validate_current()?;
            if *stop.borrow() || stop.has_changed().is_err() {
                return Err("Original packet actor stopped before the link setter".into());
            }
            state.packet_enable_attempted = true;
            state.packet_enable_result = Some(self.device.enabled(true).map_err(|e| e.to_string()));
        }
        let result = state
            .packet_enable_result
            .as_ref()
            .ok_or("Original link-enable result is unresolved")?
            .clone();
        let record = json!({"format":ALLOCATION_FORMAT,"offer":state.offer,"ifindex":self.link.index,
            "ifname":self.link.name,"setter_result":result});
        state.journal.record("packet-enable-result.json", &record)?;
        self.validate_current()?;
        let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", self.link.name))
            .map_err(|e| e.to_string())?;
        if u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
            .map_err(|e| e.to_string())?
            & 1
            == 0
        {
            return Err(format!(
                "Original owned-link enable did not reach IFF_UP: {result:?}"
            ));
        }
        if let Err(error) = result {
            return Err(format!(
                "Original link setter failed despite observed IFF_UP; retain the enabled-link cleanup owner: {error}"
            ));
        }
        Ok(())
    }
    /// Cheap live binding/expiry checks for each packet; no interface ioctl or filesystem read.
    pub fn validate_liveness(&self) -> Result<(), String> {
        if !*self.permission.borrow()
            || self.permission.has_changed().is_err()
            || tokio::time::Instant::now() >= self.deadline
            || unix_now()? >= self.configuration.expires_at_unix_seconds
        {
            return Err("Original packet preparation has expired or been revoked".into());
        }
        self.evidence
            .validate_current()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn validate_current(&self) -> Result<(), String> {
        self.validate_liveness()?;
        if self.device.if_index().map_err(|e| e.to_string())? != self.link.index
            || self.device.name().map_err(|e| e.to_string())? != self.link.name
        {
            return Err("Prepared packet TUN identity changed".into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct AddressAttempt {
    // Set after the exact immutable intent and immediately before the owned
    // command future. No missing/failed child receipt can authorize re-dispatch.
    attempted: bool,
    result: Option<ChildReceipt>,
}
impl AddressAttempt {
    fn needs_dispatch(&self, observed: bool) -> Result<bool, String> {
        if !self.attempted && self.result.is_none() {
            return if observed {
                Err("An address appeared without this allocation's dispatch".into())
            } else {
                Ok(true)
            };
        }
        let result = self
            .result
            .as_ref()
            .ok_or("Original address command outcome is unresolved; retain cleanup ownership")?;
        if !self.attempted || !result.successful() || !observed {
            return Err("Original address setup did not complete with exact readback; retain cleanup ownership".into());
        }
        Ok(false)
    }
}

struct AllocationState {
    attachment: Arc<AuthenticatedAttachment>,
    configuration: ClientConfiguration,
    offer: AllocatedClientPolicy,
    deadline: tokio::time::Instant,
    allocator: Option<File>,
    journal: RootJournal,
    progress: watch::Sender<String>,
    evidence: Option<Arc<AuthenticatedUnderlayEvidence>>,
    underlay_release: Option<AuthenticatedUnderlayRelease>,
    device: Option<Arc<AsyncDevice>>,
    original_link: Option<OwnedLinkName>,
    link_registration_sender: Option<mpsc::Sender<OwnedClientLinkRegistration>>,
    link_registration: Option<LinkRegistrationWait>,
    routes: Option<ClientRouteLease>,
    addresses: [AddressAttempt; 2],
    network_closed: bool,
    terminal_written: bool,
    offer_permitted: bool,
    packet_permission: watch::Sender<bool>,
    packet_start_issued: bool,
    packet_enable_attempted: bool,
    packet_enable_result: Option<Result<(), String>>,
    suspended: watch::Sender<Option<u64>>,
    suspension_revision: u64,
}

impl ClientReservation {
    pub fn offer(&self) -> &AllocatedClientPolicy {
        &self.offer
    }
    pub async fn permit_policy_offer(&mut self) -> Result<PolicyOfferPermit, String> {
        if !self.reserved {
            return Err("Failed reservation is retained for cleanup only".into());
        }
        if self.bind.is_some() || self.bind_joined {
            return Err("Policy offer must precede the original bind".into());
        }
        let state = self
            .state
            .as_ref()
            .ok_or("Allocation ownership was transferred")?;
        let mut state = state.lock().await;
        if state.offer_permitted {
            return Err(
                "Original policy offer was already authorized; reconcile its writer".into(),
            );
        }
        state
            .attachment
            .validate_current()
            .map_err(|e| e.to_string())?;
        let intent = json!({"format":ALLOCATION_FORMAT,"offer":state.offer,"phase":"policy-offer-dispatch-intent"});
        state.journal.record("policy-offer-intent.json", &intent)?;
        state.offer_permitted = true;
        Ok(PolicyOfferPermit {
            offer: state.offer.clone(),
        })
    }
    pub fn start_bind_ready(
        &mut self,
        evidence: AuthenticatedUnderlayEvidence,
        registration: mpsc::Sender<OwnedClientLinkRegistration>,
    ) -> Result<(), String> {
        if !self.reserved {
            return Err("Failed reservation is retained for cleanup only".into());
        }
        if self.bind.is_some() || self.bind_joined {
            return Err("Original bind is already active or joined".into());
        }
        let state = Arc::clone(
            self.state
                .as_ref()
                .ok_or("Allocation ownership was already transferred")?,
        );
        self.bind = Some(tokio::spawn(async move {
            let mut state = state.lock().await;
            if state.link_registration_sender.is_some() {
                return Err("Original registration sender is already retained".into());
            }
            state.link_registration_sender = Some(registration);
            state.accept_evidence(evidence)?;
            state.bind_ready().await
        }));
        Ok(())
    }
    pub async fn wait_bind(&mut self) -> Result<(), String> {
        let Some(task) = self.bind.as_mut() else {
            return Err("No original bind task is pending".into());
        };
        let result = task.await;
        self.bind.take();
        let result = result.map_err(|e| {
            format!("Bind worker failed; retained allocation requires cleanup: {e}")
        })?;
        self.bind_joined = result.is_ok();
        result
    }
    /// Retry retains the original sealed Ready evidence and every partially created resource.
    pub fn retry_bind(&mut self) -> Result<(), String> {
        if !self.reserved {
            return Err("Failed reservation is retained for cleanup only".into());
        }
        if self.bind.is_some() || self.bind_joined {
            return Err("Bind is already active or complete".into());
        }
        let state = Arc::clone(
            self.state
                .as_ref()
                .ok_or("Allocation ownership was transferred")?,
        );
        self.bind = Some(tokio::spawn(async move {
            state.lock().await.bind_ready().await
        }));
        Ok(())
    }
    pub fn take_network_allocation(&mut self) -> Result<ClientNetworkAllocation, String> {
        if self.bind.is_some() || !self.bind_joined {
            return Err("Wait for the original successful bind before transfer".into());
        }
        Ok(ClientNetworkAllocation {
            offer: self.offer.clone(),
            state: self.state.take().ok_or("Allocation was transferred")?,
            cleanup: None,
            closure: None,
            activation_start: None,
            release_task: None,
            closing: Arc::new(AtomicBool::new(false)),
            activation_error: None,
        })
    }
    /// Cancellation/failed preparation still transfers to the same cleanup owner; it never
    /// invents a successful network bind. This is also used by ReservationFailure.owner.
    pub fn take_cleanup_owner(&mut self) -> Result<ClientNetworkAllocation, String> {
        if self.bind.is_some() {
            return Err("Await the original bind before cleanup transfer".into());
        }
        Ok(ClientNetworkAllocation {
            offer: self.offer.clone(),
            state: self.state.take().ok_or("Allocation was transferred")?,
            cleanup: None,
            closure: None,
            activation_start: None,
            release_task: None,
            closing: Arc::new(AtomicBool::new(false)),
            activation_error: None,
        })
    }
}

impl ClientNetworkAllocation {
    pub fn offer(&self) -> &AllocatedClientPolicy {
        &self.offer
    }
    pub async fn prepare_packet_start(&mut self) -> Result<PreparedClientPolicy, String> {
        if self.closing.load(Ordering::Acquire) {
            return Err("Network cleanup was requested".into());
        }
        let mut state = self.state.lock().await;
        state.current_ready()?;
        if state.packet_start_issued || state.network_closed {
            return Err("Original packet preparation was already issued or closed".into());
        }
        state.check_owned_link(true)?;
        let routes = state
            .routes
            .as_ref()
            .ok_or("Original route owner is unavailable")?;
        if routes.operation_in_flight()
            || !routes.last.as_ref().is_some_and(|receipt| {
                receipt.phase == PolicyPhase::PreparedTunDown && receipt.errors.is_empty()
            })
        {
            return Err("Join the original successful down-link route preparation first".into());
        }
        let token = PreparedClientPolicy {
            offer: state.offer.clone(),
            configuration: state.configuration.clone(),
            device: Arc::clone(state.device.as_ref().ok_or("Original packet TUN missing")?),
            link: state
                .original_link
                .as_ref()
                .ok_or("Original link identity missing")?
                .clone(),
            evidence: Arc::clone(
                state
                    .evidence
                    .as_ref()
                    .ok_or("Original runtime evidence missing")?,
            ),
            deadline: state.deadline,
            permission: state.packet_permission.subscribe(),
            allocation: Arc::clone(&self.state),
        };
        state.packet_start_issued = true;
        state.packet_permission.send_replace(true);
        Ok(token)
    }
    pub async fn start_route_preparation(&mut self) -> Result<(), String> {
        if self.closing.load(Ordering::Acquire) {
            return Err("Cleanup was requested".into());
        }
        let mut state = self.state.lock().await;
        state.suspended.send_replace(None);
        state
            .routes
            .as_mut()
            .ok_or("Route owner is unavailable")?
            .start_install()
    }
    pub async fn wait_route_operation(&mut self) -> Result<PolicyReceipt, String> {
        let mut state = self.state.lock().await;
        let receipt = state
            .routes
            .as_mut()
            .ok_or("Route owner is unavailable")?
            .wait_operation()
            .await?;
        let suspended = receipt.original_operation == RequestedOperation::TransportLost
            && receipt.phase == PolicyPhase::SuspendedFailClosed
            && receipt.errors.is_empty()
            && !self.closing.load(Ordering::Acquire);
        if suspended {
            let existing = *state.suspended.borrow();
            if existing.is_none() {
                state.suspension_revision = state
                    .suspension_revision
                    .checked_add(1)
                    .ok_or("Suspension receipt revision exhausted")?;
                state
                    .suspended
                    .send_replace(Some(state.suspension_revision));
            }
        } else {
            state.suspended.send_replace(None);
        }
        Ok(receipt)
    }
    pub async fn suspended_policy(&mut self) -> Result<SuspendedClientPolicy, String> {
        if self.closing.load(Ordering::Acquire) {
            return Err("Cleanup superseded suspension".into());
        }
        let state = self.state.lock().await;
        let routes = state
            .routes
            .as_ref()
            .ok_or("Original route owner is unavailable")?;
        let revision = (*state.suspended.borrow()).ok_or("No current joined suspension receipt")?;
        if routes.operation_in_flight()
            || !routes.last.as_ref().is_some_and(|receipt| {
                receipt.original_operation == RequestedOperation::TransportLost
                    && receipt.phase == PolicyPhase::SuspendedFailClosed
                    && receipt.errors.is_empty()
            })
        {
            return Err(
                "Join the original allocation's successful transport-loss readback first".into(),
            );
        }
        Ok(SuspendedClientPolicy {
            offer: state.offer.clone(),
            current: state.suspended.subscribe(),
            revision,
            closing: Arc::clone(&self.closing),
        })
    }
    pub fn start_packet_activation(
        &mut self,
        proof: VerifiedPacketReadiness,
    ) -> Result<(), RetainedStartFailure<VerifiedPacketReadiness>> {
        if self.activation_start.is_some() || self.closing.load(Ordering::Acquire) {
            return Err(RetainedStartFailure {
                reason: "Activation start is already owned or cleanup was requested".into(),
                value: Box::new(proof),
            });
        }
        let state = Arc::clone(&self.state);
        let closing = Arc::clone(&self.closing);
        // This retained task owns the one-use proof before its first await. Cancelling its
        // waiter cannot lose that proof while the original allocation mutex is contended.
        self.activation_start = Some(tokio::spawn(async move {
            let mut state = state.lock().await;
            if closing.load(Ordering::Acquire) {
                return Err("Cleanup superseded packet activation".into());
            }
            state.suspended.send_replace(None);
            state.current_ready()?;
            state
                .routes
                .as_mut()
                .ok_or("Route owner is unavailable")?
                .start_activate(proof)
        }));
        Ok(())
    }
    pub async fn wait_packet_activation_start(&mut self) -> Result<(), String> {
        let Some(task) = self.activation_start.as_mut() else {
            return Err("No original activation start is pending".into());
        };
        let result = task.await;
        self.activation_start.take();
        let result = result
            .map_err(|e| format!("Packet activation start worker failed: {e}"))
            .and_then(|result| result);
        if let Err(error) = &result {
            self.activation_error = Some(error.clone());
        }
        result
    }
    pub fn activation_start_error(&self) -> Option<&str> {
        self.activation_error.as_deref()
    }
    pub async fn transport_lost(&mut self) -> Result<(), String> {
        let mut state = self.state.lock().await;
        state.packet_permission.send_replace(false);
        state.suspended.send_replace(None);
        state
            .routes
            .as_mut()
            .ok_or("Route owner is unavailable")?
            .start_transport_lost()
    }
    pub fn start_close_network(&mut self) -> Result<(), String> {
        if self.cleanup.is_some() {
            return Err("Await the retained cleanup first".into());
        }
        self.closing.store(true, Ordering::Release);
        let state = Arc::clone(&self.state);
        self.cleanup = Some(tokio::spawn(async move {
            state.lock().await.close_network().await
        }));
        Ok(())
    }
    pub async fn wait_network_close(&mut self) -> Result<&NetworkClosure, String> {
        // A failed/superseded activation is preserved separately. It must not prevent joining
        // the already-started ordinary cleanup or turn that cleanup into an activation pass.
        if self.activation_start.is_some() {
            let _ = self.wait_packet_activation_start().await;
        }
        let Some(task) = self.cleanup.as_mut() else {
            return self
                .closure
                .as_ref()
                .ok_or_else(|| "No original network cleanup is active".into());
        };
        let result = task.await;
        self.cleanup.take();
        result.map_err(|e| {
            format!("Network cleanup worker failed; original owner retained: {e}")
        })??;
        self.closure = Some(NetworkClosure {
            offer: self.offer.clone(),
        });
        self.closure
            .as_ref()
            .ok_or_else(|| "Missing joined cleanup receipt".into())
    }
    pub fn start_release_after_underlay(
        &mut self,
        release: AuthenticatedUnderlayRelease,
    ) -> Result<(), RetainedStartFailure<AuthenticatedUnderlayRelease>> {
        if self.release_task.is_some() || self.cleanup.is_some() || self.closure.is_none() {
            return Err(RetainedStartFailure {
                reason: "Actual joined network closure and an idle release owner are required"
                    .into(),
                value: Box::new(release),
            });
        }
        let state = Arc::clone(&self.state);
        self.release_task = Some(tokio::spawn(async move {
            let mut state = state.lock().await;
            release.validate_current().map_err(|e| e.to_string())?;
            if release.binding() != &state.offer.binding
                || release.allocation_id() != state.offer.allocation_id
                || release.policy() != &state.offer.policy
            {
                return Err("Underlay release does not belong to this retained allocation".into());
            }
            if state.underlay_release.is_none() {
                state.underlay_release = Some(release);
            }
            state.finish_release()
        }));
        Ok(())
    }
    pub fn start_retry_release(&mut self) -> Result<(), String> {
        if self.release_task.is_some() || self.cleanup.is_some() || self.closure.is_none() {
            return Err(
                "Actual joined network closure and an idle release owner are required".into(),
            );
        }
        let state = Arc::clone(&self.state);
        self.release_task = Some(tokio::spawn(
            async move { state.lock().await.finish_release() },
        ));
        Ok(())
    }
    pub async fn wait_allocation_release(&mut self) -> Result<ReleasedClientAllocation, String> {
        let Some(task) = self.release_task.as_mut() else {
            return Err("No original allocation release is pending".into());
        };
        let result = task.await;
        self.release_task.take();
        result.map_err(|e| format!("Allocation release worker failed: {e}"))?
    }
    /// Only the original live owner can prove no PolicyOffer permit was issued. A recovered
    /// journal or absent process cannot use this path to infer that marking never happened.
    pub async fn release_never_offered(&mut self) -> Result<ReleasedClientAllocation, String> {
        if self.cleanup.is_some() || self.closure.is_none() {
            return Err("Join original network cleanup first".into());
        }
        let mut state = self.state.lock().await;
        if state.offer_permitted
            || state.evidence.is_some()
            || state.underlay_release.is_some()
            || !state.network_closed
            || state.routes.is_some()
            || state.device.is_some()
        {
            return Err(
                "Original policy may have been offered; actual underlay release is required".into(),
            );
        }
        let terminal = json!({"format":ALLOCATION_FORMAT,"offer":state.offer,"phase":"closed",
            "network_closed":true,"underlay_released":true,"underlay_never_offered":true});
        state.journal.record("closed.json", &terminal)?;
        state.terminal_written = true;
        state.allocator.take();
        Ok(ReleasedClientAllocation {
            offer: state.offer.clone(),
        })
    }
}

impl AllocationState {
    fn finish_release(&mut self) -> Result<ReleasedClientAllocation, String> {
        let release = self
            .underlay_release
            .as_ref()
            .ok_or("Actual original underlay release is unavailable")?;
        release.validate_current().map_err(|e| e.to_string())?;
        let state = self;
        if !state.network_closed || state.device.is_some() || state.routes.is_some() {
            return Err("Original network ownership is not closed".into());
        }
        if state.terminal_written && state.allocator.is_none() {
            return Ok(ReleasedClientAllocation {
                offer: state.offer.clone(),
            });
        }
        let terminal = json!({"format":ALLOCATION_FORMAT,"offer":state.offer,"phase":"closed",
            "network_closed":true,"underlay_released":true});
        state.journal.record("closed.json", &terminal)?;
        state.terminal_written = true;
        state.allocator.take();
        Ok(ReleasedClientAllocation {
            offer: state.offer.clone(),
        })
    }
}

async fn reserve(
    attachment: Arc<AuthenticatedAttachment>,
    configuration: ClientConfiguration,
) -> Result<ClientReservation, ReservationFailure> {
    // This constructor is confined to the pre-allocation portion below. A failed read-only probe
    // has joined its exact child before returning; directory creation is the terminal boundary.
    let unallocated = |reason: String| ReservationFailure {
        reason,
        owner: None,
        never_allocated: Some(Box::new(NeverAllocated {
            binding: attachment.binding().clone(),
        })),
    };
    let initial = || -> Result<(InstalledConfiguration, File, File), String> {
        attachment.validate_current().map_err(|e| e.to_string())?;
        if attachment.invoking_uid() == 0 || !attachment.binding().is_valid() {
            return Err("Invalid authenticated attachment".into());
        }
        configuration.validate().map_err(|e| e.to_string())?;
        let consent_matches = matches!(
            (attachment.access(), configuration.access),
            (
                ClientAccess::InternetOnly,
                centeral_sdk::vpn::ExitDestinationPolicy::InternetOnly
            ) | (
                ClientAccess::InternetAndPrivateNetworks,
                centeral_sdk::vpn::ExitDestinationPolicy::InternetAndPrivateNetworks
            )
        );
        if !consent_matches {
            return Err(
                "Negotiated access differs from the helper's explicit ordinary consent".into(),
            );
        }
        if configuration.digest().map_err(|e| e.to_string())? != attachment.binding().config_digest
        {
            return Err(
                "Negotiated configuration differs from the original Provider binding".into(),
            );
        }
        if rustix::process::geteuid().as_raw() != 0 || rustix::process::getuid().as_raw() != 0 {
            return Err("Use the normally authorized installed helper".into());
        }
        let config = read_configuration()?;
        check_expiry(&configuration, config.max_lease_seconds)?;
        if !std::fs::metadata("/dev/net/tun")
            .map_err(|e| e.to_string())?
            .file_type()
            .is_char_device()
        {
            return Err("Installed TUN device prerequisite is unavailable".into());
        }
        let (allocator, clients) = open_common_allocator()?;
        ensure_no_pending_client_allocations()?;
        ensure_no_unclosed_exit_record()?;
        Ok((config, allocator, clients))
    };
    let (config, allocator, clients) = initial().map_err(unallocated)?;
    let (progress, _) = watch::channel("Reserving client allocation".to_owned());
    let (packet_permission, _) = watch::channel(false);
    let (suspended, _) = watch::channel(None);
    let observed = observe_policy(&progress).await.map_err(unallocated)?;
    ensure_ordinary_underlay_rules(&observed).map_err(unallocated)?;
    ensure_address_unoccupied(&configuration.network, &observed, &progress)
        .await
        .map_err(unallocated)?;
    attachment
        .validate_current()
        .map_err(|e| unallocated(e.to_string()))?;
    check_expiry(&configuration, config.max_lease_seconds).map_err(unallocated)?;
    let policy = select_policy(&observed).map_err(unallocated)?;
    let mut allocation_id = [0u8; 16];
    getrandom::fill(&mut allocation_id).map_err(|e| unallocated(e.to_string()))?;
    let name = hex_bytes(&allocation_id);
    let offer = AllocatedClientPolicy {
        allocation_id,
        binding: attachment.binding().clone(),
        policy,
        expires_at_unix_seconds: configuration.expires_at_unix_seconds,
    };
    // The root-owned clients directory is already durable. Creating a new random directory
    // produces no network resource; retain the original root lock on any subsequent failure.
    let path = Path::new(CLIENTS).join(&name);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|e| ReservationFailure {
            reason: e.to_string(),
            owner: None,
            never_allocated: None,
        })?;
    let mut journal = RootJournal::new(path, clients);
    let journal_init = journal.open();
    let remaining = configuration
        .expires_at_unix_seconds
        .saturating_sub(unix_now().unwrap_or(configuration.expires_at_unix_seconds));
    let mut state = AllocationState {
        attachment,
        configuration,
        offer: offer.clone(),
        deadline: tokio::time::Instant::now() + Duration::from_secs(remaining),
        allocator: Some(allocator),
        journal,
        progress,
        evidence: None,
        underlay_release: None,
        device: None,
        original_link: None,
        link_registration_sender: None,
        link_registration: None,
        routes: None,
        addresses: [AddressAttempt::default(), AddressAttempt::default()],
        network_closed: false,
        terminal_written: false,
        offer_permitted: false,
        packet_permission,
        packet_start_issued: false,
        packet_enable_attempted: false,
        packet_enable_result: None,
        suspended,
        suspension_revision: 0,
    };
    let initialized = journal_init
        .and_then(|()| reservation_record(&state))
        .and_then(|record| state.journal.record("reserved.json", &record));
    let reserved = initialized.is_ok();
    let reservation = ClientReservation {
        offer: Box::new(offer),
        state: Some(Arc::new(Mutex::new(state))),
        bind: None,
        bind_joined: false,
        reserved,
    };
    match initialized {
        Ok(()) => Ok(reservation),
        Err(reason) => Err(ReservationFailure {
            reason,
            owner: Some(reservation),
            never_allocated: None,
        }),
    }
}

fn reservation_record(state: &AllocationState) -> Result<Value, String> {
    let result = || -> Result<Value, String> {
        let namespace = std::fs::metadata("/proc/self/ns/net").map_err(|e| e.to_string())?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|e| e.to_string())?;
        let stat = std::fs::read_to_string("/proc/self/stat").map_err(|e| e.to_string())?;
        let end = stat.rfind(')').ok_or("Invalid own process identity")?;
        let birth = stat[end + 1..]
            .split_whitespace()
            .nth(19)
            .ok_or("Missing own process birth")?
            .parse::<u64>()
            .map_err(|e| e.to_string())?;
        Ok(
            json!({"format":ALLOCATION_FORMAT,"offer":state.offer,"configuration":state.configuration,
            "invoking_uid":state.attachment.invoking_uid(),"provider_pid":state.attachment.provider_pid(),
            "owner_pid":std::process::id(),"owner_birth":birth,"owner_boot":boot.trim(),
            "namespace_device":namespace.dev(),"namespace_inode":namespace.ino(),"phase":"reserved"}),
        )
    };
    result()
}

impl AllocationState {
    fn current_ready(&self) -> Result<(), String> {
        if tokio::time::Instant::now() >= self.deadline
            || unix_now()? >= self.configuration.expires_at_unix_seconds
        {
            return Err("Original client allocation expired".into());
        }
        self.attachment
            .validate_current()
            .map_err(|e| e.to_string())?;
        self.evidence
            .as_ref()
            .ok_or("Actual Provider Ready evidence is unavailable")?
            .validate_current()
            .map_err(|e| e.to_string())
    }
    fn accept_evidence(&mut self, evidence: AuthenticatedUnderlayEvidence) -> Result<(), String> {
        if !self.offer_permitted {
            return Err(
                "Runtime evidence arrived before this allocation's original policy offer permit"
                    .into(),
            );
        }
        if self.evidence.is_some() {
            return Err("Retain and retry the original Ready evidence".into());
        }
        evidence.validate_current().map_err(|e| e.to_string())?;
        if evidence.binding() != &self.offer.binding
            || evidence.allocation_id() != self.offer.allocation_id
            || evidence.policy() != &self.offer.policy
            || evidence.invoking_uid() != self.attachment.invoking_uid()
            || evidence.coverage_revision() == 0
        {
            return Err("Runtime Ready is not bound to this exact root allocation".into());
        }
        self.evidence = Some(Arc::new(evidence));
        Ok(())
    }
    async fn bind_ready(&mut self) -> Result<(), String> {
        self.current_ready()?;
        if self.routes.is_some() {
            let link = self
                .original_link
                .as_ref()
                .ok_or("Original TUN identity unavailable")?;
            return self.journal.record("route-owner-bound.json",&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"ifindex":link.index,"ifname":link.name}));
        }
        let observed = observe_policy(&self.progress).await?;
        ensure_ordinary_underlay_rules(&observed)?;
        ensure_policy_free(&observed, self.offer.policy)?;
        self.current_ready()?;
        if self.device.is_none() {
            ensure_address_unoccupied(&self.configuration.network, &observed, &self.progress)
                .await?;
            self.journal.record("tun-create-intent.json",&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"configuration":self.configuration}))?;
            self.current_ready()?;
            let device = DeviceBuilder::new()
                .mtu(self.configuration.network.mtu)
                .packet_information(false)
                .enable(false)
                .build_async()
                .map_err(|e| format!("Owned nonpersistent TUN creation failed: {e}"))?;
            self.device = Some(Arc::new(device));
        }
        if self.original_link.is_none() {
            let device = self.device.as_ref().ok_or("Original TUN missing")?;
            let link = OwnedLinkName {
                index: device.if_index().map_err(|e| e.to_string())?,
                name: device.name().map_err(|e| e.to_string())?,
            };
            if !link.valid() {
                return Err("Kernel-created TUN identity is invalid".into());
            }
            self.original_link = Some(link);
        }
        let link = self
            .original_link
            .as_ref()
            .ok_or("Original TUN identity unavailable")?
            .clone();
        self.journal.record("tun-created.json",&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"ifindex":link.index,"ifname":link.name}))?;
        self.check_owned_link(true)?;
        // Provider DNS discovery must know this exact owned link before any per-link DNS snapshot
        // or mutation. The original bind task keeps the TUN while its cancellable waiter is polled.
        self.register_owned_link(&link).await?;
        for (index, address) in client_addresses(&self.configuration.network)
            .into_iter()
            .enumerate()
        {
            let (intent_name, result_name) = if address.is_ipv4() {
                ("address-intent.json", "address-result.json")
            } else {
                ("address6-intent.json", "address6-result.json")
            };
            if let Some(result) = self.addresses[index].result.as_ref() {
                self.journal.record(
                    result_name,
                    &json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"child":result}),
                )?;
            }
            let observed = owned_address_present(
                &link,
                self.configuration.network.mtu,
                address,
                &self.progress,
            )
            .await?;
            if self.addresses[index].needs_dispatch(observed)? {
                let argv = address_arguments(&link, address);
                self.journal.record(intent_name,&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"ifindex":link.index,"argv":argv}))?;
                self.current_ready()?;
                self.check_owned_link(true)?;
                self.addresses[index].attempted = true;
                let result = run_ip(&argv, &self.progress).await;
                self.addresses[index].result = Some(result);
                self.journal.record(result_name,&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"child":self.addresses[index].result}))?;
                let observed = owned_address_present(
                    &link,
                    self.configuration.network.mtu,
                    address,
                    &self.progress,
                )
                .await?;
                self.addresses[index].needs_dispatch(observed)?;
            }
        }
        self.current_ready()?;
        self.check_owned_link(true)?;
        let plan = ClientRoutePlan::new(
            &self.configuration.network,
            policy_identity(self.offer.policy),
            link.index,
        )?;
        let evidence = Arc::clone(
            self.evidence
                .as_ref()
                .ok_or("Original runtime evidence unavailable")?,
        );
        let authority = VerifiedClientAuthority {
            allocator_lock: self
                .allocator
                .as_ref()
                .ok_or("Allocator ownership missing")?
                .try_clone()
                .map_err(|e| e.to_string())?,
            journal_directory: self
                .journal
                .directory
                .as_ref()
                .ok_or("Original journal directory unavailable")?
                .try_clone()
                .map_err(|e| e.to_string())?,
            allocated: plan.policy,
            lease_id: hex_bytes(&self.offer.allocation_id),
            binding_digest: self.offer.binding.config_digest.clone(),
            epoch: self.offer.binding.underlay_epoch,
            underlay: evidence,
            expires_at_unix_seconds: self.configuration.expires_at_unix_seconds,
            deadline: self.deadline,
            device: Arc::clone(self.device.as_ref().ok_or("Original TUN unavailable")?),
        };
        let dns_policy = match self.configuration.dns_policy {
            ClientDnsPolicy::ExitOnly => DnsPolicy::ExitOnly,
            ClientDnsPolicy::PreserveSplitDomains => DnsPolicy::PreserveSplitDomains,
        };
        match ClientRouteLease::from_verified_authority(authority, plan, dns_policy) {
            Ok(routes) => self.routes = Some(routes),
            Err(failure) => {
                let reason = failure.reason.clone();
                // The same Arc-backed sealed evidence remains retained in this allocation.
                drop(failure.into_authority());
                return Err(reason);
            }
        }
        self.journal.record("route-owner-bound.json",&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"ifindex":link.index,"ifname":link.name}))?;
        Ok(())
    }
    async fn register_owned_link(&mut self, link: &OwnedLinkName) -> Result<(), String> {
        self.current_ready()?;
        self.check_owned_link(true)?;
        let owned = OwnedClientLink {
            binding: self.offer.binding.clone(),
            policy: self.offer.policy,
            ifindex: link.index,
            name: link.name.clone(),
        };
        if self
            .link_registration
            .as_ref()
            .is_some_and(|saved| saved.owned != owned)
        {
            return Err("Original owned-link registration identity changed".into());
        }
        if self.link_registration.is_none() {
            self.journal.record(
                "owned-link-registration-intent.json",
                &json!({"format":ALLOCATION_FORMAT,"owned":owned}),
            )?;
            let (completion, response) = oneshot::channel();
            let request = OwnedClientLinkRegistration {
                owned: owned.clone(),
                completion: Some(completion),
                _device: Arc::clone(self.device.as_ref().ok_or("Original TUN unavailable")?),
            };
            // A failed try_send has not handed out this request. A successful send is never replayed.
            self.link_registration_sender
                .as_ref()
                .ok_or("Original registration sender unavailable")?
                .try_send(request)
                .map_err(|_| "Original owned-link registration queue unavailable".to_owned())?;
            self.link_registration = Some(LinkRegistrationWait {
                owned: owned.clone(),
                response: Some(response),
                result: None,
                deadline: (tokio::time::Instant::now() + Duration::from_secs(30))
                    .min(self.deadline),
            });
        }
        let mut runtime = self
            .evidence
            .as_ref()
            .ok_or("Original Ready evidence unavailable")?
            .runtime_watch();
        loop {
            self.current_ready()?;
            if let Some(result) = self
                .link_registration
                .as_ref()
                .and_then(|saved| saved.result.clone())
            {
                let observed = result?;
                if observed != owned {
                    return Err("Original owned-link registration acknowledgment changed".into());
                }
                self.check_owned_link(true)?;
                self.journal.record(
                    "owned-link-registration-accepted.json",
                    &json!({"format":ALLOCATION_FORMAT,"owned":observed}),
                )?;
                return Ok(());
            }
            let answer = {
                let saved = self
                    .link_registration
                    .as_mut()
                    .ok_or("Original registration waiter missing")?;
                let response = saved
                    .response
                    .as_mut()
                    .ok_or("Original registration response missing")?;
                tokio::select! {
                    biased;
                    _=runtime.changed()=>None,
                    result=response=>Some(result.unwrap_or_else(|_|Err("Original registration responder closed without acknowledgment".into()))),
                    _=tokio::time::sleep_until(saved.deadline)=>return Err("Owned-link registration remains unresolved at its deadline".into()),
                }
            };
            if let Some(answer) = answer {
                let saved = self
                    .link_registration
                    .as_mut()
                    .ok_or("Original registration waiter missing")?;
                saved.response.take();
                saved.result = Some(answer);
            }
        }
    }
    fn check_owned_link(&self, require_down: bool) -> Result<(), String> {
        let device = self.device.as_ref().ok_or("Original TUN is not retained")?;
        let link = self
            .original_link
            .as_ref()
            .ok_or("Original TUN identity is unavailable")?;
        if device.if_index().map_err(|e| e.to_string())? != link.index
            || device.name().map_err(|e| e.to_string())? != link.name
        {
            return Err("Original TUN identity changed".into());
        }
        if require_down {
            let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", link.name))
                .map_err(|e| e.to_string())?;
            if u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
                .map_err(|e| e.to_string())?
                & 1
                != 0
            {
                return Err("Keep the original TUN down during allocation setup".into());
            }
        }
        Ok(())
    }
    async fn close_network(&mut self) -> Result<(), String> {
        self.packet_permission.send_replace(false);
        self.suspended.send_replace(None);
        if self.network_closed {
            return Ok(());
        }
        if let Some(routes) = self.routes.as_mut() {
            if routes.operation_in_flight() {
                let _ = routes.wait_operation().await?;
            }
            routes.start_disable()?;
            let receipt = routes.wait_operation().await?;
            if !receipt.underlay_release_allowed {
                return Err(format!(
                    "Original client policy cleanup remains incomplete: {:?}",
                    receipt.errors
                ));
            }
        }
        // Original route/DNS owner is now joined and explicitly disabled. Removing it releases
        // only its own Arc references, never the original runtime's socket-mark owner.
        self.routes.take();
        if let Some(device) = self.device.as_ref() {
            if Arc::strong_count(device) != 1 {
                return Err(
                    "Join original packet workers and release their TUN handles before close"
                        .into(),
                );
            }
            self.check_owned_link(false)?;
            self.journal.record("tun-close-intent.json",&json!({"format":ALLOCATION_FORMAT,"offer":self.offer,
                "ifindex":self.original_link.as_ref().map(|link|link.index),"ifname":self.original_link.as_ref().map(|link|&link.name)}))?;
            self.device.take();
        }
        if let Some(link) = self.original_link.as_ref() {
            confirm_original_link_routes_gone(link, &["-4", "-6"], &self.progress).await?;
        }
        let policy = observe_policy(&self.progress).await?;
        ensure_policy_free(&policy, self.offer.policy)?;
        let record = json!({"format":ALLOCATION_FORMAT,"offer":self.offer,"phase":"network-closed",
            "network_closed":true,"underlay_released":false});
        self.journal.record("network-closed.json", &record)?;
        self.network_closed = true;
        Ok(())
    }
}

struct RootJournal {
    path: PathBuf,
    parent: File,
    directory: Option<File>,
    files: BTreeMap<String, (u64, u64)>,
    pending: Option<(String, Value)>,
}
impl RootJournal {
    fn new(path: PathBuf, parent: File) -> Self {
        Self {
            path,
            parent,
            directory: None,
            files: BTreeMap::new(),
            pending: None,
        }
    }
    fn open(&mut self) -> Result<(), String> {
        trusted(&self.path, true, Some(0o700))?;
        self.parent.sync_all().map_err(|e| e.to_string())?;
        self.directory = Some(File::from(
            fs::open(
                &self.path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|e| e.to_string())?,
        ));
        Ok(())
    }
    fn record(&mut self, name: &str, value: &Value) -> Result<(), String> {
        self.flush_pending()?;
        self.pending = Some((name.to_owned(), value.clone()));
        self.flush_pending()
    }
    fn flush_pending(&mut self) -> Result<(), String> {
        let Some((name, value)) = self.pending.clone() else {
            return Ok(());
        };
        self.write_exact(&name, &value)?;
        self.pending.take();
        Ok(())
    }
    fn write_exact(&mut self, name: &str, value: &Value) -> Result<(), String> {
        if self.directory.is_none() {
            self.open()?;
        }
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err("Invalid fixed journal record name".into());
        }
        let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err("Allocation record exceeds its bound".into());
        }
        let directory = self.directory.as_ref().ok_or("Journal directory missing")?;
        let fd = match fs::openat(
            directory,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::EXIST) => {
                if !self.files.contains_key(name) {
                    return Err(
                        "Preexisting journal record is not owned by this live allocation".into(),
                    );
                }
                fs::openat(
                    directory,
                    name,
                    OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| e.to_string())?
            }
            Err(error) => return Err(error.to_string()),
        };
        let mut file = File::from(fd);
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file()
            || metadata.uid() != 0
            || metadata.nlink() != 1
            || metadata.mode() & 0o777 != 0o600
            || metadata.len() > MAX_RECORD
        {
            return Err("Allocation record is not the original private regular file".into());
        }
        let identity = (metadata.dev(), metadata.ino());
        if self
            .files
            .get(name)
            .is_some_and(|original| *original != identity)
        {
            return Err("Allocation journal file generation changed".into());
        }
        self.files.insert(name.to_owned(), identity);
        let mut saved = Vec::new();
        Read::by_ref(&mut file)
            .take(MAX_RECORD + 1)
            .read_to_end(&mut saved)
            .map_err(|e| e.to_string())?;
        if !bytes.starts_with(&saved) {
            return Err("Original journal record has unexpected bytes; do not overwrite".into());
        }
        file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        file.write_all(&bytes[saved.len()..])
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        directory.sync_all().map_err(|e| e.to_string())
    }
}

struct PolicyObservation {
    rules4: Vec<Value>,
    rules6: Vec<Value>,
    routes4: Vec<Value>,
    routes6: Vec<Value>,
}
async fn observe_policy(progress: &watch::Sender<String>) -> Result<PolicyObservation, String> {
    let mut rows = Vec::new();
    for family in ["-4", "-6"] {
        rows.push(
            read_json(
                &[
                    "-j".into(),
                    "-N".into(),
                    family.into(),
                    "rule".into(),
                    "show".into(),
                ],
                progress,
            )
            .await?,
        );
        rows.push(
            read_json(
                &[
                    "-j".into(),
                    "-N".into(),
                    family.into(),
                    "route".into(),
                    "show".into(),
                    "table".into(),
                    "all".into(),
                ],
                progress,
            )
            .await?,
        );
    }
    let mut rows = rows.into_iter();
    Ok(PolicyObservation {
        rules4: rows.next().ok_or("Missing IPv4 rules")?,
        routes4: rows.next().ok_or("Missing IPv4 routes")?,
        rules6: rows.next().ok_or("Missing IPv6 rules")?,
        routes6: rows.next().ok_or("Missing IPv6 routes")?,
    })
}
fn select_policy(observed: &PolicyObservation) -> Result<AllocatedPolicy, String> {
    for index in 0..POLICY_SLOTS {
        let policy = AllocatedPolicy {
            transport_mark: 0xce000000 + index,
            route_table: 50000 + index,
            rule_priority: 10000 + index,
        };
        if ensure_policy_free(observed, policy).is_ok() {
            return Ok(policy);
        }
    }
    Err("No unused root-owned client policy slot is available".into())
}
fn ensure_ordinary_underlay_rules(observed: &PolicyObservation) -> Result<(), String> {
    for (family, rows) in [("IPv4", &observed.rules4), ("IPv6", &observed.rules6)] {
        let mut local = false;
        let mut main = false;
        for row in rows {
            if standard_rule(row, 0, 255) {
                local = true;
            } else if standard_rule(row, 32766, 254) {
                main = true;
            } else if !standard_rule(row, 32767, 253) {
                return Err(format!(
                    "Existing {family} policy rule needs explicit underlay integration before any socket mark is offered: {row}"
                ));
            }
        }
        if !local || !main {
            return Err(format!(
                "Ordinary {family} local/main policy is not established"
            ));
        }
    }
    Ok(())
}
fn ensure_policy_free(observed: &PolicyObservation, policy: AllocatedPolicy) -> Result<(), String> {
    for row in observed.rules4.iter().chain(&observed.rules6) {
        let priority = integer(row.get("priority")).ok_or("Unrecognized routing-rule priority")?;
        let table = integer(row.get("table"));
        if priority == policy.rule_priority || table == Some(policy.route_table) {
            return Err("Allocated priority/table is already referenced by a rule".into());
        }
        if let Some(mark) = row.get("fwmark") {
            let mark = parse_mark(mark).ok_or("Unrecognized existing mark selector")?;
            let mask = match row.get("fwmask") {
                None => u32::MAX,
                Some(value) => parse_mark(value).ok_or("Unrecognized existing mark mask")?,
            };
            if policy.transport_mark & mask == mark & mask {
                return Err("Allocated socket mark overlaps an existing policy selector".into());
            }
        }
    }
    for row in observed.routes4.iter().chain(&observed.routes6) {
        let table = match row.get("table") {
            None => 254,
            Some(value) => integer(Some(value)).ok_or("Unrecognized route table")?,
        };
        if table == policy.route_table {
            return Err("Allocated route table is not empty".into());
        }
    }
    Ok(())
}
fn parse_mark(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| {
            value.as_str().and_then(|s| {
                if let Some(hex) = s.strip_prefix("0x") {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    s.parse().ok()
                }
            })
        })
}
fn policy_identity(policy: AllocatedPolicy) -> AllocatedPolicyIdentity {
    AllocatedPolicyIdentity {
        table: policy.route_table,
        rule_priority: policy.rule_priority,
        transport_mark: policy.transport_mark,
    }
}
fn client_addresses(network: &centeral_sdk::vpn::ExitNetwork) -> Vec<IpAddr> {
    std::iter::once(IpAddr::V4(network.ipv4))
        .chain(network.ipv6.map(IpAddr::V6))
        .collect()
}
fn address_family(address: IpAddr) -> &'static str {
    if address.is_ipv4() { "-4" } else { "-6" }
}
fn address_arguments(link: &OwnedLinkName, address: IpAddr) -> Vec<String> {
    let prefix = if address.is_ipv4() { 32 } else { 128 };
    let mut argv = vec![
        address_family(address).into(),
        "address".into(),
        "add".into(),
        format!("{address}/{prefix}"),
        "dev".into(),
        link.name.clone(),
        "noprefixroute".into(),
    ];
    // A negotiated, exclusive /128 on this point-to-point TUN has no neighbor
    // segment to probe. Avoid a tentative address waiting on an intentionally down link.
    if address.is_ipv6() {
        argv.push("nodad".into());
    }
    argv
}
fn ensure_address_routes_unoccupied(address: IpAddr, routes: &[Value]) -> Result<(), String> {
    for route in routes {
        let dst = route
            .get("dst")
            .and_then(Value::as_str)
            .ok_or("Unrecognized existing route destination")?;
        if dst == "default" {
            continue;
        }
        let bits = if address.is_ipv4() { 32 } else { 128 };
        let (network, prefix) = match dst.split_once('/') {
            Some((a, p)) => (a, p.parse::<u8>().map_err(|e| e.to_string())?),
            None => (dst, bits),
        };
        if prefix > bits {
            return Err("Invalid existing route prefix".into());
        }
        let network = network.parse::<IpAddr>().map_err(|e| e.to_string())?;
        let overlaps = match (address, network) {
            (IpAddr::V4(address), IpAddr::V4(network)) => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                u32::from(address) & mask == u32::from(network) & mask
            }
            (IpAddr::V6(address), IpAddr::V6(network)) => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                u128::from(address) & mask == u128::from(network) & mask
            }
            _ => return Err("Observed route family changed".into()),
        };
        if prefix != 0 && overlaps {
            return Err("Negotiated client address overlaps an existing explicit route".into());
        }
    }
    Ok(())
}
async fn ensure_address_unoccupied(
    network: &centeral_sdk::vpn::ExitNetwork,
    observed: &PolicyObservation,
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    for address in client_addresses(network) {
        let addresses = read_json(
            &[
                "-j".into(),
                address_family(address).into(),
                "address".into(),
                "show".into(),
            ],
            progress,
        )
        .await?;
        for link in addresses {
            let infos = link
                .get("addr_info")
                .and_then(Value::as_array)
                .ok_or("Missing address information")?;
            for info in infos {
                let local = info
                    .get("local")
                    .and_then(Value::as_str)
                    .ok_or("Missing local address")?
                    .parse::<IpAddr>()
                    .map_err(|error| error.to_string())?;
                if local.is_ipv4() != address.is_ipv4() {
                    return Err("Observed address family changed".into());
                }
                if local == address {
                    return Err(
                        "Negotiated client address is already configured on a local interface"
                            .into(),
                    );
                }
            }
        }
        ensure_address_routes_unoccupied(
            address,
            if address.is_ipv4() {
                &observed.routes4
            } else {
                &observed.routes6
            },
        )?;
    }
    Ok(())
}
fn owned_address_rows_present(
    rows: &[Value],
    link: &OwnedLinkName,
    mtu: u16,
    address: IpAddr,
) -> Result<bool, String> {
    if rows.len() != 1
        || integer(rows[0].get("ifindex")) != Some(link.index)
        || rows[0].get("ifname").and_then(Value::as_str) != Some(link.name.as_str())
        || integer(rows[0].get("mtu")) != Some(u32::from(mtu))
    {
        return Err("Original TUN address observation changed identity or negotiated MTU".into());
    }
    let infos = rows[0]
        .get("addr_info")
        .and_then(Value::as_array)
        .ok_or("Missing owned address list")?;
    if infos.is_empty() {
        return Ok(false);
    }
    if infos.len() != 1 {
        return Err("Unexpected additional addresses on the owned client TUN".into());
    }
    let info = &infos[0];
    let local = info
        .get("local")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<IpAddr>().ok());
    let prefix = if address.is_ipv4() { 32 } else { 128 };
    if local != Some(address)
        || integer(info.get("prefixlen")) != Some(prefix)
        || info.get("noprefixroute").and_then(Value::as_bool) != Some(true)
    {
        return Err("Owned client address is not the exact host-prefix noprefixroute setup".into());
    }
    if address.is_ipv6() {
        let info = info.as_object().ok_or("Invalid IPv6 address observation")?;
        if !info.keys().all(|key| {
            matches!(
                key.as_str(),
                "family"
                    | "local"
                    | "prefixlen"
                    | "scope"
                    | "noprefixroute"
                    | "nodad"
                    | "valid_life_time"
                    | "preferred_life_time"
                    | "flags"
                    | "protocol"
            )
        }) || info.get("family").and_then(Value::as_str) != Some("inet6")
            || info.get("scope").and_then(Value::as_str) != Some("global")
            || info.get("nodad").and_then(Value::as_bool) != Some(true)
            || info
                .get("flags")
                .is_some_and(|value| value.as_array().is_none_or(|flags| !flags.is_empty()))
        {
            return Err(
                "Owned IPv6 address has unexpected scope, flags or incomplete DAD state".into(),
            );
        }
    }
    Ok(true)
}
async fn owned_address_present(
    link: &OwnedLinkName,
    mtu: u16,
    address: IpAddr,
    progress: &watch::Sender<String>,
) -> Result<bool, String> {
    let rows = read_json(
        &[
            "-j".into(),
            address_family(address).into(),
            "address".into(),
            "show".into(),
            "dev".into(),
            link.name.clone(),
        ],
        progress,
    )
    .await?;
    owned_address_rows_present(&rows, link, mtu, address)
}
// Existing IPv4-only mesh/subnet owners retain their original call and scope.
async fn confirm_original_link_and_local_routes_gone(
    link: &OwnedLinkName,
    _address: std::net::Ipv4Addr,
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    confirm_original_link_routes_gone(link, &["-4"], progress).await
}
async fn confirm_original_link_routes_gone(
    link: &OwnedLinkName,
    families: &[&str],
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    let links = read_json(
        &["-j".into(), "-N".into(), "link".into(), "show".into()],
        progress,
    )
    .await?;
    let name_reused = links.iter().any(|row| {
        row.get("ifname").and_then(Value::as_str) == Some(link.name.as_str())
            && integer(row.get("ifindex")) != Some(link.index)
    });
    if links
        .iter()
        .any(|row| integer(row.get("ifindex")) == Some(link.index))
    {
        return Err("Original interface index is still present; no link closure inferred".into());
    }
    for &family in families {
        let rows = read_json(
            &[
                "-j".into(),
                "-N".into(),
                family.into(),
                "route".into(),
                "show".into(),
                "table".into(),
                "all".into(),
            ],
            progress,
        )
        .await?;
        if !name_reused
            && rows
                .iter()
                .any(|row| row.get("dev").and_then(Value::as_str) == Some(link.name.as_str()))
        {
            return Err("Original link's implicit route remains observable".into());
        }
    }
    Ok(())
}

fn read_configuration() -> Result<InstalledConfiguration, String> {
    trusted(Path::new("/etc"), true, None)?;
    trusted(Path::new("/etc/centeral"), true, None)?;
    trusted(Path::new(CONFIG), false, None)?;
    let file = File::from(
        fs::open(
            CONFIG,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?,
    );
    let mut bytes = Vec::new();
    file.take(8193)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 8192 {
        return Err("Installed helper configuration exceeds its bound".into());
    }
    let config: InstalledConfiguration =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    config.validate()?;
    Ok(config)
}
fn open_common_allocator() -> Result<(File, File), String> {
    trusted(Path::new("/run"), true, None)?;
    for (path, parent) in [(ROOT, "/run"), (CLIENTS, ROOT)] {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {
                File::open(parent)
                    .and_then(|file| file.sync_all())
                    .map_err(|e| e.to_string())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        trusted(Path::new(path), true, Some(0o700))?;
    }
    let allocator = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(Path::new(ROOT).join("allocator.lock"))
        .map_err(|e| e.to_string())?;
    let metadata = allocator.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.nlink() != 1
        || metadata.mode() & 0o777 != 0o600
    {
        return Err("Common allocator is not a private root-owned regular file".into());
    }
    fs::flock(&allocator, fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|e| format!("Original shared allocator is busy: {e}"))?;
    File::open(ROOT)
        .and_then(|file| file.sync_all())
        .map_err(|e| e.to_string())?;
    let clients = File::from(
        fs::open(
            CLIENTS,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?,
    );
    Ok((allocator, clients))
}
fn trusted(path: &Path, directory: bool, exact_mode: Option<u32>) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.uid() != 0
        || metadata.mode() & 0o022 != 0
        || metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
        || exact_mode.is_some_and(|mode| metadata.mode() & 0o777 != mode)
    {
        return Err(format!(
            "Installed private helper path prerequisite failed: {}",
            path.display()
        ));
    }
    Ok(())
}
/// Call only while holding the same allocator.lock, both in the client and exit-host backend.
/// No old record is deleted, adopted, signalled, or declared clean because a PID is absent.
pub(crate) fn ensure_no_pending_client_allocations() -> Result<(), String> {
    mesh::ensure_no_pending_mesh_hosts()?;
    subnet_consumer::ensure_no_unclosed_subnet_record()?;
    match std::fs::symlink_metadata(CLIENTS) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
        Ok(_) => trusted(Path::new(CLIENTS), true, Some(0o700))?,
    }
    for (count, entry) in std::fs::read_dir(CLIENTS)
        .map_err(|e| e.to_string())?
        .enumerate()
    {
        if count >= MAX_ALLOCATIONS {
            return Err("Client journal inventory exceeds the review bound".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Unrecognized client journal name")?;
        if !hex_id(&name, 32) {
            return Err("Unrecognized client journal entry; preserve it".into());
        }
        trusted(&path, true, Some(0o700))?;
        let closed = read_root_record(&path.join("closed.json"))?;
        if closed.get("format").and_then(Value::as_str) != Some(ALLOCATION_FORMAT)
            || closed.get("phase").and_then(Value::as_str) != Some("closed")
            || closed.get("network_closed").and_then(Value::as_bool) != Some(true)
            || closed.get("underlay_released").and_then(Value::as_bool) != Some(true)
        {
            return Err("An original client allocation has unresolved cleanup".into());
        }
        let offer = closed
            .get("offer")
            .ok_or("Closed allocation has no exact offer binding")?;
        let bytes = offer
            .get("allocation_id")
            .and_then(Value::as_array)
            .ok_or("Invalid closed allocation ID")?;
        let bytes = bytes
            .iter()
            .map(|v| {
                v.as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or("Invalid allocation byte")
            })
            .collect::<Result<Vec<_>, _>>()?;
        if bytes.len() != 16 || hex_bytes(&bytes) != name {
            return Err("Closed allocation identity differs from its directory".into());
        }
    }
    Ok(())
}
fn ensure_no_unclosed_exit_record() -> Result<(), String> {
    for (count, entry) in std::fs::read_dir(ROOT)
        .map_err(|e| e.to_string())?
        .enumerate()
    {
        if count >= MAX_ALLOCATIONS {
            return Err("Root helper journal inventory exceeds its bound".into());
        }
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let record = read_root_record(&path)?;
        validate_closed_exit_record(&path, &record)?;
    }
    Ok(())
}
fn validate_closed_exit_record(path: &Path, record: &Value) -> Result<(), String> {
    // Inspect only shared version fields. Older direct-exit v1 records and
    // installed-helper records have different surrounding metadata.
    #[derive(Deserialize)]
    struct VersionFields {
        version: u8,
        request_nonce: Option<[u8; 16]>,
        ipv6: Option<crate::protocol::Ipv6Lease>,
    }
    let fields: VersionFields = serde_json::from_value(record.clone())
        .map_err(|_| "Invalid exit journal version, nonce or IPv6 pair")?;
    crate::platform::validate_exit_journal_version(
        fields.version,
        fields.request_nonce,
        fields.ipv6,
    )
    .map_err(|_| "Unsupported exit journal version, nonce or IPv6 pair")?;
    let generation = record
        .get("generation")
        .and_then(Value::as_str)
        .ok_or("Unknown root helper record")?;
    if record
        .get("ipv6")
        .is_some_and(|value| !value.is_null() && !value.is_object())
        || !hex_id(generation, 32)
        || path.file_stem().and_then(|value| value.to_str()) != Some(generation)
        || record.get("table").and_then(Value::as_str)
            != Some(format!("centeral_vpn_{generation}").as_str())
        || record.get("phase").and_then(Value::as_str) != Some("closed")
        || record.get("host_dns_changed").and_then(Value::as_bool) != Some(false)
        || record
            .get("global_forwarding_changed")
            .and_then(Value::as_bool)
            != Some(false)
    {
        return Err("Original exit-helper cleanup must finish before client allocation; unknown records are preserved".into());
    }
    Ok(())
}

fn read_root_record(path: &Path) -> Result<Value, String> {
    trusted(path, false, Some(0o600))?;
    let file = File::from(
        fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?,
    );
    if file.metadata().map_err(|e| e.to_string())?.nlink() != 1 {
        return Err("Root journal has multiple links".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err("Root journal record exceeds its bound".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}
fn check_expiry(configuration: &ClientConfiguration, max_seconds: u32) -> Result<(), String> {
    let remaining = configuration
        .expires_at_unix_seconds
        .checked_sub(unix_now()?)
        .ok_or("Client configuration expired")?;
    if remaining == 0 || remaining > u64::from(max_seconds) {
        return Err("Client lease exceeds the installed duration limit".into());
    }
    Ok(())
}
fn unix_now() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|e| e.to_string())
}
pub(super) fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn closed_exit_record(version: u8) -> (PathBuf, Value) {
        let generation = "ab".repeat(16);
        let path = PathBuf::from(format!("{generation}.json"));
        let mut record = json!({
            "version": version,
            "generation": generation,
            "interface": "tun7",
            "interface_index": 17,
            "table": format!("centeral_vpn_{generation}"),
            "phase": "closed",
            "invoking_uid": 1000,
            "lease_id": vec![0xab; 16],
            "host": "100.90.0.1",
            "client": "100.90.0.2",
            "owner_pid": 42,
            "owner_start_ticks": 1,
            "owner_boot_id": "fixture",
            "namespace_device": 1,
            "namespace_inode": 1,
            "firewall_attempted": true,
            "host_dns_changed": false,
            "global_forwarding_changed": false
        });
        if version >= 2 {
            record["request_nonce"] = json!(vec![0; 16]);
        }
        if version == 3 {
            record["ipv6"] = json!({"host": "fd12::1", "client": "fd12::2"});
        }
        (path, record)
    }

    #[test]
    fn closed_exit_guard_preserves_v1_v2_and_accepts_valid_v3() {
        for version in 1..=3 {
            let (path, record) = closed_exit_record(version);
            let original = record.clone();
            assert!(
                validate_closed_exit_record(&path, &record).is_ok(),
                "v{version}"
            );
            assert_eq!(record, original);
        }
        // The direct backend's v1 schema has no installed-helper UID/lease fields.
        let direct = crate::linux::ExitCleanupJournal {
            version: 1,
            generation: "ab".repeat(16),
            table: format!("centeral_vpn_{}", "ab".repeat(16)),
            phase: "closed".into(),
            interface: "tun7".into(),
            interface_index: Some(17),
            session_id: "retired-direct-session".into(),
            owner_pid: 42,
            owner_start_ticks: 1,
            owner_boot_id: "fixture".into(),
            host_dns_changed: false,
            global_forwarding_changed: false,
        };
        let path = PathBuf::from(format!("{}.json", direct.generation));
        assert!(validate_closed_exit_record(&path, &serde_json::to_value(direct).unwrap()).is_ok());
        for version in [1, 2] {
            let (path, mut record) = closed_exit_record(version);
            record["ipv6"] = Value::Null;
            if version == 1 {
                record["request_nonce"] = Value::Null;
            }
            assert!(validate_closed_exit_record(&path, &record).is_ok());
        }
        for (host, client) in [
            ("fc00::1", "fc00::2"),
            (
                "fdff:ffff:ffff:ffff:ffff:ffff:ffff:fffd",
                "fdff:ffff:ffff:ffff:ffff:ffff:ffff:fffe",
            ),
        ] {
            let (path, mut record) = closed_exit_record(3);
            record["ipv6"] = json!({"host": host, "client": client});
            assert!(validate_closed_exit_record(&path, &record).is_ok());
        }
    }

    #[test]
    fn closed_exit_guard_refuses_unsupported_versions_and_invalid_nonces() {
        let (path, valid) = closed_exit_record(3);
        for version in [
            json!(0),
            json!(4),
            json!(256),
            json!(true),
            json!("3"),
            json!(3.0),
        ] {
            let mut record = valid.clone();
            record["version"] = version;
            assert!(
                validate_closed_exit_record(&path, &record).is_err(),
                "{record}"
            );
        }
        for version in [2, 3] {
            let (path, valid) = closed_exit_record(version);
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove("request_nonce");
            assert!(validate_closed_exit_record(&path, &missing).is_err());
            for nonce in [
                Value::Null,
                json!(vec![0; 15]),
                json!(vec![0; 17]),
                json!(vec![256; 16]),
                json!(vec![-1; 16]),
                json!(vec![true; 16]),
                json!(vec![1.0; 16]),
                json!("0000000000000000"),
            ] {
                let mut record = valid.clone();
                record["request_nonce"] = nonce;
                assert!(
                    validate_closed_exit_record(&path, &record).is_err(),
                    "{record}"
                );
            }
        }
        let (path, mut legacy) = closed_exit_record(1);
        legacy["request_nonce"] = json!(vec![0; 16]);
        assert!(validate_closed_exit_record(&path, &legacy).is_err());
    }

    #[test]
    fn closed_exit_guard_requires_exact_v3_pair_and_no_pair_in_v1_v2() {
        let (path, valid) = closed_exit_record(3);
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("ipv6");
        assert!(validate_closed_exit_record(&path, &missing).is_err());
        for pair in [
            Value::Null,
            json!({"host": "fd12::1"}),
            json!({"client": "fd12::2"}),
            json!(["fd12::1", "fd12::2"]),
            json!({"host": "fd12::1", "client": "fd12::2", "extra": 0}),
            json!({"host": "2001:db8::1", "client": "2001:db8::2"}),
            json!({"host": "fe80::1", "client": "fe80::2"}),
            json!({"host": "fd12::", "client": "fd12::1"}),
            json!({"host": "fd12::2", "client": "fd12::3"}),
            json!({"host": "fd12::1", "client": "fd12::1"}),
            json!({"host": "fd12::1", "client": "fd12::6"}),
            json!({"host": "fd12::1", "client": "fd13::2"}),
            json!({"host": "fd12::1", "client": "not-an-address"}),
            json!({"host": "fd12::1", "client": "100.64.0.2"}),
            json!({"host": "fd12::1%eth0", "client": "fd12::2"}),
        ] {
            let mut record = valid.clone();
            record["ipv6"] = pair;
            assert!(
                validate_closed_exit_record(&path, &record).is_err(),
                "{record}"
            );
        }
        for version in [1, 2] {
            let (path, mut record) = closed_exit_record(version);
            record["ipv6"] = valid["ipv6"].clone();
            assert!(validate_closed_exit_record(&path, &record).is_err());
        }
    }

    #[test]
    fn closed_exit_guard_retains_terminal_and_identity_checks() {
        for version in 1..=3 {
            let (path, valid) = closed_exit_record(version);
            for (field, value) in [
                ("generation", json!("cd".repeat(16))),
                ("generation", json!("ab".repeat(15))),
                ("generation", json!("zz".repeat(16))),
                ("table", json!("centeral_vpn_foreign")),
                ("phase", json!("ready")),
                ("phase", json!("tun-closed-cleanup-pending")),
                ("phase", json!("address6-dispatch-pending")),
                ("host_dns_changed", json!(true)),
                ("host_dns_changed", json!(0)),
                ("global_forwarding_changed", json!(true)),
                ("global_forwarding_changed", Value::Null),
            ] {
                let mut record = valid.clone();
                record[field] = value;
                assert!(
                    validate_closed_exit_record(&path, &record).is_err(),
                    "{record}"
                );
            }
            for field in [
                "version",
                "generation",
                "table",
                "phase",
                "host_dns_changed",
                "global_forwarding_changed",
            ] {
                let mut record = valid.clone();
                record.as_object_mut().unwrap().remove(field);
                assert!(
                    validate_closed_exit_record(&path, &record).is_err(),
                    "{field}"
                );
            }
            let wrong_path = PathBuf::from(format!("{}.json", "cd".repeat(16)));
            assert!(validate_closed_exit_record(&wrong_path, &valid).is_err());
        }
    }

    fn offer() -> AllocatedClientPolicy {
        AllocatedClientPolicy {
            allocation_id: [7; 16],
            policy: AllocatedPolicy {
                transport_mark: 0xce000000,
                route_table: 50000,
                rule_priority: 10000,
            },
            expires_at_unix_seconds: 1,
            binding: LeaseBinding {
                provider_instance_id: "provider".into(),
                provider_generation: 1,
                account_id: "account".into(),
                session_id: "session".into(),
                owner_app_id: "app".into(),
                peer_account_id: "peer-account".into(),
                peer_id: "peer".into(),
                operation_id: centeral_sdk::protocol::SessionOperationId {
                    namespace: "ab".repeat(16),
                    sequence: 1,
                },
                lease_id: "lease".into(),
                underlay_epoch: 1,
                config_digest: "cd".repeat(32),
            },
        }
    }
    #[test]
    fn an_older_suspension_receipt_does_not_revive_after_a_new_generation() {
        // This exercises only token invalidation, not native policy installation or proof minting.
        let (sender, current) = watch::channel(Some(1));
        let closing = Arc::new(AtomicBool::new(false));
        let token = SuspendedClientPolicy {
            offer: offer(),
            current,
            revision: 1,
            closing: Arc::clone(&closing),
        };
        assert!(token.validate_current().is_ok());
        sender.send_replace(None);
        assert!(token.validate_current().is_err());
        sender.send_replace(Some(2));
        assert!(token.validate_current().is_err());
        let replacement = SuspendedClientPolicy {
            offer: offer(),
            current: sender.subscribe(),
            revision: 2,
            closing: Arc::clone(&closing),
        };
        assert!(replacement.validate_current().is_ok());
        closing.store(true, Ordering::Release);
        assert!(replacement.validate_current().is_err());
    }
    fn empty() -> PolicyObservation {
        PolicyObservation {
            rules4: vec![],
            rules6: vec![],
            routes4: vec![],
            routes6: vec![],
        }
    }
    #[test]
    fn allocation_skips_a_foreign_table_and_a_different_familys_priority() {
        let mut observed = empty();
        observed
            .routes4
            .push(json!({"dst":"default","table":"50000","dev":"foreign0"}));
        observed
            .rules6
            .push(json!({"priority":10001,"src":"all","table":"60000"}));
        assert_eq!(
            select_policy(&observed).unwrap(),
            AllocatedPolicy {
                transport_mark: 0xce000002,
                route_table: 50002,
                rule_priority: 10002
            }
        );
    }
    #[test]
    fn broad_existing_mark_selector_blocks_the_whole_candidate_range() {
        let mut observed = empty();
        observed.rules4.push(
            json!({"priority":1100,"fwmark":"0xce000000","fwmask":"0xffff0000","table":"60000"}),
        );
        assert!(select_policy(&observed).is_err());
    }
    #[test]
    fn malformed_existing_policy_cannot_be_used_as_a_free_slot_observation() {
        let mut observed = empty();
        observed
            .rules4
            .push(json!({"priority":"unknown","table":"60000"}));
        assert!(select_policy(&observed).is_err());
    }
    #[test]
    fn retained_reservation_and_bind_futures_have_send_witnesses() {
        fn send<T: Send>(_: T) {}
        fn reserve_witness(
            attachment: Arc<AuthenticatedAttachment>,
            configuration: ClientConfiguration,
        ) {
            send(reserve(attachment, configuration));
        }
        fn bind_witness(state: &mut AllocationState) {
            send(state.bind_ready());
        }
        fn close_witness(state: &mut AllocationState) {
            send(state.close_network());
        }
        let _ = reserve_witness as fn(Arc<AuthenticatedAttachment>, ClientConfiguration);
        let _ = bind_witness as fn(&mut AllocationState);
        let _ = close_witness as fn(&mut AllocationState);
    }
    fn address_receipt(exit_code: Option<i32>, timed_out: bool) -> ChildReceipt {
        ChildReceipt {
            started: true,
            exit_code,
            timed_out,
            stdout: String::new(),
            stderr: String::new(),
            stdout_complete: true,
            stderr_complete: true,
            errors: vec![],
        }
    }
    #[test]
    fn dual_stack_address_attempts_retain_partial_second_family_failure() {
        let mut families = [AddressAttempt::default(), AddressAttempt::default()];
        assert!(families[0].needs_dispatch(false).unwrap());
        assert!(families[0].needs_dispatch(true).is_err()); // foreign appearance
        families[0].attempted = true;
        families[0].result = Some(address_receipt(Some(0), false));
        assert!(!families[0].needs_dispatch(true).unwrap());
        assert!(families[1].needs_dispatch(false).unwrap());
        families[1].attempted = true;
        assert!(families[1].needs_dispatch(false).is_err()); // no replay while outcome unknown
        assert!(families[1].needs_dispatch(true).is_err()); // readback does not invent a child exit
        families[1].result = Some(address_receipt(None, true));
        assert!(families[1].needs_dispatch(true).is_err());
        assert!(families[1].needs_dispatch(false).is_err());
        assert!(!families[0].needs_dispatch(true).unwrap()); // IPv4 receipt retained
        let complete = AddressAttempt {
            attempted: true,
            result: Some(address_receipt(Some(0), false)),
        };
        assert!(complete.needs_dispatch(false).is_err()); // exit0 alone is not applied address
        assert!(!complete.needs_dispatch(true).unwrap());
    }
    #[test]
    fn dual_stack_address_readback_rejects_foreign_identity_and_tentative_ipv6() {
        let link = OwnedLinkName {
            index: 17,
            name: "cvpn0".into(),
        };
        let address: IpAddr = "fd90::2".parse().unwrap();
        assert_eq!(
            address_arguments(&link, address),
            vec![
                "-6",
                "address",
                "add",
                "fd90::2/128",
                "dev",
                "cvpn0",
                "noprefixroute",
                "nodad"
            ]
        );
        assert_eq!(
            address_arguments(&link, "100.90.0.2".parse().unwrap()),
            vec![
                "-4",
                "address",
                "add",
                "100.90.0.2/32",
                "dev",
                "cvpn0",
                "noprefixroute"
            ]
        );
        let original = json!({"ifindex":17,"ifname":"cvpn0","mtu":1280,"addr_info":[{"family":"inet6","local":"fd90:0:0:0:0:0:0:2","prefixlen":128,"scope":"global","noprefixroute":true,"nodad":true,"valid_life_time":4294967295u64,"preferred_life_time":4294967295u64}]});
        assert!(
            owned_address_rows_present(std::slice::from_ref(&original), &link, 1280, address)
                .unwrap()
        );
        let mut row = original.clone();
        row["ifindex"] = json!(18);
        assert!(owned_address_rows_present(&[row], &link, 1280, address).is_err());
        let mut row = original.clone();
        row["addr_info"][0]["tentative"] = json!(true);
        assert!(owned_address_rows_present(&[row], &link, 1280, address).is_err());
        let mut row = original.clone();
        row["addr_info"][0]["dadfailed"] = json!(true);
        assert!(owned_address_rows_present(&[row], &link, 1280, address).is_err());
        let mut row = original.clone();
        row["addr_info"][0]["prefixlen"] = json!(126);
        assert!(owned_address_rows_present(&[row], &link, 1280, address).is_err());
        let mut row = original.clone();
        row["addr_info"][0]["local"] = json!("fd90::3");
        assert!(owned_address_rows_present(&[row], &link, 1280, address).is_err());
        let mut row = original.clone();
        row["addr_info"]
            .as_array_mut()
            .unwrap()
            .push(original["addr_info"][0].clone());
        assert!(owned_address_rows_present(&[row], &link, 1280, address).is_err());
        let mut row = original;
        row["addr_info"] = json!([]);
        assert!(!owned_address_rows_present(&[row], &link, 1280, address).unwrap());
    }
    #[test]
    fn ipv6_explicit_routes_block_negotiated_client_address() {
        let address: IpAddr = "fd90::2".parse().unwrap();
        assert!(ensure_address_routes_unoccupied(address, &[json!({"dst":"default"})]).is_ok());
        assert!(
            ensure_address_routes_unoccupied(
                address,
                &[json!({"dst":"fd91::/64","dev":"foreign0"})]
            )
            .is_ok()
        );
        for dst in [
            "fd90::/64",
            "fd90::/126",
            "fd90::2/128",
            "fd90:0:0:0:0:0:0:2",
        ] {
            assert!(
                ensure_address_routes_unoccupied(address, &[json!({"dst":dst,"dev":"foreign0"})])
                    .is_err()
            );
        }
        for dst in ["fd90::/129", "invalid", "100.90.0.2/32"] {
            assert!(ensure_address_routes_unoccupied(address, &[json!({"dst":dst})]).is_err());
        }
    }
}
