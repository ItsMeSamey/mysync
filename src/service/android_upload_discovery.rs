//! Held native upload-only selected-peer discovery and pending ingress.
//! Actual encrypted peer event and original FGS owner are required. No
//! Android/raw generic endpoint registration, no account-state projection.
use super::*;
use centeral_sdk::{
    android_upload_only as wire, app_unregister::AppRegistrationBinding,
    live_folder_upload as upload,
};
use std::time::{Duration, Instant};

pub(super) const MAX_AGE: Duration = Duration::from_secs(30);

type Result<T> = std::result::Result<T, String>;
pub(super) fn denied() -> String {
    "Original upload-only peer/owner unavailable".into()
}

/// Captured only in actual authenticated native event processing. No raw
/// caller JSON, no path, and no service Arc cycle in the pending queue.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct RouteStamp {
    pub(super) peer: [u8; 32],
    pub(super) generation: u64,
    pub(super) account: String,
    pub(super) local_device: String,
    pub(super) service_instance: String,
    pub(super) pairing_epoch: String,
    pub(super) peer_added_at: u64,
    pub(super) registration: AppRegistrationBinding,
}
impl RouteStamp {
    pub(super) fn capture(
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
    ) -> Result<Self> {
        let route = service.own_device_route(state, peer).ok_or_else(denied)?;
        let device = state
            .devices
            .iter()
            .find(|device| device.id == hex::encode(peer) && !device.current && !device.revoked)
            .ok_or_else(denied)?;
        let registration = service
            .app_registration_binding(state, wire::APP)
            .map_err(|_| denied())?
            .ok_or_else(denied)?;
        if route.account != state.local_public_key
            || !CenteralService::app_accepts_protocol(state, wire::APP, upload::PROTOCOL)
        {
            return Err(denied());
        }
        Ok(Self {
            peer,
            generation: route.generation,
            account: route.account,
            local_device: state.current_device_id.clone(),
            service_instance: service.persistent_forward_instance.clone(),
            pairing_epoch: state.pairing_owner_generation.clone(),
            peer_added_at: device.added_at,
            registration,
        })
    }
    pub(super) fn current(&self, service: &CenteralService, state: &ServiceState) -> bool {
        Self::capture(service, state, self.peer).is_ok_and(|current| current == *self)
    }
}
pub(super) struct OriginalPeerEvent {
    route: RouteStamp,
}
impl OriginalPeerEvent {
    pub(super) fn route(&self) -> &RouteStamp {
        &self.route
    }
    pub(super) fn capture(
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
    ) -> Result<Self> {
        let route = RouteStamp::capture(service, state, peer)?;
        if service.peer_event_generation != Some((peer, route.generation)) {
            return Err(denied());
        }
        Ok(Self { route })
    }
    /// Rebind only a private captured authenticated event to the exact current
    /// native instance/transport, never accept a caller-supplied generation.
    pub(super) fn checked_service(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<CenteralService> {
        if !self.route.current(service, state) {
            return Err(denied());
        }
        let mut event = service.clone();
        event.peer_event_generation = Some((self.route.peer, self.route.generation));
        Ok(event)
    }
}

/// Capability observed from actual authenticated Hello only, not a locally
/// claimed supported flag. Capture transport before app registration might
/// exist; actual query separately requires/pins current app registration.
pub(super) struct NegotiatedPeer {
    peer: [u8; 32],
    generation: u64,
    account: String,
    local_device: String,
    service_instance: String,
    pairing_epoch: String,
    peer_added_at: u64,
}
impl NegotiatedPeer {
    pub(super) fn from_authenticated_hello(
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        typed_supported: bool,
    ) -> Result<Self> {
        if !typed_supported {
            return Err(denied());
        }
        let route = service.own_device_route(state, peer).ok_or_else(denied)?;
        let device = state
            .devices
            .iter()
            .find(|d| d.id == hex::encode(peer) && !d.current && !d.revoked)
            .ok_or_else(denied)?;
        if route.account != state.local_public_key
            || service.peer_event_generation != Some((peer, route.generation))
        {
            return Err(denied());
        }
        Ok(Self {
            peer,
            generation: route.generation,
            account: route.account,
            local_device: state.current_device_id.clone(),
            service_instance: service.persistent_forward_instance.clone(),
            pairing_epoch: state.pairing_owner_generation.clone(),
            peer_added_at: device.added_at,
        })
    }
    pub(super) fn current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
    ) -> bool {
        self.peer == peer
            && self.account == state.local_public_key
            && self.local_device == state.current_device_id
            && self.service_instance == service.persistent_forward_instance
            && self.pairing_epoch == state.pairing_owner_generation
            && service
                .own_device_route(state, peer)
                .is_some_and(|r| r.account == self.account && r.generation == self.generation)
            && state.devices.iter().any(|d| {
                d.id == hex::encode(peer)
                    && !d.current
                    && !d.revoked
                    && d.added_at == self.peer_added_at
            })
    }
}
/// Original local discovery, one response only. Native caller creates it
/// using its own authenticated registration and peer capability; no offer
/// can define the current account/device or selected peer.
pub(super) struct RequesterQuery {
    route: RouteStamp,
    query: wire::DiscoveryQuery,
    expires: Instant,
}
impl RequesterQuery {
    pub(super) fn begin(
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        negotiated: &NegotiatedPeer,
    ) -> Result<Self> {
        if !negotiated.current(service, state, peer) {
            return Err(denied());
        }
        Ok(Self {
            route: RouteStamp::capture(service, state, peer)?,
            query: wire::DiscoveryQuery {
                version: wire::DISCOVERY_VERSION,
                nonce: hex::encode(rand::random::<[u8; 32]>()),
            },
            expires: Instant::now() + MAX_AGE,
        })
    }
    pub(super) fn query(&self) -> &wire::DiscoveryQuery {
        &self.query
    }
    pub(super) fn complete(
        self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        reply: wire::DiscoveryReply,
    ) -> Result<Vec<wire::Offer>> {
        let event = OriginalPeerEvent::capture(service, state, peer)?;
        if self.expires <= Instant::now() || event.route != self.route {
            return Err(denied());
        }
        reply
            .validate_for(
                &self.query,
                &self.route.account,
                &self.route.local_device,
                &hex::encode(peer),
            )
            .map_err(|_| denied())?;
        Ok(reply.offers)
    }
}

