//! Actual Android FGS upload-only discovery and ingress pending owner.
//! Compiled on real Android, and Linux test harness only. No raw generic
//! route, account snapshot or broker operation under native state lock.
use super::android_upload_discovery::{
    MAX_AGE, NegotiatedPeer, OriginalPeerEvent, RouteStamp, denied,
};
use super::android_upload_only::{ActiveRoot, ActiveRootRegistry, CurrentRootObservation};
use super::android_upload_platform_review::ActualPlatformOwner;
use super::android_upload_reservations::{RequestedUploadTicket, RootPublicationError};
use super::*;
use centeral_sdk::{android_upload_only as wire, live_folder_upload as upload};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Instant;
type Result<T> = std::result::Result<T, String>;
const PENDING_LIMIT: usize = 32;
const NONCE_LIMIT: usize = 128;

pub(super) struct PendingHostQuery {
    event: OriginalPeerEvent,
    query: wire::DiscoveryQuery,
    candidates: Vec<Arc<ActiveRoot>>,
    owner: Arc<ActualPlatformOwner>,
    expires: Instant,
}
pub(super) struct PendingRequest {
    event: OriginalPeerEvent,
    record: SessionRecord,
    root: Arc<ActiveRoot>,
    expires: Instant,
}

pub(super) enum HostObservationWork {
    Discovery(PendingHostQuery),
    Requested(PendingRequest),
}
impl HostObservationWork {
    fn owner(&self) -> &Arc<ActualPlatformOwner> {
        match self {
            Self::Discovery(q) => &q.owner,
            Self::Requested(r) => r.root.original_owner(),
        }
    }
    fn expires(&self) -> Instant {
        match self {
            Self::Discovery(q) => q.expires,
            Self::Requested(r) => r.expires,
        }
    }
    /// Original exact draft IDs only, used by the retained FGS owner to
    /// query its actual signed MyFM grant; never grant/path or raw URI.
    pub(super) fn expectations(&self) -> Vec<super::android_upload_only::RootExpectation> {
        match self {
            Self::Discovery(q) => q.candidates.iter().map(|r| r.expectation()).collect(),
            Self::Requested(r) => vec![r.root.expectation()],
        }
    }
    pub(super) fn drafts(&self) -> Vec<&str> {
        match self {
            Self::Discovery(q) => q.candidates.iter().map(|r| r.original_draft()).collect(),
            Self::Requested(r) => vec![r.root.original_draft()],
        }
    }
}
struct QueueState {
    stopped: bool,
    items: VecDeque<HostObservationWork>,
    seen: VecDeque<(RouteStamp, String, Instant)>,
    requested_seen: VecDeque<(RouteStamp, SessionRecord, Instant)>,
}
pub(super) struct PendingIngress(SyncMutex<QueueState>);
impl PendingIngress {
    pub(super) fn is_drained(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|state| state.stopped && state.items.is_empty())
    }
    pub(super) fn new() -> Self {
        Self(SyncMutex::new(QueueState {
            stopped: false,
            items: VecDeque::new(),
            seen: VecDeque::new(),
            requested_seen: VecDeque::new(),
        }))
    }
    fn prune(state: &mut QueueState) {
        let now = Instant::now();
        // An expired query is only metadata and can time out. Original
        // Requested rows must be explicitly rejected by the retained actor;
        // no silent removal and no generic fallback.
        state.items.retain(|item| {
            matches!(item, HostObservationWork::Requested(_)) || item.expires() > now
        });
        state.seen.retain(|(_, _, expires)| *expires > now);
        // Original request IDs remain retained while their actual
        // generation is live; only actual durable marker or retired route
        // permits removal (performed under actual ServiceState at ingress).
    }
    /// Actual incoming query before any reply; FGS obtains independent current
    /// root observations outside ServiceState. Unknown/revoked roots are not
    /// exposed to the peer, and no generic catalog lookup occurs.
    pub(super) fn queue_query(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        roots: &ActiveRootRegistry,
        peer: [u8; 32],
        negotiated: &NegotiatedPeer,
        query: wire::DiscoveryQuery,
    ) -> Result<()> {
        query.validate().map_err(|_| denied())?;
        if !negotiated.current(service, state, peer) {
            return Err(denied());
        }
        let event = OriginalPeerEvent::capture(service, state, peer)?;
        let candidates = roots.peer_candidates(service, state, peer)?;
        let owner = candidates
            .first()
            .ok_or_else(denied)?
            .original_owner()
            .clone();
        if candidates
            .iter()
            .any(|root| !Arc::ptr_eq(root.original_owner(), &owner))
        {
            return Err(denied());
        }
        let mut pending = self.0.lock().map_err(|_| denied())?;
        Self::prune(&mut pending);
        if pending.stopped
            || pending.items.len() >= PENDING_LIMIT
            || pending.seen.len() >= NONCE_LIMIT
            || pending
                .seen
                .iter()
                .any(|(route, nonce, _)| route == event.route() && nonce == &query.nonce)
        {
            return Err(denied());
        }
        let expires = Instant::now() + MAX_AGE;
        pending
            .seen
            .push_back((event.route().clone(), query.nonce.clone(), expires));
        pending
            .items
            .push_back(HostObservationWork::Discovery(PendingHostQuery {
                event,
                query,
                candidates,
                owner,
                expires,
            }));
        Ok(())
    }
    /// Exact reserved namespace is intercepted before generic insertion.
    /// A pending request carries no external authority/effect; only a current
    /// FGS observation may create its durable native marker and lease attempt.
    pub(super) fn queue_requested(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        roots: &ActiveRootRegistry,
        peer: [u8; 32],
        negotiated: &NegotiatedPeer,
        record: &SessionRecord,
    ) -> Result<()> {
        if !negotiated.current(service, state, peer)
            || !super::android_upload_reservations::blocks_request(state, wire::APP, record)
            || record.owner_app != wire::APP
            || record.protocol != upload::PROTOCOL
            || record.status != SessionStatus::Requested
        {
            return Err(denied());
        }
        if let Some(exact) = super::android_upload_reservations::dedicated_request_replay(
            service, state, peer, record,
        ) {
            return if exact { Ok(()) } else { Err(denied()) };
        }
        let event = OriginalPeerEvent::capture(service, state, peer)?;
        let mut matches = roots
            .peer_candidates(service, state, peer)?
            .into_iter()
            .filter(|root| {
                let scope = root.original_scope();
                record.metadata.get("centeral.live_folder.export_id") == Some(&scope.export)
                    && record
                        .metadata
                        .get("centeral.live_folder.export_revision")
                        .is_some_and(|v| v == &scope.revision.to_string())
            });
        let root = matches.next().ok_or_else(denied)?;
        if matches.next().is_some() {
            return Err(denied());
        }
        let mut pending = self.0.lock().map_err(|_| denied())?;
        Self::prune(&mut pending);
        pending.requested_seen.retain(|(route, row, _)| {
            route.current(service, state)
                && super::android_upload_reservations::dedicated_request_replay(
                    service, state, route.peer, row,
                )
                .is_none()
        });
        if pending.stopped {
            return Err(denied());
        }
        if let Some((route, original, _)) = pending
            .requested_seen
            .iter()
            .find(|(_, r, _)| r.id == record.id)
        {
            // An exact duplicate from the original authenticated generation
            // is consumed without another observation or re-admission;
            // substituted identity/generation is rejected by the caller.
            return if route == event.route()
                && CenteralService::same_live_session_request(original, record)
            {
                Ok(())
            } else {
                Err(denied())
            };
        }
        if pending.items.len() >= PENDING_LIMIT || pending.requested_seen.len() >= NONCE_LIMIT {
            return Err(denied());
        }
        let expires = Instant::now() + MAX_AGE;
        pending
            .requested_seen
            .push_back((event.route().clone(), record.clone(), expires));
        pending
            .items
            .push_back(HostObservationWork::Requested(PendingRequest {
                event,
                record: record.clone(),
                root,
                expires,
            }));
        Ok(())
    }
    /// The original retained FGS owner may exclusively take its own work.
    /// Work consumption is one-use; dropped/expired requests never become
    /// generic data. Any native durable debt is retired by original actor.
    pub(super) fn take(
        &self,
        owner: &Arc<ActualPlatformOwner>,
    ) -> Result<Option<HostObservationWork>> {
        let mut pending = self.0.lock().map_err(|_| denied())?;
        Self::prune(&mut pending);
        if pending.stopped {
            return Err(denied());
        }
        let Some(index) = pending
            .items
            .iter()
            .position(|item| Arc::ptr_eq(item.owner(), owner))
        else {
            return Ok(None);
        };
        Ok(pending.items.remove(index))
    }
    fn drain_requests(
        state: &mut QueueState,
        mut select: impl FnMut(&HostObservationWork) -> bool,
    ) -> Vec<PendingRequest> {
        let mut retained = VecDeque::new();
        let mut rejected = Vec::new();
        while let Some(item) = state.items.pop_front() {
            if select(&item) {
                if let HostObservationWork::Requested(request) = item {
                    rejected.push(request);
                }
            } else {
                retained.push_back(item);
            }
        }
        state.items = retained;
        rejected
    }
    /// Caller must settle every returned original rejection outside lock.
    /// No arbitrary timeout eviction or substitution of a newer peer route.
    pub(super) fn expire(&self) -> Result<Vec<PendingRequest>> {
        let mut pending = self.0.lock().map_err(|_| denied())?;
        let now = Instant::now();
        Ok(Self::drain_requests(&mut pending, |item| {
            item.expires() <= now
        }))
    }
    pub(super) fn retire_owner(
        &self,
        owner: &Arc<ActualPlatformOwner>,
    ) -> Result<Vec<PendingRequest>> {
        let mut pending = self.0.lock().map_err(|_| denied())?;
        Ok(Self::drain_requests(&mut pending, |item| {
            Arc::ptr_eq(item.owner(), owner)
        }))
    }
    pub(super) fn retire_root(&self, draft: &str) -> Result<Vec<PendingRequest>> {
        let mut pending = self.0.lock().map_err(|_| denied())?;
        Ok(Self::drain_requests(&mut pending, |item| {
            item.drafts().contains(&draft)
        }))
    }
    pub(super) fn stop(&self) -> Result<Vec<PendingRequest>> {
        let mut pending = self.0.lock().map_err(|_| denied())?;
        pending.stopped = true;
        Ok(Self::drain_requests(&mut pending, |_| true))
    }
}
impl PendingRequest {
    /// Actual signed observation obtained outside lock, then final exact
    /// native event/route/owner recheck and durable original marker. This
    /// never opens the session or makes a file effect.
    pub(super) fn admit(
        self,
        service: &CenteralService,
        state: &mut ServiceState,
        observed: &CurrentRootObservation,
    ) -> std::result::Result<AdmittedRequest, RejectedPending> {
        let result = if self.expires <= Instant::now() {
            Err(RootPublicationError::Denied)
        } else {
            self.event
                .checked_service(service, state)
                .map_err(|_| RootPublicationError::Denied)
                .and_then(|event| {
                    self.root.persist_requested(
                        &event,
                        state,
                        observed,
                        self.event.route().peer,
                        &self.record,
                    )
                })
        };
        match result {
            Ok(ticket) => Ok(AdmittedRequest {
                root: self.root,
                ticket,
            }),
            Err(error) => Err(RejectedPending {
                original: self,
                error,
            }),
        }
    }
    pub(super) async fn reject(self, service: &CenteralService) {
        let event = {
            let state = service.state.lock().await;
            self.event.checked_service(service, &state).ok()
        };
        if let Some(event) = event {
            super::android_upload_reservations::reject_reserved_request(
                &event,
                self.event.route().peer,
                wire::APP,
                &self.record,
            )
            .await;
        }
        // If original connection retired there is no replacement send.
        // Any committed marker remains exact durable cleanup debt.
    }
}
pub(super) struct AdmittedRequest {
    pub(super) root: Arc<ActiveRoot>,
    pub(super) ticket: RequestedUploadTicket,
}
pub(super) struct RejectedPending {
    pub(super) original: PendingRequest,
    pub(super) error: RootPublicationError,
}

