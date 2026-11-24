//! Retained native-owned session enrollment. No TUN, routes or native Ready.
use super::{CenteralService, Slot, negotiation, owner};
use crate::service::{Handler, Request, Response, ServiceState};
use centeral_sdk::protocol::{
    AppRecord, SessionOperationId, SessionRecord, SessionStatus, SessionTransport, Target,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    task::JoinHandle,
    time::Instant,
};
type Result<T> = std::result::Result<T, String>;
const PROTOCOL: &str = "centeral.mesh.ip.v1";
const SETUP: Duration = Duration::from_secs(45);

/// Native caller must durably retain operation before starting. No SDK request
/// can mint this reviewed capability; app registration itself grants no mesh access.
pub(super) struct Review {
    caller_epoch: Option<u64>,
    account: String,
    local: [u8; 32],
    remote: [u8; 32],
    provider: String,
    revision: u64,
    generation: u64,
    app: AppRecord,
    operation: SessionOperationId,
    mtu: u16,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    WaitingSession,
    Negotiating,
    NegotiatedNoNative,
    Stopping,
    Closed,
    CleanupPending,
}
#[derive(Clone, Debug)]
pub(super) struct Status {
    pub phase: Phase,
    pub session: Option<String>,
    #[cfg(test)]
    pub generation: u64,
    pub agreement: Option<negotiation::Agreement>,
    pub operation_error: Option<String>,
    pub cleanup_error: Option<String>,
}
#[derive(Default)]
struct Owned {
    peer: Option<owner::PeerHandle>,
    session: Option<String>,
    open_started: bool,
    open_finished: bool,
}
#[derive(Default)]
struct Job {
    task: Option<JoinHandle<()>>,
    joined: bool,
    panic: Option<String>,
}
pub(super) struct Coordinator {
    review: Review,
    owner: Arc<owner::Owner>,
    stop: watch::Sender<bool>,
    close_admission: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    owned: AsyncMutex<Owned>,
    job: AsyncMutex<Job>,
    status: Mutex<Status>,
}
struct CloseCoordinator {
    owner: Arc<Coordinator>,
    completed: bool,
}
impl Drop for CloseCoordinator {
    fn drop(&mut self) {
        self.owner.request_stop();
        if !self.completed {
            let mut status = self.owner.status.lock().unwrap_or_else(|e| e.into_inner());
            status.phase = Phase::CleanupPending;
            status.cleanup_error =
                Some("mesh coordinator ended before retained cleanup; join required".into());
        }
    }
}
impl Review {
    pub(super) fn for_caller(mut self, epoch: u64) -> Self {
        self.caller_epoch = Some(epoch);
        self
    }
    pub(super) async fn capture(
        service: &CenteralService,
        app: &str,
        remote: [u8; 32],
        expected_revision: u64,
        operation: SessionOperationId,
        mtu: u16,
    ) -> Result<Self> {
        if !operation.is_valid() || !(negotiation::MIN_MTU..=negotiation::MAX_MTU).contains(&mtu) {
            return Err("invalid mesh operation or MTU".into());
        }
        let owner = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?
            .owner
            .clone()
            .ok_or("explicit mesh store opt-in required")?;
        let state = service.state.lock().await;
        owner.validate_coordinator(service, &state, expected_revision, remote)?;
        let local = crate::service::decode_public_key(&state.current_device_id)?;
        if local == remote {
            return Err("mesh peer must be another linked device".into());
        }
        let app = state
            .apps
            .iter()
            .find(|record| record.id == app && record.protocols.iter().any(|p| p == PROTOCOL))
            .cloned()
            .ok_or("native mesh integration must already advertise its actual protocol")?;
        let generation = service
            .network
            .as_ref()
            .ok_or("mesh network unavailable")?
            .connection_observations()
            .into_iter()
            .find(|row| row.peer == remote)
            .ok_or("mesh peer has no current transport")?
            .generation;
        let review = Self {
            caller_epoch: None,
            account: state.local_public_key.clone(),
            local,
            remote,
            provider: service.persistent_forward_instance.clone(),
            revision: expected_revision,
            generation,
            app,
            operation,
            mtu,
        };
        review.validate(service, &state, &owner)?;
        Ok(review)
    }
    fn validate(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        owner: &owner::Owner,
    ) -> Result<()> {
        if service.persistent_forward_instance != self.provider
            || state.local_public_key != self.account
            || state.current_device_id != hex::encode(self.local)
            || !state.apps.iter().any(|app| app == &self.app)
        {
            return Err("mesh reviewed Provider, account, device or registration changed".into());
        }
        owner.validate_coordinator(service, state, self.revision, self.remote)?;
        if service
            .network
            .as_ref()
            .is_none_or(|net| !net.is_current_generation(&self.remote, self.generation))
        {
            return Err("mesh reviewed transport generation ended".into());
        }
        Ok(())
    }
    fn matches(
        &self,
        _service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
    ) -> bool {
        let target_device = if self.local < self.remote {
            self.remote
        } else {
            self.local
        };
        session.owner_app == self.app.id
            && session.protocol == PROTOCOL
            && session.transport == SessionTransport::Datagram
            && session.target
                == Target::Device {
                    device_id: hex::encode(target_device),
                }
            && session
                .metadata
                .get("centeral.mesh.coordinator")
                .map(String::as_str)
                == Some("1")
            && state.session_routes.get(&session.id).is_some_and(|routes| {
                matches!(routes.as_slice(), [route] if route.account_public_key == self.account
                    && route.device_id.as_deref() == Some(hex::encode(self.remote).as_str())
                    && route.initiated_by_local == (self.local < self.remote))
            })
    }
}
impl Slot {
    pub(super) async fn start_reviewed(
        &self,
        service: &CenteralService,
        review: Review,
    ) -> Result<Arc<Coordinator>> {
        let state = service.state.lock().await;
        let mut slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
        if slot.stopped
            || review
                .caller_epoch
                .is_some_and(|epoch| epoch != slot.caller_epoch)
            || slot.coordinators.contains_key(&review.remote)
        {
            return Err("original mesh coordinator is still owned; close and join it first".into());
        }
        let owner = slot
            .owner
            .clone()
            .ok_or("explicit mesh store opt-in required")?;
        review.validate(service, &state, &owner)?;
        let (stop, _) = watch::channel(false);
        let coordinator = Arc::new(Coordinator {
            status: Mutex::new(Status {
                phase: Phase::WaitingSession,
                session: None,
                #[cfg(test)]
                generation: review.generation,
                agreement: None,
                operation_error: None,
                cleanup_error: None,
            }),
            review,
            owner,
            stop,
            close_admission: OnceLock::new(),
            owned: AsyncMutex::new(Owned::default()),
            job: AsyncMutex::new(Job::default()),
        });
        // Admission and the original task are published synchronously while the
        // Slot lock excludes shutdown. No cancellable await after enrollment.
        slot.coordinators
            .insert(coordinator.review.remote, coordinator.clone());
        let worker = coordinator.clone();
        let service = service.clone();
        let close = CloseCoordinator {
            owner: coordinator.clone(),
            completed: false,
        };
        coordinator
            .job
            .try_lock()
            .map_err(|_| "new mesh job unexpectedly locked")?
            .task = Some(tokio::spawn(async move {
            let mut close = close;
            let outcome = worker.run(&service).await;
            if let Err(error) = outcome {
                worker
                    .status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .operation_error = Some(error);
            }
            worker.request_stop();
            let closed = worker.cleanup(&service).await;
            worker.record_cleanup(closed);
            close.completed = true;
        }));
        Ok(coordinator)
    }
    pub(super) async fn stop_coordinators(&self, service: &CenteralService) -> Result<()> {
        let owned = {
            let slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
            slot.coordinators.values().cloned().collect::<Vec<_>>()
        };
        for coordinator in &owned {
            coordinator.request_stop();
        }
        let mut errors = Vec::new();
        for coordinator in owned {
            if let Err(error) = coordinator.stop_and_join(service).await {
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
impl Coordinator {
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub(super) fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    /// Native packet pumping never waits behind cleanup holding Owned while it
    /// drains counted packets. Busy is not a permission/readiness receipt.
    pub(super) async fn native_binding(
        &self,
        service: &CenteralService,
    ) -> Result<Option<owner::NativeBinding>> {
        self.check(service).await?;
        let Ok(owned) = self.owned.try_lock() else {
            return Ok(None);
        };
        owned
            .peer
            .as_ref()
            .ok_or("mesh not enrolled")?
            .bind_native(service)
            .await
            .map(Some)
    }
    pub(super) async fn native_name_address(
        &self,
        service: &CenteralService,
        expected_binding: &owner::NativeBinding,
        expected_address: Option<std::net::Ipv4Addr>,
    ) -> Result<Option<std::net::Ipv4Addr>> {
        let Some(current) = self.native_binding(service).await? else {
            return Ok(None);
        };
        if current != *expected_binding {
            return Err("Original DNS session authority changed".into());
        }
        let book = self.owner.caller_book(service).await?;
        if !book.enabled()
            || book.account() != current.account
            || book.revision() != current.policy_revision
        {
            return Err("Original DNS address authority changed".into());
        }
        let address = book
            .name_address(expected_address)
            .map_err(|_| "Local DNS address conflicts with the account address table")?;
        // The book's monotonic revision is part of this original binding. A
        // later await must not turn its earlier snapshot into current authority.
        let Some(after) = self.native_binding(service).await? else {
            return Ok(None);
        };
        if after != current {
            return Err("Original DNS session authority changed".into());
        }
        Ok(Some(address))
    }
    pub(super) async fn native_send(
        &self,
        service: &CenteralService,
        bytes: Vec<u8>,
    ) -> Result<bool> {
        self.check(service).await?;
        let Ok(owned) = self.owned.try_lock() else {
            return Ok(false);
        };
        owned
            .peer
            .as_ref()
            .ok_or("mesh not enrolled")?
            .send_packet(service, bytes)
            .await?;
        Ok(true)
    }
    pub(super) async fn native_receive(
        &self,
        service: &CenteralService,
    ) -> Result<Option<owner::Packet>> {
        self.check(service).await?;
        let Ok(owned) = self.owned.try_lock() else {
            return Ok(None);
        };
        owned
            .peer
            .as_ref()
            .ok_or("mesh not enrolled")?
            .receive_packet(service)
            .await
    }
    pub(super) fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub(super) fn request_stop(&self) {
        self.stop.send_replace(true);
        if let Some(close) = self.close_admission.get() {
            close();
        }
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if status.phase != Phase::Closed {
            status.phase = Phase::Stopping;
        }
    }
    async fn check(&self, service: &CenteralService) -> Result<()> {
        if *self.stop.borrow() {
            return Err("mesh coordinator stopped".into());
        }
        let state = service.state.lock().await;
        self.review.validate(service, &state, &self.owner)
    }
    async fn run(&self, service: &CenteralService) -> Result<()> {
        let deadline = Instant::now() + SETUP;
        let mut changed = self.stop.subscribe();
        self.check(service).await?;
        if self.review.local < self.review.remote {
            match service
                .handle(
                    &self.review.app.id,
                    Request::GetSessionOperation {
                        operation: self.review.operation.clone(),
                    },
                )
                .await
            {
                Response::SessionOperation(None) => {}
                _ => {
                    return Err(
                        "mesh operation is not a fresh owned operation; reconcile original session"
                            .into(),
                    );
                }
            }
            self.check(service).await?;
            self.owned.lock().await.open_started = true;
            // The original task is retained across this whole mutation. Stop
            // never cancels the entered handler or substitutes a new operation.
            let response = service
                .handle(
                    &self.review.app.id,
                    Request::OpenSessionIdempotent {
                        operation: self.review.operation.clone(),
                        target: Target::Device {
                            device_id: hex::encode(self.review.remote),
                        },
                        protocol: PROTOCOL.into(),
                        transport: SessionTransport::Datagram,
                        metadata: BTreeMap::from([(
                            "centeral.mesh.coordinator".into(),
                            "1".into(),
                        )]),
                    },
                )
                .await;
            let mut owned = self.owned.lock().await;
            owned.open_finished = true;
            match response {
                Response::Session(session) => owned.session = Some(session.id),
                _ => return Err("mesh session open rejected".into()),
            }
        }
        loop {
            self.check(service).await?;
            let session_id = self.owned.lock().await.session.clone();
            let session = {
                let state = service.state.lock().await;
                self.review.validate(service, &state, &self.owner)?;
                let mut candidates = state.sessions.iter().filter(|session| {
                    self.review.matches(service, &state, session)
                        && session_id.as_ref().map_or_else(
                            || self.owner.fresh_session(&session.id),
                            |id| *id == session.id,
                        )
                        && matches!(
                            session.status,
                            SessionStatus::Requested | SessionStatus::Open
                        )
                });
                let candidate = candidates.next().cloned();
                if candidates.next().is_some() {
                    return Err("ambiguous mesh session; no automatic acceptance".into());
                }
                candidate
            };
            if let Some(session) = session {
                {
                    let mut owned = self.owned.lock().await;
                    if owned.session.is_none() {
                        owned.session = Some(session.id.clone());
                    }
                }
                self.status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .session = Some(session.id.clone());
                if session.status == SessionStatus::Requested
                    && self.review.local > self.review.remote
                {
                    self.check(service).await?;
                    if service
                        .handle(
                            &self.review.app.id,
                            Request::AcceptSession {
                                session_id: session.id.clone(),
                            },
                        )
                        .await
                        != Response::Applied
                    {
                        return Err("mesh session acceptance rejected".into());
                    }
                } else if session.status == SessionStatus::Open {
                    let mut owned = self.owned.lock().await;
                    if owned.peer.is_none() {
                        let peer = self
                            .owner
                            .peer(
                                service,
                                &self.review.app.id,
                                &session.id,
                                self.review.remote,
                                self.review.generation,
                            )
                            .await?;
                        let close = peer.admission_closer();
                        self.close_admission
                            .set(close)
                            .map_err(|_| "mesh admission already installed")?;
                        owned.peer = Some(peer);
                        if *self.stop.borrow() {
                            self.request_stop();
                            return Err("mesh stopped during enrollment".into());
                        }
                        owned
                            .peer
                            .as_ref()
                            .ok_or("mesh peer missing")?
                            .start_lane(service, self.review.mtu)
                            .await?;
                        self.status.lock().unwrap_or_else(|e| e.into_inner()).phase =
                            Phase::Negotiating;
                    }
                    let peer = owned.peer.as_ref().ok_or("mesh peer missing")?;
                    if let Some(error) = peer.lane_failure() {
                        return Err(error);
                    }
                    if let Some(agreement) = peer.agreement(service).await? {
                        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
                        status.phase = Phase::NegotiatedNoNative;
                        status.agreement = Some(agreement);
                    }
                }
            } else if session_id.is_some() {
                return Err("mesh session no longer active".into());
            }
            if Instant::now() >= deadline && self.status().phase != Phase::NegotiatedNoNative {
                return Err("mesh session/enrollment setup deadline elapsed".into());
            }
            // State snapshots are reconciliation, not proof of task closure.
            tokio::select! { _=changed.changed()=>{}, _=tokio::time::sleep(Duration::from_millis(25))=>{} }
        }
    }
    #[cfg(test)]
    pub(super) async fn send_packet(
        &self,
        service: &CenteralService,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.check(service).await?;
        let owned = self.owned.lock().await;
        owned
            .peer
            .as_ref()
            .ok_or("mesh not enrolled")?
            .send_packet(service, bytes)
            .await
    }
    #[cfg(test)]
    pub(super) async fn receive_packet(
        &self,
        service: &CenteralService,
    ) -> Result<Option<owner::Packet>> {
        self.check(service).await?;
        let owned = self.owned.lock().await;
        owned
            .peer
            .as_ref()
            .ok_or("mesh not enrolled")?
            .receive_packet(service)
            .await
    }
    async fn cleanup(&self, service: &CenteralService) -> Result<()> {
        let mut owned = self.owned.lock().await;
        if let Some(peer) = &owned.peer {
            peer.close_admission();
        }
        if owned.session.is_none() && owned.open_started {
            match service
                .handle(
                    &self.review.app.id,
                    Request::GetSessionOperation {
                        operation: self.review.operation.clone(),
                    },
                )
                .await
            {
                Response::SessionOperation(Some(session)) => {
                    let state = service.state.lock().await;
                    if !self.review.matches(service, &state, &session) {
                        return Err(
                            "operation resolved to a different session; not closing it".into()
                        );
                    }
                    owned.session = Some(session.id);
                }
                Response::SessionOperation(None) if owned.open_finished => {}
                _ => {
                    return Err(
                        "original mesh session outcome unresolved; ownership retained".into(),
                    );
                }
            }
        }
        let mut errors = Vec::new();
        if let Some(id) = &owned.session
            && service
                .handle(
                    &self.review.app.id,
                    Request::CloseSession {
                        session_id: id.clone(),
                    },
                )
                .await
                != Response::Applied
        {
            errors.push("mesh durable local session closure failed".to_owned());
        }
        if let Some(peer) = &owned.peer
            && let Err(error) = peer.retire().await
        {
            errors.push(error);
        }
        if errors.is_empty() {
            owned.peer.take();
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    fn record_cleanup(&self, result: Result<()>) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.cleanup_error = result.err();
        status.phase = if status.cleanup_error.is_some() {
            Phase::CleanupPending
        } else {
            Phase::Closed
        };
        status.agreement = None;
    }
    /// Cancellation retains the original JoinHandle. Panic remains explicit debt,
    /// while ordinary session/peer cleanup is still attempted by the same owner.
    pub(super) async fn stop_and_join(&self, service: &CenteralService) -> Result<()> {
        self.request_stop();
        let mut job = self.job.lock().await;
        if !job.joined {
            if let Some(task) = job.task.as_mut() {
                if let Err(error) = task.await {
                    job.panic = Some(format!("mesh coordinator task failed: {error}"));
                }
            } else {
                job.panic = Some("mesh coordinator task ownership missing".into());
            }
            job.task.take();
            job.joined = true;
        }
        let cleanup = self.cleanup(service).await;
        self.record_cleanup(cleanup.clone());
        if let Some(error) = &job.panic {
            let error = match cleanup {
                Ok(()) => error.clone(),
                Err(cleanup) => format!("{error}; {cleanup}"),
            };
            self.record_cleanup(Err(error.clone()));
            return Err(error);
        }
        cleanup?;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        if slot
            .coordinators
            .get(&self.review.remote)
            .is_some_and(|item| std::ptr::eq(item.as_ref(), self))
        {
            slot.coordinators.remove(&self.review.remote);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod tests;