/// Shared native requester capability and one-shot pending replies. No
/// account-state publication; each request binds an actual route generation,
/// local registration and exact selected device. Dropping a local request
/// retires only its own nonce/response.
struct PendingReply {
    query: RequesterQuery,
    result: tokio::sync::oneshot::Sender<Result<Vec<wire::Offer>>>,
}
pub(super) struct OpenSelection {
    pub(super) route: RouteStamp,
    pub(super) offer: wire::Offer,
    expires: Instant,
}
impl OpenSelection {
    pub(super) fn current(&self, service: &CenteralService, state: &ServiceState) -> bool {
        self.expires > Instant::now() && self.route.current(service, state)
    }
}
struct OutgoingAttempt {
    route: RouteStamp,
    operation: centeral_sdk::protocol::SessionOperationId,
    session: SessionRecord,
}
#[derive(Default)]
struct RuntimeState {
    stopped: bool,
    capabilities: std::collections::BTreeMap<[u8; 32], NegotiatedPeer>,
    requests: std::collections::BTreeMap<String, PendingReply>,
    selections: std::collections::BTreeMap<String, OpenSelection>,
    outgoing: std::collections::BTreeMap<String, OutgoingAttempt>,
}
#[derive(Default)]
pub(super) struct Runtime(std::sync::Mutex<RuntimeState>);
struct QueryOwner {
    runtime: std::sync::Arc<Runtime>,
    nonce: String,
}
impl Drop for QueryOwner {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.runtime.0.lock() {
            inner.requests.remove(&self.nonce);
        }
    }
}
impl Runtime {
    pub(super) fn authenticated_hello(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        supported: bool,
    ) {
        if let Ok(mut inner) = self.0.lock() {
            if inner.stopped {
                return;
            }
            inner.capabilities.remove(&peer);
            if let Ok(capability) =
                NegotiatedPeer::from_authenticated_hello(service, state, peer, supported)
            {
                inner.capabilities.insert(peer, capability);
            }
        }
    }
    pub(super) fn forget_peer(&self, peer: [u8; 32]) {
        if let Ok(mut inner) = self.0.lock() {
            inner.capabilities.remove(&peer);
            inner
                .requests
                .retain(|_, pending| pending.query.route.peer != peer);
            inner
                .selections
                .retain(|_, selected| selected.route.peer != peer);
            inner
                .outgoing
                .retain(|_, original| original.route.peer != peer);
        }
    }
    pub(super) fn stop(&self) {
        if let Ok(mut inner) = self.0.lock() {
            inner.stopped = true;
            inner.requests.clear();
            inner.capabilities.clear();
            inner.selections.clear();
            inner.outgoing.clear();
        }
    }
    pub(super) fn with_capability<T>(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        f: impl FnOnce(&NegotiatedPeer) -> Result<T>,
    ) -> Result<T> {
        let inner = self.0.lock().map_err(|_| denied())?;
        if inner.stopped {
            return Err(denied());
        }
        let capability = inner
            .capabilities
            .get(&peer)
            .filter(|cap| cap.current(service, state, peer))
            .ok_or_else(denied)?;
        f(capability)
    }
    pub(super) async fn query(
        self: &std::sync::Arc<Self>,
        service: &CenteralService,
        peer: [u8; 32],
    ) -> Result<Vec<wire::DiscoveredOffer>> {
        let (query, route, receiver, owner) = {
            let state = service.state.lock().await;
            let mut inner = self.0.lock().map_err(|_| denied())?;
            if inner.stopped || inner.requests.len() >= 32 {
                return Err(denied());
            }
            let capability = inner.capabilities.get(&peer).ok_or_else(denied)?;
            let ticket = RequesterQuery::begin(service, &state, peer, capability)?;
            let query = ticket.query.clone();
            let route = ticket.route.clone();
            if inner.requests.contains_key(&query.nonce) {
                return Err(denied());
            }
            let (result, receiver) = tokio::sync::oneshot::channel();
            inner.requests.insert(
                query.nonce.clone(),
                PendingReply {
                    query: ticket,
                    result,
                },
            );
            let owner = QueryOwner {
                runtime: self.clone(),
                nonce: query.nonce.clone(),
            };
            (query, route, receiver, owner)
        };
        let frame = PeerFrame::AndroidUploadOnlyDiscoveryQueryV1 {
            query: query.clone(),
        };
        let (bytes, _serialized) = service
            .serialize_peer_value(
                &frame,
                "Original upload-only discovery query exceeds peer frame",
            )
            .await?;
        let network = service.network.as_ref().ok_or_else(denied)?;
        let reservation = network
            .reserve_shared(peer, Some(route.generation), bytes)
            .await
            .map_err(|_| denied())?;
        let pending = {
            let state = service.state.lock().await;
            let inner = self.0.lock().map_err(|_| denied())?;
            if inner.stopped
                || !route.current(service, &state)
                || !inner
                    .requests
                    .get(&query.nonce)
                    .is_some_and(|p| p.query.route == route)
            {
                return Err(denied());
            }
            reservation.commit().map_err(|_| denied())?
        };
        pending.wait().await.map_err(|_| denied())?;
        let result = tokio::time::timeout(MAX_AGE, receiver)
            .await
            .map_err(|_| denied())?
            .map_err(|_| denied())?;
        // Do not return metadata to a replacement local registration/route.
        let state = service.state.lock().await;
        if !route.current(service, &state) {
            return Err(denied());
        }
        let offers = result?;
        let mut inner = self.0.lock().map_err(|_| denied())?;
        inner
            .selections
            .retain(|_, selected| selected.expires > Instant::now());
        if inner.stopped || inner.selections.len() + offers.len() > 128 {
            return Err(denied());
        }
        let mut discovered = Vec::new();
        for offer in offers {
            let selection = hex::encode(rand::random::<[u8; 32]>());
            if inner.selections.contains_key(&selection) {
                return Err(denied());
            }
            inner.selections.insert(
                selection.clone(),
                OpenSelection {
                    route: route.clone(),
                    offer: offer.clone(),
                    expires: Instant::now() + MAX_AGE,
                },
            );
            discovered.push(wire::DiscoveredOffer { selection, offer });
        }
        drop(inner);
        drop(owner);
        Ok(discovered)
    }
    /// Original local selection may be consumed exactly once for the native
    /// durable Open. Never rediscover a new route or silently refresh token.
    pub(super) fn take_selection(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        token: &str,
    ) -> Result<OpenSelection> {
        let mut inner = self.0.lock().map_err(|_| denied())?;
        if inner.stopped {
            return Err(denied());
        }
        let selected = inner.selections.remove(token).ok_or_else(denied)?;
        if !selected.current(service, state) {
            return Err(denied());
        }
        Ok(selected)
    }
    /// Retain the exact original volatile generation alongside durable row
    /// and operation. Cold process cannot recreate this authority from row.
    pub(super) fn retain_outgoing(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        selection: OpenSelection,
        operation: centeral_sdk::protocol::SessionOperationId,
        session: &SessionRecord,
    ) -> Result<()> {
        let mut inner = self.0.lock().map_err(|_| denied())?;
        if inner.stopped
            || !selection.current(service, state)
            || inner.outgoing.len() >= MAX_DURABLE_SESSIONS
            || inner.outgoing.contains_key(&session.id)
        {
            return Err(denied());
        }
        inner.outgoing.insert(
            session.id.clone(),
            OutgoingAttempt {
                route: selection.route,
                operation,
                session: session.clone(),
            },
        );
        Ok(())
    }
    pub(super) fn outgoing_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        operation: &centeral_sdk::protocol::SessionOperationId,
        generation: u64,
    ) -> bool {
        self.0.lock().is_ok_and(|inner| {
            !inner.stopped
                && inner.outgoing.get(&session.id).is_some_and(|original| {
                    &original.operation == operation
                        && original.route.generation == generation
                        && original.route.current(service, state)
                        && CenteralService::same_session_identity(&original.session, session)
                })
        })
    }
    pub(super) fn outgoing_event_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        peer: [u8; 32],
    ) -> bool {
        self.0.lock().is_ok_and(|inner| {
            !inner.stopped
                && inner.outgoing.get(&session.id).is_some_and(|original| {
                    original.route.peer == peer
                        && service.peer_event_generation == Some((peer, original.route.generation))
                        && original.route.current(service, state)
                        && CenteralService::same_session_identity(&original.session, session)
                })
        })
    }
    pub(super) fn finish_original(
        &self,
        session: &SessionRecord,
        operation: &centeral_sdk::protocol::SessionOperationId,
    ) {
        if let Ok(mut inner) = self.0.lock() {
            if inner.outgoing.get(&session.id).is_some_and(|original| {
                &original.operation == operation
                    && CenteralService::same_session_identity(&original.session, session)
            }) {
                inner.outgoing.remove(&session.id);
            }
        }
    }
    /// Actual authenticated peer event only. A wrong peer/generation/nonce
    /// cannot consume a valid outstanding response of another original.
    pub(super) fn receive(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        reply: wire::DiscoveryReply,
    ) {
        let Ok(event) = OriginalPeerEvent::capture(service, state, peer) else {
            return;
        };
        if let Ok(mut inner) = self.0.lock() {
            if inner.stopped
                || !inner
                    .requests
                    .get(&reply.nonce)
                    .is_some_and(|pending| pending.query.route == *event.route())
            {
                return;
            }
            if let Some(pending) = inner.requests.remove(&reply.nonce) {
                let result = pending.query.complete(service, state, peer, reply);
                let _ = pending.result.send(result);
            }
        }
    }
}
