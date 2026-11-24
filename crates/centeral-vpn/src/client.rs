//! Retained desktop VPN client lifecycle, with explicit transport and route ownership.
#![forbid(unsafe_code)]

use crate::negotiation::{ClientNegotiation, Control};
use centeral_sdk::Client;
use centeral_sdk::protocol::{
    Event, EventRecord, SessionOperationId, SessionPeerRecord, SessionRecord, SessionStatus,
    SessionTransport, Target,
};
use centeral_sdk::vpn::{
    DnsServiceCapability, ExitDestinationPolicy, ExitNetwork, HostAvailability,
    HostAvailabilityObservation, PROTOCOL, SystemDnsOffer,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Cancelled,
    OwnerChanged,
    PeerChanged,
    Provider,
    Journal,
    Protocol,
    UnsupportedExclusion,
    #[cfg(any(windows, test))]
    DnsPolicyUnavailable {
        policy: centeral_sdk::vpn::ClientDnsPolicy,
    },
    #[cfg(any(windows, test))]
    WindowsDnsCleanupNeeded,
    #[cfg(any(windows, test))]
    WindowsDnsJournalInaccessible,
    Backend,
    CleanupPending,
    HandshakeTimeout,
    PolicyDrop,
    AddressFamilyMismatch {
        require_ipv6: bool,
    },
    DnsReviewChanged,
}
type Result<T> = std::result::Result<T, Failure>;

#[cfg(any(windows, test))]
#[path = "windows_client_admission.rs"]
mod windows_client_admission;
#[cfg(any(windows, test))]
pub use windows_client_admission::{
    MAX_WINDOWS_ADMISSION_BYTES, WindowsAdmissionRecord, WindowsProviderBinding,
};

#[doc(hidden)]
pub fn is_network_client_app(app_id: &str) -> bool {
    matches!(
        app_id,
        "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectIntent {
    TransportLost,
    DisableRequested,
}
fn owner_stopped(owner: &watch::Receiver<Option<DisconnectIntent>>) -> bool {
    owner.borrow().is_some() || owner.has_changed().is_err()
}
fn disable_requested(
    user: &watch::Receiver<bool>,
    owner: &watch::Receiver<Option<DisconnectIntent>>,
) -> bool {
    *user.borrow() || *owner.borrow() == Some(DisconnectIntent::DisableRequested)
}
fn before_route_stop(
    user: &watch::Receiver<bool>,
    owner: &watch::Receiver<Option<DisconnectIntent>>,
) -> Failure {
    if disable_requested(user, owner) {
        Failure::Cancelled
    } else {
        Failure::OwnerChanged
    }
}

#[derive(Clone)]
pub struct Request {
    pub own_account: String,
    pub owner_epoch: u64,
    pub exit_account: String,
    pub exit_device: String,
    pub access: ExitDestinationPolicy,
    pub system_dns: Option<SystemDnsReview>,
}
impl Request {
    fn target(&self) -> Target {
        if self.own_account.eq_ignore_ascii_case(&self.exit_account) {
            Target::Device {
                device_id: self.exit_device.clone(),
            }
        } else {
            Target::AccountDevice {
                public_key: self.exit_account.clone(),
                device_id: self.exit_device.clone(),
            }
        }
    }
    fn matches(&self, peer: &SessionPeerRecord, session_id: &str) -> bool {
        peer.session_id == session_id
            && peer.initiated_by_local
            && peer
                .account_public_key
                .eq_ignore_ascii_case(&self.exit_account)
            && peer.device_id == self.exit_device
    }
    pub(crate) fn session_metadata(&self) -> BTreeMap<String, String> {
        self.system_dns
            .as_ref()
            .map_or_else(BTreeMap::new, SystemDnsReview::metadata)
    }
    pub(crate) fn matches_session(&self, app: &str, session: &SessionRecord) -> bool {
        !session.id.is_empty()
            && session.owner_app == app
            && session.target == self.target()
            && session.protocol == PROTOCOL
            && session.transport == SessionTransport::Datagram
            && session.metadata == self.session_metadata()
    }
    pub(crate) fn validate(&self) -> Result<()> {
        fn public_id(value: &str) -> bool {
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        }
        if !public_id(&self.own_account)
            || !public_id(&self.exit_account)
            || self.exit_device.is_empty()
            || self
                .system_dns
                .as_ref()
                .is_some_and(|review| !review.valid_for(self))
        {
            Err(Failure::Protocol)
        } else {
            Ok(())
        }
    }
}

/// The exact peer observation shown in a fresh user review. Recovery uses it to
/// match the original operation and cannot use it to authorize a fresh Open.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemDnsReview {
    local_device: String,
    exit_account: String,
    exit_device: String,
    generation: u64,
    pub offer: SystemDnsOffer,
}

impl SystemDnsReview {
    pub fn observed(
        local_device: &str,
        exit_account: &str,
        exit_device: &str,
        report: &HostAvailabilityObservation,
    ) -> Option<Self> {
        let offer = report.system_dns.as_ref()?;
        if local_device.is_empty()
            || report.generation == 0
            || report.availability != HostAvailability::Accepting
            || !(1..=2_000).contains(&report.valid_for_millis)
            || offer.validate().is_err()
        {
            return None;
        }
        Some(Self {
            local_device: local_device.to_owned(),
            exit_account: exit_account.to_owned(),
            exit_device: exit_device.to_owned(),
            generation: report.generation,
            offer: *offer,
        })
    }

    fn valid_for(&self, request: &Request) -> bool {
        request.access == ExitDestinationPolicy::InternetOnly
            && self.exit_account == request.exit_account
            && self.exit_device == request.exit_device
            && !self.local_device.is_empty()
            && self.local_device.len() <= 256
            && self.generation != 0
            && self.offer.validate().is_ok()
    }

    async fn verify(&self, provider: &Client, request: &Request) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        tokio::time::timeout_at(deadline, async {
            loop {
                let started = Instant::now();
                let report = provider
                    .observe_vpn_host_availability(
                        &request.own_account,
                        &self.local_device,
                        request.exit_account.clone(),
                        request.exit_device.clone(),
                    )
                    .await
                    .map_err(|_| Failure::DnsReviewChanged)?
                    .ok_or(Failure::DnsReviewChanged)?;
                if report.generation != self.generation {
                    return Err(Failure::DnsReviewChanged);
                }
                if started.elapsed() < Duration::from_millis(report.valid_for_millis)
                    && report.availability == HostAvailability::Accepting
                {
                    return (Self::observed(
                        &self.local_device,
                        &self.exit_account,
                        &self.exit_device,
                        &report,
                    )
                    .as_ref()
                        == Some(self))
                    .then_some(())
                    .ok_or(Failure::DnsReviewChanged);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| Failure::DnsReviewChanged)?
    }

    fn metadata(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("vpn_dns_mode".into(), "android_system_proxy".into()),
            ("vpn_dns_endpoint".into(), self.offer.endpoint.to_string()),
            ("vpn_dns_revision".into(), self.offer.revision.to_string()),
        ])
    }

    fn verify_network(&self, network: &ExitNetwork) -> Result<()> {
        if network.dns_service.as_ref()
            != Some(&DnsServiceCapability::android_system_proxy(
                self.offer.endpoint,
            ))
        {
            return Err(Failure::DnsReviewChanged);
        }
        Ok(())
    }