/// Exact native observation work result. Signed broker results never enter
/// account state or ordinary catalog. Missing observations yield no offer.
pub(super) struct PreparedDiscoveryReply {
    original: PendingHostQuery,
    observations: Vec<(String, CurrentRootObservation)>,
    reply: wire::DiscoveryReply,
}
impl PendingHostQuery {
    fn checked_offers(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        observations: &[(String, CurrentRootObservation)],
    ) -> Result<Vec<wire::Offer>> {
        if self.expires <= Instant::now() {
            return Err(denied());
        }
        let event = self.event.checked_service(service, state)?;
        if self
            .candidates
            .iter()
            .any(|root| !root.native_candidate_current(&event, state, self.event.route().peer))
        {
            return Err(denied());
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut offers = Vec::new();
        for (draft, observed) in observations {
            if !seen.insert(draft) || !Arc::ptr_eq(&observed.owner, &self.owner) {
                return Err(denied());
            }
            let root = self
                .candidates
                .iter()
                .find(|root| root.original_draft() == draft)
                .ok_or_else(denied)?;
            // Never publish an offer from merely prior native metadata.
            offers.push(root.offer_for(&event, state, observed, self.event.route().peer)?);
        }
        offers.sort_by(|a, b| a.scope.export.cmp(&b.scope.export));
        Ok(offers)
    }
    pub(super) fn prepare(
        self,
        service: &CenteralService,
        state: &ServiceState,
        observations: Vec<(String, CurrentRootObservation)>,
    ) -> Result<PreparedDiscoveryReply> {
        let gate = self.candidates.first().ok_or_else(denied)?.original_gate();
        let _guard = gate.lock().map_err(|_| denied())?;
        let offers = self.checked_offers(service, state, &observations)?;
        let reply = wire::DiscoveryReply {
            version: self.query.version,
            nonce: self.query.nonce.clone(),
            offers,
        };
        reply
            .validate_for(
                &self.query,
                &self.event.route().account,
                &hex::encode(self.event.route().peer),
                &self.event.route().local_device,
            )
            .map_err(|_| denied())?;
        Ok(PreparedDiscoveryReply {
            original: self,
            observations,
            reply,
        })
    }
}
impl PreparedDiscoveryReply {
    /// Actual network serialization is outside state/owner gates, then commit
    /// exact original queue under state -> original FGS gate, and recheck
    /// every current native/signed observation before commit. This private
    /// method is only used by the dedicated encrypted peer frame handler.
    pub(super) async fn send(self, service: &CenteralService) -> Result<()> {
        let peer = self.original.event.route().peer;
        let generation = self.original.event.route().generation;
        let frame = PeerFrame::AndroidUploadOnlyDiscoveryReplyV1 {
            reply: self.reply.clone(),
        };
        let (bytes, _serialized) = service
            .serialize_peer_value(
                &frame,
                "Original upload-only discovery reply exceeds peer frame",
            )
            .await?;
        let network = service.network.as_ref().ok_or_else(denied)?;
        let reservation = network
            .reserve_shared(peer, Some(generation), bytes)
            .await
            .map_err(|_| denied())?;
        let pending = {
            let state = service.state.lock().await;
            let gate = self
                .original
                .candidates
                .first()
                .ok_or_else(denied)?
                .original_gate();
            let _guard = gate.lock().map_err(|_| denied())?;
            if self
                .original
                .checked_offers(service, &state, &self.observations)?
                != self.reply.offers
            {
                return Err(denied());
            }
            reservation.commit().map_err(|_| denied())?
        };
        pending.wait().await.map_err(|_| denied())
    }
}

/// One original FGS upload host endpoint. Native runtime retains this same
/// owner for discovery/Requested ingress; no second account/FGS actor can
/// adopt its root, pending request or typed operation. Actual root/session
/// actor activation is a separate lifecycle gate, not a public constructor.
pub(super) struct NativeHostEndpoint {
    owner: Arc<ActualPlatformOwner>,
    roots: ActiveRootRegistry,
    ingress: PendingIngress,
    stopped: std::sync::atomic::AtomicBool,
    wake: tokio::sync::Notify,
    sessions:
        SyncMutex<BTreeMap<String, Arc<super::android_upload_session_owner::NativeSessionOwner>>>,
}
impl NativeHostEndpoint {
    pub(super) fn for_original(owner: Arc<ActualPlatformOwner>) -> Self {
        Self {
            owner,
            roots: ActiveRootRegistry::new(),
            ingress: PendingIngress::new(),
            stopped: std::sync::atomic::AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
            sessions: SyncMutex::new(BTreeMap::new()),
        }
    }
    pub(super) fn retain_session(
        &self,
        owner: &Arc<ActualPlatformOwner>,
        original: AdmittedRequest,
    ) -> Result<Arc<super::android_upload_session_owner::NativeSessionOwner>> {
        if !Arc::ptr_eq(owner, &self.owner) || !Arc::ptr_eq(owner, original.root.original_owner()) {
            return Err(denied());
        }
        let session = super::android_upload_session_owner::NativeSessionOwner::new(original);
        let mut sessions = self.sessions.lock().map_err(|_| denied())?;
        if sessions.len() >= MAX_DURABLE_SESSIONS || sessions.contains_key(session.id()) {
            return Err(denied());
        }
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            session.retire();
        }
        sessions.insert(session.id().into(), session.clone());
        self.wake.notify_one();
        Ok(session)
    }
    pub(super) fn session_by_attempt(
        &self,
        owner: &Arc<ActualPlatformOwner>,
        attempt: &str,
    ) -> Result<Arc<super::android_upload_session_owner::NativeSessionOwner>> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        let sessions = self.sessions.lock().map_err(|_| denied())?;
        sessions
            .values()
            .find(|session| session.attempt() == attempt)
            .cloned()
            .ok_or_else(denied)
    }
    pub(super) fn poll_session(
        &self,
        owner: &Arc<ActualPlatformOwner>,
    ) -> Result<Option<super::android_upload_session_owner::AndroidUploadSessionEvent>> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        let sessions = self.sessions.lock().map_err(|_| denied())?;
        for session in sessions.values() {
            if let Some(event) = session.poll()? {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }
    pub(super) fn notifier(&self) -> &tokio::sync::Notify {
        &self.wake
    }
    pub(super) fn receive(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        id: &str,
        peer: [u8; 32],
        payload: &[u8],
        datagram: bool,
    ) {
        let session = self
            .sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(id).cloned());
        if let Some(session) = session {
            if datagram || session.receive(service, state, peer, payload).is_err() {
                session.retire();
            }
            self.wake.notify_one();
        }
    }
    pub(super) fn peer_state(
        &self,
        service: &CenteralService,
        id: &str,
        peer: [u8; 32],
        status: SessionStatus,
    ) {
        if !matches!(status, SessionStatus::Closed | SessionStatus::Rejected) {
            return;
        }
        let session = self
            .sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(id).cloned());
        if let Some(session) = session {
            if session.matches_original_event(service, peer) {
                session.retire();
                self.wake.notify_one();
            }
        }
    }
    pub(super) fn forget_peer(&self, peer: [u8; 32]) {
        if let Ok(sessions) = self.sessions.lock() {
            for session in sessions.values() {
                if session.original_peer_is(peer) {
                    session.retire();
                }
            }
        }
    }
    pub(super) fn stop_native_admission(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.wake.notify_waiters();
        if let Ok(sessions) = self.sessions.lock() {
            for session in sessions.values() {
                session.retire();
            }
        }
    }
    pub(super) fn require_settled(&self, state: &ServiceState) -> Result<()> {
        if !self.ingress.is_drained()
            || !self.stopped.load(std::sync::atomic::Ordering::Acquire)
            || !self.all_sessions_joined()
            || !self.roots.all_original_sessions_joined(state)
        {
            return Err(denied());
        }
        Ok(())
    }
    pub(super) fn session_settlement_status(
        &self,
        state: &ServiceState,
        owner: &Arc<ActualPlatformOwner>,
        attempt: &str,
    ) -> Result<Option<super::android_upload_only::SessionSettlementReceipt>> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        let session = self
            .sessions
            .lock()
            .map_err(|_| denied())?
            .values()
            .find(|session| session.attempt() == attempt)
            .cloned();
        if session.is_some_and(|session| !session.fully_joined()) {
            return Ok(None);
        }
        self.roots.session_settlement_status(state, owner, attempt)
    }
    pub(super) fn acknowledge_session_settlement(
        &self,
        state: &ServiceState,
        owner: &Arc<ActualPlatformOwner>,
        exact: &super::android_upload_only::SessionSettlementReceipt,
    ) -> Result<()> {
        if self
            .session_settlement_status(state, owner, &exact.attempt)?
            .as_ref()
            != Some(exact)
        {
            return Err(denied());
        }
        let mut sessions = self.sessions.lock().map_err(|_| denied())?;
        if let Some(session) = sessions.get(&exact.session) {
            if session.attempt() != exact.attempt || !session.fully_joined() {
                return Err(denied());
            }
            sessions.remove(&exact.session);
        }
        Ok(())
    }
    pub(super) fn all_sessions_joined(&self) -> bool {
        self.sessions
            .lock()
            .is_ok_and(|sessions| sessions.values().all(|session| session.fully_joined()))
    }
    pub(super) async fn retire_sessions(
        &self,
        service: &CenteralService,
        owner: &Arc<ActualPlatformOwner>,
        draft: Option<&str>,
    ) -> Result<()> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| denied())?
            .values()
            .filter(|session| draft.is_none_or(|draft| session.expectation().draft == draft))
            .cloned()
            .collect::<Vec<_>>();
        for session in sessions {
            if session.fully_joined() {
                continue;
            }
            session.retire();
            // Only actual native never-admitted Open can settle locally.
            // All dispatched attempts remain original external cleanup debt.
            let _ = session.retire_never_dispatched(service).await?;
        }
        Ok(())
    }
    pub(super) fn roots(&self, owner: &Arc<ActualPlatformOwner>) -> Result<&ActiveRootRegistry> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        Ok(&self.roots)
    }
    pub(super) fn queue_query(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        capability: &NegotiatedPeer,
        query: wire::DiscoveryQuery,
    ) -> Result<()> {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return Err(denied());
        }
        let result = self
            .ingress
            .queue_query(service, state, &self.roots, peer, capability, query);
        if result.is_ok() {
            self.wake.notify_one();
        }
        result
    }
    pub(super) fn queue_requested(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        capability: &NegotiatedPeer,
        row: &SessionRecord,
    ) -> Result<()> {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return Err(denied());
        }
        let result =
            self.ingress
                .queue_requested(service, state, &self.roots, peer, capability, row);
        if result.is_ok() {
            self.wake.notify_one();
        }
        result
    }
    pub(super) fn take_work(
        &self,
        owner: &Arc<ActualPlatformOwner>,
    ) -> Result<Option<HostObservationWork>> {
        if !Arc::ptr_eq(owner, &self.owner)
            || self.stopped.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(denied());
        }
        self.ingress.take(owner)
    }
    /// Actual expiry/revoke owner drains must settle original rejection
    /// outside state/FGS/Binder locks. No new root authority is created.
    pub(super) async fn expire_pending(&self, service: &CenteralService) -> Result<()> {
        for request in self.ingress.expire()? {
            request.reject(service).await;
        }
        Ok(())
    }
    pub(super) async fn retire_root_pending(
        &self,
        service: &CenteralService,
        owner: &Arc<ActualPlatformOwner>,
        draft: &str,
    ) -> Result<()> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        for request in self.ingress.retire_root(draft)? {
            request.reject(service).await;
        }
        self.retire_sessions(service, owner, Some(draft)).await
    }
    pub(super) async fn stop_pending(
        &self,
        service: &CenteralService,
        owner: &Arc<ActualPlatformOwner>,
    ) -> Result<()> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(denied());
        }
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        for request in self.ingress.stop()? {
            request.reject(service).await;
        }
        self.retire_sessions(service, owner, None).await?;
        // This is only ingress stop; root withdrawal and actual retained
        // worker/queue/broker settlement remain separate original obligations.
        Ok(())
    }
}