    async fn verify_connection_generation(&self, provider: &Client) -> Result<()> {
        let metrics = provider
            .connection_metrics()
            .await
            .map_err(|_| Failure::Provider)?;
        let mut rows = metrics.iter().filter(|row| {
            row.account_public_key == self.exit_account && row.device_id == self.exit_device
        });
        if !rows
            .next()
            .is_some_and(|row| row.generation == self.generation)
            || rows.next().is_some()
        {
            return Err(Failure::DnsReviewChanged);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Intent {
    pub operation: SessionOperationId,
    pub request: Request,
}
/// Public identity of the actual pinned Provider that owns this admission.
/// No bearer credential, helper ticket or caller-supplied epoch is a substitute.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBinding {
    pub identity: centeral_sdk::underlay::UnderlayProviderIdentity,
    pub app_id: String,
}
impl ProviderBinding {
    pub fn valid_for(&self, request: &Request) -> bool {
        let identity = &self.identity;
        is_network_client_app(&self.app_id)
            && identity
                .account_id
                .eq_ignore_ascii_case(&request.own_account)
            && identity.provider_instance_id.len() == 64
            && identity
                .provider_instance_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            && identity.provider_generation != 0
            && identity.provider_pid != 0
    }
}
/// Implement using the caller's owned durable state. Never serialize Provider bearer credentials.
pub trait AdmissionJournal: Send + Sync {
    /// Reserve from the durable application namespace. An unresolved intent must reject a new run;
    /// recovery must retain the original Provider owner rather than automatically dispatch again.
    fn allocate(&self, request: &Request) -> impl Future<Output = Result<Intent>> + Send;
    /// Production admission persists the actual Provider binding in the same
    /// transaction as the operation, before Open or Prepare can be dispatched.
    /// Legacy implementations fail closed rather than silently omitting identity.
    fn allocate_bound(
        &self,
        _request: &Request,
        _provider: &ProviderBinding,
    ) -> impl Future<Output = Result<Intent>> + Send {
        async { Err(Failure::Journal) }
    }
    /// Windows owners reserve and persist this separate typed record before
    /// returning it. An existing pending operation rejects fresh allocation.
    /// An ambiguous result remains recoverable under the exact stored stamp.
    #[cfg(any(windows, test))]
    fn allocate_windows_bound(
        &self,
        _request: &Request,
        _provider: &WindowsProviderBinding,
    ) -> impl Future<Output = Result<WindowsAdmissionRecord>> + Send {
        async { Err(Failure::Journal) }
    }
    fn session_returned(
        &self,
        operation: &SessionOperationId,
        session_id: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    fn retired(&self, operation: &SessionOperationId) -> impl Future<Output = Result<()>> + Send;
}

/// Opaque live proof. No public or production constructor: endpoint snapshots, UID-wide exemptions
/// and caller strings cannot create this value. The actual Provider socket owner must supply a
/// reviewed constructor covering discovery/bootstrap, UDX, TCP, reconnect and socket recreation.
pub struct TransportExclusionGuard {
    pinned: Arc<Client>,
    peer: SessionPeerRecord,
    // None retains an uncertain pre-Prepared owner; it can never establish readiness.
    binding: Option<centeral_sdk::underlay::LeaseBinding>,
    revoked: watch::Receiver<bool>,
    ready: bool,
    lifetime: Box<dyn ExclusionLifetime>,
}
/// Original transport owner performs release even after the proof is revoked. A false/error result
/// retains its exact old cleanup token; it must never touch a replacement Provider's sockets.
pub trait ExclusionLifetime: Send + Sync {
    /// True requires actual original Provider cleanup; absence/EOF is insufficient.
    fn release(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>>;
    /// Exact authenticated terminal receipt, retained even if the packet channel was lost.
    fn closed_status(&self) -> Option<centeral_sdk::underlay::UnderlayStatus> {
        None
    }
    /// The original SDK session is now terminal, but its durable operation has
    /// not been retired yet. Retire only this same Provider's underlay prefix.
    fn retire_after_session(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>>;
}
/// Immutable terminal proof from the retained original Provider operation.
/// Only this module can mint it after actual release and exact binding validation.
#[derive(Clone)]
pub struct ReleasedUnderlayProof {
    status: centeral_sdk::underlay::UnderlayStatus,
}
impl ReleasedUnderlayProof {
    fn from_guard(guard: &TransportExclusionGuard) -> Option<Self> {
        let status = guard.lifetime.closed_status()?;
        let expected = guard.binding.as_ref()?;
        let proof = Self { status };
        proof.valid_for(expected).then_some(proof)
    }
    pub fn valid_for(&self, expected: &centeral_sdk::underlay::LeaseBinding) -> bool {
        self.status.binding == *expected
            && self.status.phase == centeral_sdk::underlay::UnderlayPhase::Closed
            && !self.status.cleanup_pending
    }
}
impl TransportExclusionGuard {
    fn valid_for(&self, provider: &Client, peer: &SessionPeerRecord) -> bool {
        self.ready
            && self.binding.is_some()
            && self.pinned.shares_pinned_provider_generation(provider)
            && self.peer == *peer
            && !revoked(&self.revoked)
    }
    pub fn revocation(&self) -> watch::Receiver<bool> {
        self.revoked.clone()
    }
    pub fn valid_for_underlay(&self, expected: &centeral_sdk::underlay::LeaseBinding) -> bool {
        self.ready
            && !revoked(&self.revoked)
            && self.binding.as_ref() == Some(expected)
            && self.peer.session_id == expected.session_id
            && self.peer.account_public_key == expected.peer_account_id
            && self.peer.device_id == expected.peer_id
            && self.peer.initiated_by_local
    }
}
pub trait ExclusionAuthority: Send {
    fn protect(
        &mut self,
        provider: Arc<Client>,
        exact_peer: &SessionPeerRecord,
        network: &ExitNetwork,
        operation: &SessionOperationId,
    ) -> impl Future<Output = Protection> + Send;
}
pub enum Protection {
    #[cfg(any(windows, test))]
    PreviousDnsRestored(TransportExclusionGuard),
    Ready(TransportExclusionGuard),
    Failed {
        failure: Failure,
        retained: Option<TransportExclusionGuard>,
    },
}
pub struct NoExactExclusion;
impl ExclusionAuthority for NoExactExclusion {
    async fn protect(
        &mut self,
        _: Arc<Client>,
        _: &SessionPeerRecord,
        _: &ExitNetwork,
        _: &SessionOperationId,
    ) -> Protection {
        Protection::Failed {
            failure: Failure::UnsupportedExclusion,
            retained: None,
        }
    }
}

#[derive(Clone)]
pub struct StopContext {
    user: watch::Receiver<bool>,
    owner: watch::Receiver<Option<DisconnectIntent>>,
    exclusion: watch::Receiver<bool>,
}
fn revoked(receiver: &watch::Receiver<bool>) -> bool {
    *receiver.borrow() || receiver.has_changed().is_err()
}
impl StopContext {
    pub fn reason(&self) -> Option<DisconnectIntent> {
        if disable_requested(&self.user, &self.owner) {
            Some(DisconnectIntent::DisableRequested)
        } else if revoked(&self.user) || owner_stopped(&self.owner) || revoked(&self.exclusion) {
            Some(DisconnectIntent::TransportLost)
        } else {
            None
        }
    }
    pub fn requested(&self) -> bool {
        self.reason().is_some()
    }
    fn before_start_failure(&self) -> Self {
        // Consume a prepared child into retained cleanup without admitting packet start.
        // A closed exclusion watch is a transport failure, never invented user consent.
        let (_, exclusion) = watch::channel(true);
        Self {
            user: self.user.clone(),
            owner: self.owner.clone(),
            exclusion,
        }
    }
    fn failure(&self) -> Failure {
        if self.reason() == Some(DisconnectIntent::DisableRequested) {
            Failure::Cancelled
        } else {
            Failure::OwnerChanged
        }
    }
    pub async fn cancelled(mut self) {
        while !self.requested() {
            tokio::select! { _ = self.user.changed() => {}, _ = self.owner.changed() => {}, _ = self.exclusion.changed() => {} }
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct RouteClosure {
    pub packets_stopped: bool,
    /// Packet workers only. Helper control/child finalization follows exclusion release.
    pub workers_joined: bool,
    pub tun_closed: bool,
    pub routes_restored: bool,
    pub dns_restored: bool,
}
impl RouteClosure {
    pub fn complete(&self) -> bool {
        self.packets_stopped
            && self.workers_joined
            && self.tun_closed
            && self.routes_restored
            && self.dns_restored
    }
}
#[derive(Clone, Debug, Default)]
pub struct Suspension {
    pub packets_stopped: bool,
    pub workers_joined: bool,
    pub interception_retained: bool,
    pub unreachable_defaults_active: bool,
}
impl Suspension {
    pub fn complete(&self) -> bool {
        self.packets_stopped
            && self.workers_joined
            && self.interception_retained
            && self.unreachable_defaults_active
    }
}
#[cfg(windows)]
pub use packet_io::windows::{
    EstablishedWindowsPacketLane, WindowsForwardingActivation, WindowsPacketAttempt,
    WindowsPacketCompletion, WindowsPacketHandoff, WindowsPacketReporter, WindowsPacketStop,
};

pub trait ClientNetworkLease: Send + Sync {
    /// The receiver belongs to this acquired lease. A setup-only backend cannot acquire
    /// a Ready lease or receive a lane merely by preparing interface addresses.
    #[cfg(windows)]
    fn windows_packet_forwarder(
        &self,
        _activation: &WindowsForwardingActivation,
    ) -> io::Result<Option<tokio::sync::mpsc::Sender<WindowsPacketHandoff>>> {
        Ok(None)
    }
    /// Stop packet admission immediately, retaining interception; NEVER expose ordinary routing.
    fn stop_packets(&self);
    /// Atomic cancellation-safe TUN datagram operations, not framed streams.
    fn recv(&self, packet: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
    fn send(&self, packet: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;
    /// Transport loss while VPN intent remains enabled must fail closed. Retain this owner and
    /// interception/unreachable defaults until explicit disable or a separately admitted resume.
    fn suspend_forwarding(&mut self) -> impl Future<Output = Suspension> + Send;
    /// Explicit disable only: restores prior routing/DNS, retaining incomplete ownership for retry.
    fn shutdown(&mut self) -> impl Future<Output = RouteClosure> + Send;
    /// Called only after real route/DNS closure and exclusion/Provider release.
    /// Retain the same helper until its terminal receipt and child/workers join.
    /// None or incomplete closure must stay retryable on this exact lease.
    fn finish_after_exclusion(
        &mut self,
        proof: &ReleasedUnderlayProof,
    ) -> impl Future<Output = Option<RouteClosure>> + Send;
    /// A joined failed worker/child is a recorded failure, not live cleanup debt.
    fn lifecycle_failed(&self) -> bool;
}
enum RouteStep {
    Absent,
    Suspended(Suspension),
    DisableAttempt(RouteClosure),
}
async fn settle_route<L: ClientNetworkLease>(
    owner: &mut Option<L>,
    intent: DisconnectIntent,
) -> RouteStep {
    let Some(lease) = owner.as_mut() else {
        return RouteStep::Absent;
    };
    lease.stop_packets();
    match intent {
        DisconnectIntent::TransportLost => RouteStep::Suspended(lease.suspend_forwarding().await),
        DisconnectIntent::DisableRequested => {
            let result = lease.shutdown().await;
            // Keep the helper owner: its final closure can depend on the actual
            // Provider exclusion release, which is deliberately ordered later.
            RouteStep::DisableAttempt(result)
        }
    }
}
pub enum Acquisition<L> {
    Ready(L),
    Failed {
        failure: Failure,
        cleanup: Option<L>,
    },
}
pub trait ClientRouteBackend: Send {
    type Lease: ClientNetworkLease;
    /// Must verify the same proof and observe revocation throughout setup and the active lease.
    /// Never cancel setup by dropping its future: return exact retained cleanup ownership instead.
    fn acquire(
        &mut self,
        network: &ExitNetwork,
        proof: &TransportExclusionGuard,
        stop: StopContext,
        deadline: Instant,
    ) -> impl Future<Output = Acquisition<Self::Lease>> + Send;
}

#[derive(Clone, Debug)]
pub enum Status {
    Connecting,
    WaitingForExitApproval,
    Configured,
    RoutingReady,
    Connected,
    Suspended(Failure),
    CleanupPending,
    Stopped,
    Failed(Failure),
}
#[derive(Debug, Default)]
pub struct Outcome {
    #[cfg(any(windows, test))]
    pub previous_dns_restored: bool,
    pub terminal: Option<Failure>,
    pub route: Option<RouteClosure>,
    pub io_workers_joined: bool,
    /// True only after the binary consumer received Close ACK and EOF.
    pub packet_lane_closed: bool,
    pub suspension: Option<Suspension>,
    pub io_worker_failed: bool,
    pub exclusion_released: bool,
    pub backend_finalized: bool,
    pub underlay_operation_retired: bool,
    pub session_closed: bool,
    pub operation_retired: bool,
    pub journal_finalized: bool,
    pub dropped_packets: u64,
}

#[must_use = "retain this original Provider and route owner until retry() reports complete"]
pub struct Cleanup<L, J> {
    provider: Arc<Client>,
    #[cfg(windows)]
    windows_provider: WindowsProviderBinding,
    intent: Intent,
    session: Option<String>,
    journal: Arc<J>,
    #[cfg(windows)]
    windows_completion: Option<(
        tokio::sync::oneshot::Receiver<WindowsPacketCompletion>,
        WindowsPacketAttempt,
    )>,
    lease: Option<L>,
    proof: Option<TransportExclusionGuard>,
    pub disconnect_intent: DisconnectIntent,
    pub outcome: Outcome,
}
impl<L: ClientNetworkLease, J: AdmissionJournal> Cleanup<L, J> {
    pub async fn retry(&mut self) -> bool {
        #[cfg(windows)]
        if let Some((pending, attempt)) = self.windows_completion.as_mut() {
            self.lease
                .as_ref()
                .expect("original packet lease retained")
                .stop_packets();
            let report =
                windows_packet_settlement::observed_completion(pending, || attempt.observed());
            let Some(report) = report else { return false };
            report.record(&mut self.outcome);
            self.windows_completion = None;
        }
        match settle_route(&mut self.lease, self.disconnect_intent).await {
            RouteStep::Absent => {}
            RouteStep::Suspended(result) => self.outcome.suspension = Some(result),
            RouteStep::DisableAttempt(result) => self.outcome.route = Some(result),
        }
        let network_closed = self.lease.is_none()
            || (self.disconnect_intent == DisconnectIntent::DisableRequested
                && self
                    .outcome
                    .route
                    .as_ref()
                    .is_some_and(RouteClosure::complete));
        #[cfg(windows)]
        if !self.outcome.operation_retired
            && self
                .windows_provider
                .verify_original(&self.provider)
                .await
                .is_err()
        {
            return false;
        }
        // Explicit Stop can request the original Provider's own cleanup even if
        // the packet channel lost its terminal receipt. That driver still requires
        // actual route/DNS removal before releasing any socket protection.
        if network_closed || self.disconnect_intent == DisconnectIntent::DisableRequested {
            let released = self.outcome.exclusion_released
                || match self.proof.as_mut() {
                    Some(proof) => matches!(proof.lifetime.release().await, Ok(true)),
                    None => true,
                };
            if released {
                self.outcome.exclusion_released = true;
            }
        }
        if self.outcome.exclusion_released {
            let released_proof = self
                .proof
                .as_ref()
                .and_then(ReleasedUnderlayProof::from_guard);
            let closure = match (self.lease.as_mut(), released_proof.as_ref()) {
                (Some(lease), Some(proof)) => lease.finish_after_exclusion(proof).await,
                _ => None,
            };
            let finalized =
                self.lease.is_none() || closure.as_ref().is_some_and(RouteClosure::complete);
            if let Some(closure) = closure {
                self.outcome.route = Some(closure);
            }
            if finalized {
                if self
                    .lease
                    .as_ref()
                    .is_some_and(ClientNetworkLease::lifecycle_failed)
                {
                    self.outcome.io_worker_failed = true;
                    if self.outcome.terminal.is_none()
                        || self.outcome.terminal == Some(Failure::Cancelled)
                    {
                        self.outcome.terminal = Some(Failure::Backend);
                    }
                }
                self.lease = None;
                self.outcome.backend_finalized = true;
            }
        }
        // Never discover/reconnect another Provider during cleanup. A failed pin stays pending.
        if !self.outcome.session_closed {
            if self.session.is_none() {
                match self
                    .provider
                    .session_operation(self.intent.operation.clone())
                    .await
                {
                    Ok(Some(session))
                        if !self
                            .intent
                            .request
                            .matches_session(self.provider.app_id(), &session) =>
                    {
                        return false;
                    }
                    Ok(Some(session)) => self.session = Some(session.id),
                    Ok(None) => {} // absence alone is NOT enough: retire the durable operation below
                    Err(_) => return false,
                }
            }
            if let Some(id) = self.session.as_ref()
                && self.provider.close_session(id).await.is_err()
            {
                return false;
            }
            self.outcome.session_closed = true;
        }
        // Preserve the terminal session proof until underlay retirement consumes
        // it. A suspended lease or unfinished helper cannot retire either ledger.
        if !self.outcome.exclusion_released || self.lease.is_some() {
            return false;
        }
        if !self.outcome.underlay_operation_retired {
            let retired = match self.proof.as_mut() {
                Some(proof) => matches!(proof.lifetime.retire_after_session().await, Ok(true)),
                None => true,
            };
            if !retired {
                return false;
            }
            self.proof = None;
            self.outcome.underlay_operation_retired = true;
        }
        if !self.outcome.operation_retired {
            if self
                .provider
                .retire_session_operations_through(
                    &self.intent.operation.namespace,
                    self.intent.operation.sequence,
                )
                .await
                .is_err()
            {
                // A delayed open may have won; query/close that same operation next time.
                self.outcome.session_closed = false;
                self.session = None;
                return false;
            }
            self.outcome.operation_retired = true;
        }
        if !self.outcome.journal_finalized {
            if self.journal.retired(&self.intent.operation).await.is_err() {
                return false;
            }
            self.outcome.journal_finalized = true;
        }
        if self.lease.is_none() && self.proof.is_none() {
            self.outcome.io_workers_joined
        } else {
            false
        } // suspended or incomplete route ownership must remain retained
    }
    pub async fn disable(&mut self) -> bool {
        self.disconnect_intent = DisconnectIntent::DisableRequested;
        self.retry().await
    }
}
#[must_use = "a suspended or incomplete route owner must remain retained until explicit disable or admitted resume"]
pub struct Completion<L, J> {
    pub cleanup: Cleanup<L, J>,
    pub complete: bool,
}

/// Lifecycle signals retained by the client owner through normal cleanup.
pub struct LifecycleSignals {
    pub user_stop: watch::Receiver<bool>,
    pub owner_revoked: watch::Receiver<Option<DisconnectIntent>>,
    pub status: watch::Sender<Status>,
}

/// Caller owns and joins this whole future. Request stop through watches; do not abort/drop it.
/// The selected backend requires ordinary system consent and actual Provider coverage.
pub async fn run<B: ClientRouteBackend, A: ExclusionAuthority, J: AdmissionJournal>(
    source: &Client,
    request: Request,
    journal: Arc<J>,
    mut authority: A,
    mut backend: B,
    signals: LifecycleSignals,
) -> Result<Completion<B::Lease, J>> {
    let LifecycleSignals {
        user_stop,
        owner_revoked,
        status,
    } = signals;
    request.validate()?;
    if revoked(&user_stop) || owner_stopped(&owner_revoked) {
        return Err(before_route_stop(&user_stop, &owner_revoked));
    }
    let provider = Arc::new(
        source
            .pin_provider_generation()
            .await
            .map_err(|_| Failure::Provider)?,
    );
    if !is_network_client_app(provider.app_id()) {
        return Err(Failure::Protocol);
    }
    let (account, _) = provider.identity().await.map_err(|_| Failure::Provider)?;
    if !account.eq_ignore_ascii_case(&request.own_account) {
        return Err(Failure::OwnerChanged);
    }
    #[cfg(not(windows))]
    let intent = {
        let binding = ProviderBinding {
            identity: provider
                .underlay_provider_identity()
                .await
                .map_err(|_| Failure::Provider)?,
            app_id: provider.app_id().to_owned(),
        };
        if !binding.valid_for(&request) {
            return Err(Failure::OwnerChanged);
        }
        journal.allocate_bound(&request, &binding).await?
    };
    #[cfg(windows)]
    let (intent, windows_provider) = {
        let binding = WindowsProviderBinding::read_pinned(&provider, &request).await?;
        if revoked(&user_stop) || owner_stopped(&owner_revoked) {
            return Err(before_route_stop(&user_stop, &owner_revoked));
        }
        let record = journal.allocate_windows_bound(&request, &binding).await?;
        // The durable owner keeps the original record if this validation or
        // re-observation fails. No session command has been dispatched yet.
        let intent = record.newly_allocated_intent(&request, &binding)?;
        (intent, binding)
    };
    let mut cleanup = Cleanup {
        provider: provider.clone(),
        #[cfg(windows)]
        windows_provider,
        intent,
        session: None,
        journal,
        #[cfg(windows)]
        windows_completion: None,
        lease: None,
        proof: None,
        disconnect_intent: DisconnectIntent::TransportLost,
        outcome: Outcome {
            io_workers_joined: true,
            ..Outcome::default()
        },
    };
    let _ = status.send_replace(Status::Connecting);
    let result = run_owned(
        &mut cleanup,
        &mut authority,
        &mut backend,
        user_stop.clone(),
        owner_revoked.clone(),
        &status,
    )
    .await;
    if disable_requested(&user_stop, &owner_revoked) {
        cleanup.disconnect_intent = DisconnectIntent::DisableRequested;
    }
    if let Err(error) = result {
        cleanup.outcome.terminal = Some(error);
    }
    let _ = status.send_replace(Status::CleanupPending);
    let mut complete = cleanup.retry().await;
    if cleanup.disconnect_intent != DisconnectIntent::DisableRequested
        && disable_requested(&user_stop, &owner_revoked)
    {
        complete = cleanup.disable().await; // Stop delivered during suspension/remote cleanup is still handled
    }
    let _ = status.send_replace(
        if !complete
            && cleanup.outcome.session_closed
            && cleanup.outcome.operation_retired
            && cleanup.outcome.journal_finalized
            && cleanup
                .outcome
                .suspension
                .as_ref()
                .is_some_and(Suspension::complete)
        {
            Status::Suspended(cleanup.outcome.terminal.unwrap_or(Failure::PeerChanged))
        } else if !complete {
            Status::CleanupPending
        } else if let Some(error) = cleanup
            .outcome
            .terminal
            .filter(|error| *error != Failure::Cancelled)
        {
            Status::Failed(error)
        } else {
            Status::Stopped
        },
    );
    Ok(Completion { cleanup, complete })
}

async fn run_owned<B: ClientRouteBackend, A: ExclusionAuthority, J: AdmissionJournal>(
    owner: &mut Cleanup<B::Lease, J>,
    authority: &mut A,
    backend: &mut B,
    user_stop: watch::Receiver<bool>,
    owner_revoked: watch::Receiver<Option<DisconnectIntent>>,
    status: &watch::Sender<Status>,
) -> Result<()> {
    #[cfg(windows)]
    {
        // From durable allocation onward the caller retains Cleanup, including
        // when the original Provider changes or Stop arrives before Register.
        owner
            .windows_provider
            .verify_original(&owner.provider)
            .await?;
        if revoked(&user_stop) || owner_stopped(&owner_revoked) {
            return Err(before_route_stop(&user_stop, &owner_revoked));
        }
    }
    owner
        .provider
        .register_app("Centeral Network", vec![PROTOCOL.into()])
        .await
        .map_err(|_| Failure::Provider)?;
    if revoked(&user_stop) || owner_stopped(&owner_revoked) {
        return Err(before_route_stop(&user_stop, &owner_revoked));
    }
    #[cfg(windows)]
    {
        // Recheck after the registration await and immediately before Open.
        owner
            .windows_provider
            .verify_original(&owner.provider)
            .await?;
        if revoked(&user_stop) || owner_stopped(&owner_revoked) {
            return Err(before_route_stop(&user_stop, &owner_revoked));
        }
    }
    if let Some(review) = owner.intent.request.system_dns.as_ref() {
        review
            .verify(&owner.provider, &owner.intent.request)
            .await?;
        if revoked(&user_stop) || owner_stopped(&owner_revoked) {
            return Err(before_route_stop(&user_stop, &owner_revoked));
        }
    }
    let session = owner
        .provider
        .open_session_idempotent(
            owner.intent.operation.clone(),
            owner.intent.request.target(),
            PROTOCOL,
            SessionTransport::Datagram,
            owner.intent.request.session_metadata(),
        )
        .await
        .map_err(|_| Failure::Provider)?;
    if !owner
        .intent
        .request
        .matches_session(owner.provider.app_id(), &session)
    {
        return Err(Failure::Protocol);
    }
    owner.session = Some(session.id.clone()); // retain the validated resource before the journal write
    owner
        .journal
        .session_returned(&owner.intent.operation, &session.id)
        .await?;
    let _ = status.send_replace(Status::WaitingForExitApproval);
    let mut cursor = 0;
    wait_open(
        &owner.provider,
        &session,
        &mut cursor,
        &user_stop,
        &owner_revoked,
    )
    .await?;
    let peer = owner
        .provider
        .session_peer(&session.id)
        .await
        .map_err(|_| Failure::Provider)?;
    if !owner.intent.request.matches(&peer, &session.id) {
        return Err(Failure::PeerChanged);
    }
    let mut negotiation = if let Some(review) = owner.intent.request.system_dns.as_ref() {
        review.verify_connection_generation(&owner.provider).await?;
        ClientNegotiation::new_system_dns(peer.clone(), owner.intent.request.access)
    } else {
        ClientNegotiation::new(peer.clone(), owner.intent.request.access)
    }
    .map_err(|_| Failure::Protocol)?;
    let network = negotiate_configuration(
        &owner.provider,
        &peer,
        &mut negotiation,
        &mut cursor,
        &user_stop,
        &owner_revoked,
    )
    .await?;
    if let Some(review) = owner.intent.request.system_dns.as_ref() {
        review.verify_network(&network)?;
        review.verify_connection_generation(&owner.provider).await?;
    }
    Codec::new(network.clone(), owner.intent.request.access)?; // Validate packet configuration before OS setup.
    let _ = status.send_replace(Status::Configured);
    let proof = match authority
        .protect(
            owner.provider.clone(),
            &peer,
            &network,
            &owner.intent.operation,
        )
        .await
    {
        Protection::Ready(proof) => proof,
        #[cfg(any(windows, test))]
        Protection::PreviousDnsRestored(original) => {
            owner.proof = Some(original);
            owner.outcome.previous_dns_restored = true;
            return Ok(());
        }
        Protection::Failed { failure, retained } => {
            owner.proof = retained;
            return Err(failure);
        }
    };
    let stop = StopContext {
        user: user_stop,
        owner: owner_revoked,
        exclusion: proof.revocation(),
    };
    owner.proof = Some(proof);
    let mut before_start_failure = if !owner
        .proof
        .as_ref()
        .expect("proof retained")
        .valid_for(&owner.provider, &peer)
    {
        Some(Failure::UnsupportedExclusion)
    } else if stop.requested() {
        Some(stop.failure())
    } else {
        revalidate(&owner.provider, &owner.intent.request, &peer)
            .await
            .err()
    };
    if before_start_failure.is_none() && stop.requested() {
        before_start_failure = Some(stop.failure());
    }
    // Successful protection may already have transferred the original helper child.
    // Always acquire its cleanup owner, even when validation forbids packet start.
    let acquire_stop = if before_start_failure.is_some() {
        stop.before_start_failure()
    } else {
        stop.clone()
    };
    match backend
        .acquire(
            &network,
            owner.proof.as_ref().expect("proof retained"),
            acquire_stop,
            Instant::now() + Duration::from_secs(30),
        )
        .await
    {
        Acquisition::Ready(lease) => owner.lease = Some(lease),
        Acquisition::Failed { failure, cleanup } => {
            owner.lease = cleanup;
            return Err(before_start_failure.unwrap_or(failure));
        }
    }
    if let Some(failure) = before_start_failure {
        owner.lease.as_ref().expect("lease retained").stop_packets();
        return Err(failure);
    }
    if stop.requested() {
        owner.lease.as_ref().expect("lease retained").stop_packets();
        return Err(stop.failure());
    }
    revalidate(&owner.provider, &owner.intent.request, &peer).await?;
    let _ = status.send_replace(Status::RoutingReady);
    confirm_ready(
        &owner.provider,
        &owner.intent.request,
        &peer,
        &mut negotiation,
        &mut cursor,
        stop.clone(),
    )
    .await?;
    revalidate(&owner.provider, &owner.intent.request, &peer).await?;
    if stop.requested() {
        return Err(stop.failure());
    }
    let codec = Codec::new(network, owner.intent.request.access)?;
    packet_io::pump(owner, &peer, negotiation, cursor, codec, stop, status).await
}

async fn revalidate(
    client: &Client,
    request: &Request,
    expected: &SessionPeerRecord,
) -> Result<()> {
    let (account, _) = client.identity().await.map_err(|_| Failure::Provider)?;
    if !account.eq_ignore_ascii_case(&request.own_account) {
        return Err(Failure::OwnerChanged);
    }
    let peer = client
        .session_peer(&expected.session_id)
        .await
        .map_err(|_| Failure::Provider)?;
    if peer != *expected || !request.matches(&peer, &expected.session_id) {
        return Err(Failure::PeerChanged);
    }
    if let Some(review) = request.system_dns.as_ref() {
        review.verify_connection_generation(client).await?;
    }
    Ok(())
}

async fn wait_open(
    client: &Client,
    initial: &SessionRecord,
    cursor: &mut u64,
    user: &watch::Receiver<bool>,
    owner: &watch::Receiver<Option<DisconnectIntent>>,
) -> Result<()> {
    let mut state = initial.status;
    let deadline = Instant::now() + Duration::from_secs(30);
    while state != SessionStatus::Open {
        if matches!(state, SessionStatus::Closed | SessionStatus::Rejected) {
            return Err(Failure::PeerChanged);
        }
        if revoked(user) || owner_stopped(owner) {
            return Err(before_route_stop(user, owner));
        }
        if Instant::now() >= deadline {
            return Err(Failure::HandshakeTimeout);
        }
        for record in client
            .wait_events(*cursor, 256, Duration::from_millis(100))
            .await
            .map_err(|_| Failure::Provider)?
        {
            *cursor = (*cursor).max(record.sequence);
            if let Event::SessionChanged(session) = record.event
                && session.id == initial.id
            {
                state = session.status;
            }
        }
    }
    Ok(())
}
async fn next_control(
    client: &Client,
    peer: &SessionPeerRecord,
    cursor: &mut u64,
) -> Result<Option<Control>> {
    let records = client
        .wait_events(*cursor, 256, Duration::from_millis(100))
        .await
        .map_err(|_| Failure::Provider)?;
    next_control_in_batch(records, peer, cursor)
}

// Commit only the consumed prefix. The next phase must still observe later
// controls, session closure, and packets following Established in this batch.
fn next_control_in_batch(
    records: impl IntoIterator<Item = EventRecord>,
    peer: &SessionPeerRecord,
    cursor: &mut u64,
) -> Result<Option<Control>> {
    let mut selected = None;
    for record in records {
        if selected.is_none() {
            *cursor = (*cursor).max(record.sequence);
        }
        match record.event {
            Event::SessionChanged(session)
                if session.id == peer.session_id && session.status != SessionStatus::Open =>
            {
                return Err(Failure::PeerChanged);
            }
            Event::SessionDatagram {
                session_id,
                payload,
            } if session_id == peer.session_id && payload.starts_with(b"CVPC\x01") => {
                // Preserve eager validation of closure/malformed controls across
                // the batch, but do not consume a later phase's valid events.
                let control = Control::decode(&payload).map_err(|_| Failure::Protocol)?;
                if selected.is_none() {
                    selected = Some(control);
                }
            }
            _ => {}
        }
    }
    Ok(selected)
}
async fn send_control(client: &Client, session: &str, control: Control) -> Result<()> {
    client
        .session_send_datagram(session, control.encode().map_err(|_| Failure::Protocol)?)
        .await
        .map_err(|_| Failure::Provider)
}
fn configuration_window(hello: &Control) -> Duration {
    Duration::from_secs(if matches!(hello, Control::HelloSystemDns { .. }) {
        120
    } else {
        20
    })
}
async fn negotiate_configuration(
    client: &Client,
    peer: &SessionPeerRecord,
    negotiation: &mut ClientNegotiation,
    cursor: &mut u64,
    user: &watch::Receiver<bool>,
    owner: &watch::Receiver<Option<DisconnectIntent>>,
) -> Result<ExitNetwork> {
    let hello = negotiation.hello();
    let system_dns = matches!(hello, Control::HelloSystemDns { .. });
    let mut next_send = Instant::now();
    let deadline = next_send + configuration_window(&hello);
    let exchange = async {
        while Instant::now() < deadline {
            if revoked(user) || owner_stopped(owner) {
                return Err(before_route_stop(user, owner));
            }
            if Instant::now() >= next_send {
                send_control(client, &peer.session_id, hello.clone()).await?;
                next_send = Instant::now() + Duration::from_millis(300);
            }
            if let Some(control) = next_control(client, peer, cursor).await? {
                if matches!(control, Control::Rejected { .. }) {
                    return Err(Failure::PeerChanged);
                }
                let actual = client
                    .session_peer(&peer.session_id)
                    .await
                    .map_err(|_| Failure::Provider)?;
                if system_dns && Instant::now() >= deadline {
                    return Err(Failure::HandshakeTimeout);
                }
                return negotiation
                    .accept_configuration(&actual, control)
                    .cloned()
                    .map_err(|_| Failure::Protocol);
            }
        }
        Err(Failure::HandshakeTimeout)
    };
    if system_dns {
        tokio::time::timeout_at(deadline, exchange)
            .await
            .map_err(|_| Failure::HandshakeTimeout)?
    } else {
        exchange.await
    }
}
async fn confirm_ready(
    client: &Client,
    request: &Request,
    peer: &SessionPeerRecord,
    negotiation: &mut ClientNegotiation,
    cursor: &mut u64,
    stop: StopContext,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut next_send = Instant::now();
    while Instant::now() < deadline {
        if stop.requested() {
            return Err(stop.failure());
        }
        if Instant::now() >= next_send {
            revalidate(client, request, peer).await?;
            if stop.requested() {
                return Err(stop.failure());
            }
            send_control(
                client,
                &peer.session_id,
                negotiation.ready().map_err(|_| Failure::Protocol)?,
            )
            .await?;
            next_send = Instant::now() + Duration::from_millis(300);
        }
        if let Some(control) = next_control(client, peer, cursor).await? {
            let actual = client
                .session_peer(&peer.session_id)
                .await
                .map_err(|_| Failure::Provider)?;
            if matches!(control, Control::Configured { .. }) {
                negotiation
                    .accept_configuration(&actual, control)
                    .map_err(|_| Failure::Protocol)?;
            } else {
                negotiation
                    .confirm_established(&actual, &control)
                    .map_err(|_| Failure::Protocol)?;
                return Ok(());
            }
        }
    }
    Err(Failure::HandshakeTimeout)
}

#[path = "client_packet_io.rs"]
mod packet_io;

fn terminal_after_join(terminal: Failure, worker_failed: bool) -> Failure {
    // Joined is a lifecycle fact, not a successful worker result. A simultaneous Stop must not
    // turn an observed worker panic/cancellation into the ordinary Stopped presentation.
    if worker_failed && terminal == Failure::Cancelled {
        Failure::Provider
    } else {
        terminal // preserve an already recorded non-cancellation failure as the primary cause
    }
}

/// Client packet validation is not a fabricated host exit grant. IPv6 uses the
/// negotiated bounded TCP/UDP/ICMPv6 profile; operational setup remains separate.
pub struct Codec {
    network: ExitNetwork,
    access: ExitDestinationPolicy,
}
impl Codec {
    pub fn new(network: ExitNetwork, access: ExitDestinationPolicy) -> Result<Self> {
        network.validate().map_err(|_| Failure::Protocol)?;
        if !allowed(
            network.ipv4,
            ExitDestinationPolicy::InternetAndPrivateNetworks,
        ) || network.validate_destination_policy(access).is_err()
        {
            return Err(Failure::Protocol);
        }
        Ok(Self { network, access })
    }
    pub fn encode(&self, packet: &[u8]) -> Result<Vec<u8>> {
        self.validate(packet, true)?;
        let mut frame = Vec::with_capacity(packet.len() + 8);
        frame.extend_from_slice(b"CVPN\x01\x00");
        frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        frame.extend_from_slice(packet);
        Ok(frame)
    }
    pub fn decode<'a>(&self, frame: &'a [u8]) -> Result<&'a [u8]> {
        if frame.len() < 8
            || &frame[..6] != b"CVPN\x01\x00"
            || usize::from(u16::from_be_bytes([frame[6], frame[7]])) != frame.len() - 8
        {
            return Err(Failure::Protocol);
        }
        self.validate(&frame[8..], false)?;
        Ok(&frame[8..])
    }
    fn validate(&self, packet: &[u8], outgoing: bool) -> Result<()> {
        if packet.len() < 20 || packet.len() > usize::from(self.network.mtu) {
            return Err(Failure::Protocol);
        }
        self.network
            .validate_packet_policy(
                packet,
                if outgoing {
                    centeral_sdk::vpn::PacketDirection::FromClient
                } else {
                    centeral_sdk::vpn::PacketDirection::ToClient
                },
                self.access,
            )
            .map_err(|error| match error {
                centeral_sdk::vpn::VpnError::Permission => Failure::PolicyDrop,
                _ => Failure::Protocol,
            })
    }
}
fn allowed(ip: Ipv4Addr, access: ExitDestinationPolicy) -> bool {
    let [a, b, c, d] = ip.octets();
    if a == 0
        || a >= 240
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        return false;
    }
    if access == ExitDestinationPolicy::InternetAndPrivateNetworks {
        return true;
    }
    if a == 192 && b == 0 && c == 0 {
        return matches!(d, 9 | 10);
    }
    !ip.is_private()
        && !ip.is_documentation()
        && !(a == 100 && (64..=127).contains(&b))
        && !(a == 198 && (18..=19).contains(&b))
}

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
#[path = "client-gui-authority.rs"]
pub mod gui_authority;

#[cfg(test)]
#[path = "client-closure-tests.rs"]
mod closure_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[test]
    fn joined_worker_failure_cannot_be_reported_as_a_successful_concurrent_stop() {
        assert_eq!(
            terminal_after_join(Failure::Cancelled, true),
            Failure::Provider
        );
        assert_eq!(
            terminal_after_join(Failure::Cancelled, false),
            Failure::Cancelled
        );
        assert_eq!(
            terminal_after_join(Failure::Backend, true),
            Failure::Backend
        );
        assert_eq!(
            terminal_after_join(Failure::PeerChanged, false),
            Failure::PeerChanged
        );
    }
    fn request() -> Request {
        Request {
            own_account: "aa".repeat(32),
            owner_epoch: 7,
            exit_account: "bb".repeat(32),
            exit_device: "device-one".into(),
            access: ExitDestinationPolicy::InternetOnly,
            system_dns: None,
        }
    }
    fn network() -> ExitNetwork {
        ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(100, 90, 0, 2),
            ipv6: None,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        }
    }
    fn control_peer() -> SessionPeerRecord {
        SessionPeerRecord {
            session_id: "control-session".into(),
            account_public_key: request().exit_account,
            device_id: request().exit_device,
            initiated_by_local: true,
        }
    }
    fn control_event(sequence: u64, peer: &SessionPeerRecord, control: Control) -> EventRecord {
        EventRecord {
            sequence,
            created_at: 0,
            event: Event::SessionDatagram {
                session_id: peer.session_id.clone(),
                payload: control.encode().unwrap(),
            },
        }
    }
    #[test]
    fn configuration_batch_preserves_later_rejection_for_next_phase() {
        let peer = control_peer();
        let configured = Control::Configured {
            nonce: "aa".repeat(16),
            network: network(),
            access: ExitDestinationPolicy::InternetOnly,
        };
        let rejected = Control::Rejected {
            nonce: "aa".repeat(16),
            reason: crate::negotiation::Rejection::Cancelled,
        };
        let events = vec![
            control_event(1, &peer, configured.clone()),
            control_event(2, &peer, rejected.clone()),
        ];
        let mut cursor = 0;
        assert_eq!(
            next_control_in_batch(events.clone(), &peer, &mut cursor),
            Ok(Some(configured))
        );
        assert_eq!(cursor, 1);
        let unread: Vec<_> = events
            .into_iter()
            .filter(|event| event.sequence > cursor)
            .collect();
        assert_eq!(
            next_control_in_batch(unread, &peer, &mut cursor),
            Ok(Some(rejected))
        );
        assert_eq!(cursor, 2);
    }
    #[test]
    fn established_batch_preserves_first_packet_for_packet_reader() {
        let peer = control_peer();
        let established = Control::Established {
            nonce: "aa".repeat(16),
        };
        let first_packet = frame(&packet([1, 1, 1, 1], [100, 90, 0, 2]));
        let events = vec![
            control_event(7, &peer, established.clone()),
            EventRecord {
                sequence: 8,
                created_at: 0,
                event: Event::SessionDatagram {
                    session_id: peer.session_id.clone(),
                    payload: first_packet.clone(),
                },
            },
        ];
        let mut cursor = 6;
        assert_eq!(
            next_control_in_batch(events.clone(), &peer, &mut cursor),
            Ok(Some(established))
        );
        assert_eq!(cursor, 7);
        let unread: Vec<_> = events
            .into_iter()
            .filter(|event| event.sequence > cursor)
            .collect();
        assert_eq!(unread.len(), 1);
        assert!(
            matches!(&unread[0].event, Event::SessionDatagram { payload, .. } if payload == &first_packet)
        );
    }
    #[test]
    fn configuration_batch_still_rejects_later_session_close_immediately() {
        let peer = control_peer();
        let system_hello =
            ClientNegotiation::new_system_dns(peer.clone(), ExitDestinationPolicy::InternetOnly)
                .unwrap()
                .hello();
        let direct_hello =
            ClientNegotiation::new(peer.clone(), ExitDestinationPolicy::InternetOnly)
                .unwrap()
                .hello();
        assert_eq!(
            configuration_window(&system_hello),
            Duration::from_secs(120)
        );
        assert_eq!(configuration_window(&direct_hello), Duration::from_secs(20));
        let configured = Control::Configured {
            nonce: "aa".repeat(16),
            network: network(),
            access: ExitDestinationPolicy::InternetOnly,
        };
        let events = vec![
            control_event(1, &peer, configured.clone()),
            EventRecord {
                sequence: 2,
                created_at: 0,
                event: Event::SessionChanged(SessionRecord {
                    id: peer.session_id.clone(),
                    owner_app: "com.smallthingz.centeral.network".into(),
                    target: request().target(),
                    protocol: PROTOCOL.into(),
                    transport: SessionTransport::Datagram,
                    status: SessionStatus::Closed,
                    metadata: BTreeMap::new(),
                    created_at: 0,
                }),
            },
        ];
        let mut cursor = 0;
        assert_eq!(
            next_control_in_batch(events, &peer, &mut cursor),
            Err(Failure::PeerChanged)
        );
        assert_eq!(cursor, 1);
    }
    fn packet(source: [u8; 4], destination: [u8; 4]) -> Vec<u8> {
        let mut bytes = vec![0; 24];
        bytes[0] = 0x45;
        bytes[3] = 24;
        bytes[8] = 64;
        bytes[9] = 17;
        bytes[12..16].copy_from_slice(&source);
        bytes[16..20].copy_from_slice(&destination);
        bytes
    }
    fn frame(packet: &[u8]) -> Vec<u8> {
        let mut bytes = b"CVPN\x01\x00".to_vec();
        bytes.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        bytes.extend_from_slice(packet);
        bytes
    }
    #[test]
    fn peer_match_never_accepts_a_different_device_or_direction() {
        let request = request();
        let mut peer = SessionPeerRecord {
            session_id: "one".into(),
            account_public_key: request.exit_account.clone(),
            device_id: request.exit_device.clone(),
            initiated_by_local: true,
        };
        assert!(request.matches(&peer, "one"));
        peer.device_id = "device-two".into();
        assert!(!request.matches(&peer, "one"));
        peer.device_id = request.exit_device.clone();
        peer.initiated_by_local = false;
        assert!(!request.matches(&peer, "one"));
    }
    #[test]
    fn exact_own_device_and_external_device_use_distinct_targets() {
        let mut request = request();
        assert!(matches!(request.target(), Target::AccountDevice { .. }));
        request.exit_account = request.own_account.clone();
        assert!(matches!(request.target(), Target::Device { .. }));
    }
    #[test]
    fn client_codec_does_not_invent_a_host_grant() {
        let codec = Codec::new(network(), ExitDestinationPolicy::InternetOnly).unwrap();
        let outgoing = packet([100, 90, 0, 2], [1, 1, 1, 1]);
        assert_eq!(codec.encode(&outgoing).unwrap(), frame(&outgoing));
        assert_eq!(
            codec.encode(&packet([100, 90, 0, 3], [1, 1, 1, 1])),
            Err(Failure::Protocol)
        );
        let incoming = packet([192, 168, 0, 1], [100, 90, 0, 2]);
        assert_eq!(codec.decode(&frame(&incoming)).unwrap(), incoming);
        assert_eq!(
            codec.decode(&frame(&packet([1, 1, 1, 1], [100, 90, 0, 3]))),
            Err(Failure::Protocol)
        );
    }
    #[test]
    fn reserved_ranges_stay_denied_and_anycast_exceptions_are_explicit() {
        for access in [
            ExitDestinationPolicy::InternetOnly,
            ExitDestinationPolicy::InternetAndPrivateNetworks,
        ] {
            assert!(!allowed(Ipv4Addr::new(0, 1, 2, 3), access));
            assert!(!allowed(Ipv4Addr::new(240, 1, 2, 3), access));
        }
        assert!(!allowed(
            Ipv4Addr::new(192, 0, 0, 8),
            ExitDestinationPolicy::InternetOnly
        ));
        assert!(allowed(
            Ipv4Addr::new(192, 0, 0, 9),
            ExitDestinationPolicy::InternetOnly
        ));
        assert!(allowed(
            Ipv4Addr::new(192, 0, 0, 10),
            ExitDestinationPolicy::InternetOnly
        ));
    }
    #[test]
    fn options_are_validated_even_on_fragmented_packets() {
        for access in [
            ExitDestinationPolicy::InternetOnly,
            ExitDestinationPolicy::InternetAndPrivateNetworks,
        ] {
            let codec = Codec::new(network(), access).unwrap();
            for kind in [131, 137] {
                let mut ip = packet([100, 90, 0, 2], [1, 1, 1, 1]);
                ip[0] = 0x46;
                ip[6] = 0x20;
                ip[20..24].copy_from_slice(&[kind, 3, 4, 0]);
                assert_eq!(codec.encode(&ip), Err(Failure::PolicyDrop));
                ip[21] = 9;
                assert_eq!(codec.encode(&ip), Err(Failure::Protocol));
            }
        }
    }
    #[test]
    fn private_dns_needs_private_access_and_ipv6_requires_explicit_negotiation() {
        let mut value = network();
        value.dns = vec![Ipv4Addr::new(192, 168, 0, 1).into()];
        assert!(Codec::new(value.clone(), ExitDestinationPolicy::InternetOnly).is_err());
        assert!(Codec::new(value, ExitDestinationPolicy::InternetAndPrivateNetworks).is_ok());
        let mut value = network();
        value.dns = vec!["2606:4700:4700::1111".parse().unwrap()];
        assert!(Codec::new(value.clone(), ExitDestinationPolicy::InternetOnly).is_err());
        value.ipv6 = Some("fd00::2".parse().unwrap());
        assert!(Codec::new(value, ExitDestinationPolicy::InternetOnly).is_ok());
    }
    #[test]
    fn negotiated_ipv6_codec_preserves_cvpn_frame_and_exact_return_owner() {
        let mut value = network();
        value.ipv6 = Some("fd00::2".parse().unwrap());
        let codec = Codec::new(value, ExitDestinationPolicy::InternetOnly).unwrap();
        let mut packet = vec![0; 48];
        packet[0] = 0x60;
        packet[5] = 8;
        packet[6] = 17;
        packet[45] = 8;
        packet[47] = 1;
        packet[8..24].copy_from_slice(&"fd00::2".parse::<std::net::Ipv6Addr>().unwrap().octets());
        packet[24..40].copy_from_slice(
            &"2606:4700:4700::1111"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets(),
        );
        let frame = codec.encode(&packet).unwrap();
        assert_eq!(&frame[..6], b"CVPN\x01\x00");
        assert_eq!(&frame[8..], packet);
        let mut reply = frame.clone();
        reply[8 + 8..8 + 24].copy_from_slice(&packet[24..40]);
        reply[8 + 24..8 + 40].copy_from_slice(&packet[8..24]);
        assert_eq!(codec.decode(&reply).unwrap(), &reply[8..]);
        reply[8 + 39] ^= 1;
        assert_eq!(codec.decode(&reply), Err(Failure::Protocol));
        assert_eq!(
            Codec::new(network(), ExitDestinationPolicy::InternetOnly)
                .unwrap()
                .encode(&packet),
            Err(Failure::Protocol)
        );
    }
    #[test]
    fn exclusion_loss_is_not_an_explicit_disable_request() {
        let (user_tx, user) = watch::channel(false);
        let (_owner_tx, owner) = watch::channel(None);
        let (proof_tx, exclusion) = watch::channel(false);
        let context = StopContext {
            user,
            owner,
            exclusion,
        };
        assert_eq!(context.reason(), None);
        proof_tx.send_replace(true);
        assert_eq!(context.reason(), Some(DisconnectIntent::TransportLost));
        user_tx.send_replace(true);
        assert_eq!(context.reason(), Some(DisconnectIntent::DisableRequested));
    }
    struct FakeLease {
        suspended: Arc<AtomicUsize>,
        disabled: Arc<AtomicUsize>,
        complete: bool,
    }
    impl ClientNetworkLease for FakeLease {
        fn stop_packets(&self) {}
        async fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
            std::future::pending().await
        }
        async fn send(&self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        async fn suspend_forwarding(&mut self) -> Suspension {
            self.suspended.fetch_add(1, Ordering::SeqCst);
            Suspension {
                packets_stopped: true,
                workers_joined: true,
                interception_retained: true,
                unreachable_defaults_active: true,
            }
        }
        async fn shutdown(&mut self) -> RouteClosure {
            self.disabled.fetch_add(1, Ordering::SeqCst);
            RouteClosure {
                packets_stopped: true,
                workers_joined: true,
                tun_closed: true,
                routes_restored: self.complete,
                dns_restored: self.complete,
            }
        }
        async fn finish_after_exclusion(
            &mut self,
            _: &ReleasedUnderlayProof,
        ) -> Option<RouteClosure> {
            // This mock only checks owner sequencing, never actual helper closure.
            self.complete.then_some(RouteClosure {
                packets_stopped: true,
                workers_joined: true,
                tun_closed: true,
                routes_restored: true,
                dns_restored: true,
            })
        }
        fn lifecycle_failed(&self) -> bool {
            false
        }
    }
    fn fake(complete: bool) -> (Option<FakeLease>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let suspended = Arc::new(AtomicUsize::new(0));
        let disabled = Arc::new(AtomicUsize::new(0));
        (
            Some(FakeLease {
                suspended: suspended.clone(),
                disabled: disabled.clone(),
                complete,
            }),
            suspended,
            disabled,
        )
    }
    #[tokio::test]
    async fn transport_loss_keeps_interception_owner_until_explicit_disable() {
        let (mut lease, suspended, disabled) = fake(true);
        assert!(
            matches!(settle_route(&mut lease,DisconnectIntent::TransportLost).await,RouteStep::Suspended(value) if value.complete())
        );
        assert!(lease.is_some());
        assert_eq!(suspended.load(Ordering::SeqCst), 1);
        assert_eq!(disabled.load(Ordering::SeqCst), 0);
        assert!(
            matches!(settle_route(&mut lease,DisconnectIntent::DisableRequested).await,RouteStep::DisableAttempt(value) if value.complete())
        );
        assert!(lease.is_some());
        assert_eq!(disabled.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn incomplete_disable_retains_original_backend_for_retry() {
        let (mut lease, _, disabled) = fake(false);
        assert!(
            matches!(settle_route(&mut lease,DisconnectIntent::DisableRequested).await,RouteStep::DisableAttempt(value) if !value.complete())
        );
        assert!(lease.is_some());
        lease.as_mut().unwrap().complete = true;
        assert!(
            matches!(settle_route(&mut lease,DisconnectIntent::DisableRequested).await,RouteStep::DisableAttempt(value) if value.complete())
        );
        assert!(lease.is_some());
        assert_eq!(disabled.load(Ordering::SeqCst), 2);
    }
    struct JournalProbe;
    impl AdmissionJournal for JournalProbe {
        async fn allocate(&self, _: &Request) -> Result<Intent> {
            // This compile-only witness must never fabricate durable admission.
            Err(Failure::Journal)
        }
        async fn session_returned(&self, _: &SessionOperationId, _: &str) -> Result<()> {
            Ok(())
        }
        async fn retired(&self, _: &SessionOperationId) -> Result<()> {
            Ok(())
        }
    }
    struct BackendProbe;
    impl ClientRouteBackend for BackendProbe {
        type Lease = FakeLease;
        async fn acquire(
            &mut self,
            _: &ExitNetwork,
            _: &TransportExclusionGuard,
            _: StopContext,
            _: Instant,
        ) -> Acquisition<FakeLease> {
            Acquisition::Failed {
                failure: Failure::Backend,
                cleanup: None,
            }
        }
    }
    #[test]
    fn complete_client_future_has_the_send_contract_required_by_the_desktop_owner() {
        fn assert_send<T: Send>(_: T) {}
        fn witness(client: &Client) {
            let (_user_tx, user) = watch::channel(false);
            let (_owner_tx, owner) = watch::channel(None);
            let (status, _status_rx) = watch::channel(Status::Connecting);
            assert_send(run(
                client,
                request(),
                Arc::new(JournalProbe),
                NoExactExclusion,
                BackendProbe,
                LifecycleSignals {
                    user_stop: user,
                    owner_revoked: owner,
                    status,
                },
            ));
        }
        // Compile-only witness: no Client is invented, no future is polled and no endpoint is opened.
        let _witness: fn(&Client) = witness;
    }
}

#[cfg(any(windows, test))]
#[path = "windows_client_packet_settlement.rs"]
mod windows_packet_settlement;

#[cfg(windows)]
#[path = "windows_admission_client.rs"]
pub mod windows_admission_client;

#[cfg(any(windows, test))]
#[path = "windows_client_recovery_scope.rs"]
pub(crate) mod windows_recovery_scope;

#[cfg(any(windows, test))]
#[path = "windows_connect_review.rs"]
mod windows_connect_review;
#[cfg(any(windows, test))]
pub use windows_connect_review::WindowsReviewedActivation;

#[cfg(all(test, not(windows)))]
#[path = "windows_connect_review_tests.rs"]
mod windows_connect_review_tests;

#[cfg(any(windows, test))]
#[path = "windows_verified_exclusion.rs"]
mod windows_verified_exclusion;
#[cfg(any(windows, test))]
pub use windows_verified_exclusion::retain_windows_operation;

#[cfg(all(test, windows))]
#[path = "windows_post_allocation_tests.rs"]
mod windows_post_allocation_tests;
