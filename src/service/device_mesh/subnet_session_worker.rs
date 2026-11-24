//! Retained original subnet session work. A native receipt is never whole-operation closure.
use super::{Result, owner::Owner, packets, store};
use crate::service::{
    CenteralService, DeviceMeshController, Handler, Request, Response, ServiceState,
};
use centeral_sdk::protocol::{
    AppRecord, SessionOperationId, SessionRecord, SessionStatus, SessionTransport, Target,
};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use store::{SubnetSessionContext as Context, SubnetSessionIntent as Intent};
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    task::JoinHandle,
    time::Instant,
};

const SETUP: Duration = Duration::from_secs(45);
const TERMS_KEY: &str = "centeral.subnet.terms";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Connect,
    PlatformConsumer,
    Decline,
}
#[path = "subnet_native_platform.rs"]
mod platform;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    WaitingSession,
    Negotiating,
    NegotiatedNoNative,
    PreparingNative,
    AwaitingConsent,
    EnabledReceipt,
    Stopping,
    CleanupPending,
    Closed,
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub operation: SessionOperationId,
    pub phase: Phase,
    pub session: Option<String>,
    pub operation_error: Option<String>,
    pub cleanup_error: Option<String>,
    pub whole_joined: bool,
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub native: Option<packets::DeviceSubnetConsumerSnapshot>,
}
#[derive(Clone, Debug)]
pub struct Outcome {
    pub operation: SessionOperationId,
    pub operation_error: Option<String>,
    pub cleanup_error: Option<String>,
    pub whole_joined: bool,
}
struct Owned {
    intent: Intent,
    pending_intent: Option<PendingIntent>,
    session: Option<SessionRecord>,
    session_verified: bool,
    mutation_started: bool,
    mutation_finished: bool,
    packet: Option<packets::DeviceSubnetPacketLease>,
    retired: bool,
}
struct PendingIntent {
    before: Intent,
    after: Intent,
}
impl PendingIntent {
    fn resolve(&self, journal: &store::SubnetSessionJournal) -> Result<(Intent, bool)> {
        let current = journal
            .records()
            .find(|intent| intent.operation == self.before.operation);
        if current == Some(&self.before) {
            return Ok((self.before.clone(), false));
        }
        if current == Some(&self.after) {
            return Ok((self.after.clone(), false));
        }
        if self.after.terminal && journal.is_retired(&self.after.operation) {
            return Ok((self.after.clone(), true));
        }
        Err("Original subnet uncertain publication differs from both retained outcomes".into())
    }
}
#[derive(Default)]
struct Job {
    task: Option<JoinHandle<()>>,
    started: bool,
    joined: bool,
    panic: Option<String>,
    ownership_missing: bool,
}
impl Job {
    async fn join(&mut self) {
        if self.joined {
            return;
        }
        if let Some(task) = self.task.as_mut() {
            if let Err(error) = task.await {
                self.panic = Some(format!("Original subnet session worker failed: {error}"));
            }
        } else if self.started {
            self.panic = Some("Original subnet worker task is missing".into());
            self.ownership_missing = true;
        }
        // Cancellation before the await completes leaves the original handle in place.
        self.task.take();
        self.joined = true;
    }
}
pub(super) struct Worker {
    controller: DeviceMeshController,
    owner: Arc<Owner>,
    authority: Option<packets::ConnectionAuthority>,
    decision: Decision,
    operation: SessionOperationId,
    context: Context,
    registration: Option<AppRecord>,
    registration_ready: AtomicBool,
    #[cfg(test)]
    registration_waiting: tokio::sync::Notify,
    session_identity: OnceLock<SessionRecord>,
    stop: watch::Sender<bool>,
    enrollment: OnceLock<Arc<packets::Enrollment>>,
    platform: OnceLock<platform::PlatformNative>,
    platform_ready: tokio::sync::Notify,
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    native: OnceLock<packets::DeviceSubnetConsumerHandle>,
    owned: AsyncMutex<Owned>,
    job: AsyncMutex<Job>,
    status: Mutex<Snapshot>,
}

pub(super) fn session_metadata(terms: &packets::SessionTerms) -> Result<BTreeMap<String, String>> {
    Ok(BTreeMap::from([(
        TERMS_KEY.into(),
        serde_json::to_string(terms).map_err(|e| e.to_string())?,
    )]))
}
pub(super) fn incoming_terms(record: &SessionRecord) -> Result<packets::SessionTerms> {
    let text = record
        .metadata
        .get(TERMS_KEY)
        .filter(|text| text.len() <= 4096)
        .ok_or("Incoming subnet terms are absent or exceed the bound")?;
    let terms: packets::SessionTerms =
        serde_json::from_str(text).map_err(|_| "Incoming subnet terms are invalid")?;
    terms.validate(&[])?;
    if record.status != SessionStatus::Requested || record.metadata != session_metadata(&terms)? {
        return Err("Incoming subnet request is not canonical and pending".into());
    }
    Ok(terms)
}
/// Bind the full reviewed record as well as its authenticated route. A changed
/// request with the same ID cannot be accepted, declined or adopted at confirmation.
pub(super) fn check_incoming(
    state: &ServiceState,
    context: &Context,
    original: &SessionRecord,
) -> Result<()> {
    if context.consumer
        || incoming_terms(original)? != context.terms
        || state
            .sessions
            .iter()
            .filter(|row| row.id == original.id)
            .count()
            != 1
        || state.sessions.iter().find(|row| row.id == original.id) != Some(original)
        || !matches_session(state, context, original)
    {
        return Err("Reviewed incoming subnet request or authenticated route changed".into());
    }
    Ok(())
}
/// Metadata must match canonical reviewed terms AND one authenticated original route.
pub(super) fn matches_session(
    state: &ServiceState,
    context: &Context,
    record: &SessionRecord,
) -> bool {
    if record.owner_app != context.registration.id
        || context.registration.protocols.len() != 1
        || context.registration.protocols[0] != record.protocol
        || record.transport != SessionTransport::Datagram
        || session_metadata(&context.terms).as_ref() != Ok(&record.metadata)
    {
        return false;
    }
    let target = hex::encode(context.terms.router);
    let target_matches = match &record.target {
        Target::Device { device_id } => device_id == &target,
        Target::AccountDevice {
            public_key,
            device_id,
        } => {
            crate::service::decode_public_key(public_key).ok() == Some(context.terms.account)
                && device_id == &target
        }
        _ => false,
    };
    target_matches && state.session_routes.get(&record.id).is_some_and(|routes| {
        matches!(routes.as_slice(), [route]
            if crate::service::decode_public_key(&route.account_public_key).ok() == Some(context.terms.account)
                && route.device_id.as_deref() == Some(hex::encode(context.remote()).as_str())
                && route.initiated_by_local == context.consumer
                && route.status == record.status)
    })
}
fn same_session(original: &SessionRecord, current: &SessionRecord) -> bool {
    let mut compared = current.clone();
    compared.status = original.status;
    &compared == original
}
fn terminal_session(original: &SessionRecord, current: Option<&SessionRecord>) -> bool {
    current.is_some_and(|row| {
        same_session(original, row)
            && matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected)
    })
}
fn current_owned_session<'a>(
    state: &'a ServiceState,
    context: &Context,
    original: &SessionRecord,
) -> Option<&'a SessionRecord> {
    state
        .sessions
        .iter()
        .find(|row| row.id == original.id)
        .filter(|row| same_session(original, row) && matches_session(state, context, row))
}
fn registry_current(
    state: &ServiceState,
    context: &Context,
    registration_ready: bool,
    original: Option<&SessionRecord>,
) -> bool {
    let local = if context.consumer {
        context.terms.consumer
    } else {
        context.terms.router
    };
    let identity = crate::service::decode_public_key(&state.local_public_key).ok()
        == Some(context.terms.account)
        && crate::service::decode_public_key(&state.current_device_id).ok() == Some(local)
        && super::owner::require_device(state, local).is_ok()
        && super::owner::require_device(state, context.remote()).is_ok();
    let app = state
        .apps
        .iter()
        .find(|app| app.id == context.registration.id);
    let registration = app.is_none_or(|app| app == &context.registration)
        && (!registration_ready || app.is_some());
    let session = original.is_none_or(|original| {
        state
            .sessions
            .iter()
            .find(|row| row.id == original.id)
            .is_some_and(|row| {
                same_session(original, row)
                    && matches_session(state, context, row)
                    && matches!(row.status, SessionStatus::Requested | SessionStatus::Open)
            })
    });
    identity && registration && session
}

impl Worker {
    /// Construct only after the exact intent is durably allocated. Caller publishes
    /// the Arc under Slot before start; neither construction nor a status read starts I/O.
    pub(super) fn new(
        controller: DeviceMeshController,
        owner: Arc<Owner>,
        authority: packets::ConnectionAuthority,
        intent: Intent,
        incoming: Option<SessionRecord>,
        registration: Option<AppRecord>,
        decision: Decision,
    ) -> Result<Arc<Self>> {
        let context = &intent.context;
        if intent.entered
            || intent.session.is_some()
            || intent.terminal
            || !intent.operation.is_valid()
            || context.terms != authority.terms
            || context.consumer != authority.consumer
            || context.provider != authority.binding.provider
            || context.epoch != authority.binding.epoch
            || Some(context.generation) != authority.binding.generation
            || context.book_revision
                != authority
                    .binding
                    .book
                    .as_ref()
                    .ok_or("Original address book absent")?
                    .revision()
            || context.checkpoint_revision != authority.checkpoint.revision()
            || context.registration != packets::registration()
            || registration
                .as_ref()
                .is_some_and(|app| app != &context.registration)
            || context.consumer == incoming.is_some()
            || (context.consumer && decision == Decision::Decline)
            || (!context.consumer && decision == Decision::PlatformConsumer)
        {
            return Err("Original subnet worker review differs from durable intent".into());
        }
        let (stop, _) = watch::channel(false);
        let status = Snapshot {
            operation: intent.operation.clone(),
            phase: Phase::WaitingSession,
            session: incoming.as_ref().map(|s| s.id.clone()),
            operation_error: None,
            cleanup_error: None,
            whole_joined: false,
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            native: None,
        };
        Ok(Arc::new(Self {
            controller,
            owner,
            authority: Some(authority),
            decision,
            operation: intent.operation.clone(),
            context: intent.context.clone(),
            registration_ready: AtomicBool::new(registration.is_some()),
            #[cfg(test)]
            registration_waiting: tokio::sync::Notify::new(),
            session_identity: OnceLock::new(),
            registration,
            stop,
            enrollment: OnceLock::new(),
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            native: OnceLock::new(),
            platform: OnceLock::new(),
            platform_ready: tokio::sync::Notify::new(),
            owned: AsyncMutex::new(Owned {
                intent,
                pending_intent: None,
                session: incoming,
                session_verified: false,
                mutation_started: false,
                mutation_finished: false,
                packet: None,
                retired: false,
            }),
            job: AsyncMutex::new(Job::default()),
            status: Mutex::new(status),
        }))
    }
    pub(super) fn start(self: &Arc<Self>, service: &CenteralService) -> Result<()> {
        let mut job = self
            .job
            .try_lock()
            .map_err(|_| "Original subnet worker start is already borrowed")?;
        if job.started || job.joined {
            return Err("Original subnet worker cannot restart".into());
        }
        let running = self.clone();
        let service = service.clone();
        job.started = true;
        job.task = Some(tokio::spawn(async move {
            let mut owned = running.owned.lock().await;
            if running.authority.is_some()
                && let Err(error) = running.run(&service, &mut owned).await
            {
                running.record_operation_error(error);
            }
            running.request_stop();
            let result = running.cleanup(&service, &mut owned).await;
            running.record_cleanup(result);
        }));
        Ok(())
    }
    /// Explicit recovery only: historical generations cannot admit new work.
    /// Caller verifies this exact saved intent under the held Owner and publishes
    /// this worker before start. A prior unresolved native entry remains debt.
    pub(super) fn recover(
        controller: DeviceMeshController,
        owner: Arc<Owner>,
        intent: Intent,
    ) -> Result<Arc<Self>> {
        if !intent.operation.is_valid() || intent.context.registration != packets::registration() {
            return Err("Saved subnet recovery identity differs".into());
        }
        let (stop, _) = watch::channel(true);
        let status = Snapshot {
            operation: intent.operation.clone(),
            phase: Phase::Stopping,
            session: intent.session.clone(),
            operation_error: None,
            cleanup_error: None,
            whole_joined: false,
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            native: None,
        };
        Ok(Arc::new(Self {
            controller,
            owner,
            authority: None,
            decision: Decision::Connect,
            operation: intent.operation.clone(),
            context: intent.context.clone(),
            registration: None,
            registration_ready: AtomicBool::new(false),
            #[cfg(test)]
            registration_waiting: tokio::sync::Notify::new(),
            session_identity: OnceLock::new(),
            stop,
            enrollment: OnceLock::new(),
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            native: OnceLock::new(),
            platform: OnceLock::new(),
            platform_ready: tokio::sync::Notify::new(),
            owned: AsyncMutex::new(Owned {
                intent,
                pending_intent: None,
                session: None,
                session_verified: false,
                mutation_started: false,
                mutation_finished: false,
                packet: None,
                retired: false,
            }),
            job: AsyncMutex::new(Job::default()),
            status: Mutex::new(status),
        }))
    }
    pub(super) fn request_stop(&self) {
        self.stop.send_replace(true);
        if let Some(peer) = self.enrollment.get() {
            peer.close();
        }
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if let Some(native) = self.native.get() {
            native.request_stop();
        }
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if status.phase != Phase::Closed {
            status.phase = Phase::Stopping;
        }
    }
    pub(super) fn operation(&self) -> SessionOperationId {
        self.operation.clone()
    }
    // Observe the actual retained preparation before a fixture holds ServiceState.
    // This neither claims nor substitutes a capability and is not a public API.
    #[cfg(test)]
    pub(super) async fn wait_platform_prepared(&self) -> Result<()> {
        self.before_stop(async {
            loop {
                let ready = self.platform_ready.notified();
                tokio::pin!(ready);
                ready.as_mut().enable();
                if self.platform.get().is_some() {
                    return Ok(());
                }
                ready.await;
            }
        })
        .await
    }
    pub(super) async fn claim_platform_native(&self) -> Result<packets::DeviceSubnetNativeLease> {
        if self.decision != Decision::PlatformConsumer || self.authority.is_none() {
            return Err("Original operation is not an unclaimed platform Consumer".into());
        }
        self.before_stop(async {
            loop {
                let ready = self.platform_ready.notified();
                tokio::pin!(ready);
                ready.as_mut().enable();
                if let Some(platform) = self.platform.get() {
                    return platform.claim().await;
                }
                ready.await;
            }
        })
        .await
    }
    pub(super) async fn platform_writer_joined(&self) -> Result<()> {
        self.request_stop();
        if self.authority.is_none() {
            let owned = self.owned.lock().await;
            if owned.intent.native_entered && !owned.intent.native_joined {
                return Err("Saved native entry has no original platform writer closure".into());
            }
            return Ok(()); // No native entry, or an already recorded original join.
        }
        if self.decision != Decision::PlatformConsumer {
            return Err("Original operation is not a platform Consumer".into());
        }
        if let Some(platform) = self.platform.get() {
            platform.writer_joined().await?;
        }
        Ok(())
    }
    pub(super) async fn prepare_platform_stop(&self) -> Result<()> {
        self.request_stop();
        if let Some(platform) = self.platform.get() {
            platform.finish().await?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub(super) async fn wait_registration_attempt(&self) {
        self.registration_waiting.notified().await;
    }
    pub(super) fn snapshot(&self) -> Result<Snapshot> {
        self.status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| "Original subnet status lock poisoned".into())
    }
    /// Registry notifications only invalidate original work. Ordinary session
    /// status/progress changes do not create a replacement admission or owner.
    pub(super) fn state_changed(&self, state: &ServiceState) {
        if self.authority.is_none() {
            return;
        }
        if !registry_current(
            state,
            &self.context,
            self.registration_ready.load(Ordering::Acquire),
            self.session_identity.get(),
        ) {
            self.request_stop();
        }
    }
    fn phase(&self, phase: Phase) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if !*self.stop.borrow() && status.phase != Phase::Closed {
            status.phase = phase;
        }
    }
    pub(super) fn record_operation_error(&self, error: String) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if status.operation_error.is_none() {
            status.operation_error = Some(error);
        }
    }
    fn record_cleanup(&self, result: Result<()>) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.cleanup_error = result.err();
        // Only join() can publish whole_joined, after the original worker actually returns.
        status.phase = if status.cleanup_error.is_some() {
            Phase::CleanupPending
        } else {
            Phase::Stopping
        };
    }
    async fn before_stop<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let mut stop = self.stop.subscribe();
        let stopped = async {
            loop {
                if *stop.borrow_and_update() {
                    return;
                }
                if stop.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! { biased;
            _ = stopped => Err("Original subnet session stopped".into()),
            result = work => result,
        }
    }
    async fn check(&self, service: &CenteralService) -> Result<()> {
        self.before_stop(async {
            self.controller.service(false)?;
            let state = service.state.lock().await;
            if !registry_current(
                &state,
                &self.context,
                self.registration_ready.load(Ordering::Acquire),
                self.session_identity.get(),
            ) {
                return Err("Original subnet registry authority changed".into());
            }
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            if slot
                .owner
                .as_ref()
                .is_none_or(|o| !Arc::ptr_eq(o, &self.owner))
            {
                return Err("Original subnet Store owner replaced".into());
            }
            packets::connection_current(
                service,
                &state,
                &slot,
                self.authority
                    .as_ref()
                    .ok_or("Recovery cannot admit new subnet work")?,
            )
        })
        .await
    }
    async fn update_intent(
        &self,
        service: &CenteralService,
        owned: &mut Owned,
        update: impl FnOnce(&mut store::SubnetSessionJournal, &Intent) -> Result<Intent>,
    ) -> Result<()> {
        if owned.pending_intent.is_some() {
            return Err("Original subnet publication requires exact recovery".into());
        }
        let state = service.state.lock().await;
        let old = self
            .owner
            .subnet_sessions_locked(service, &state, false)?
            .ok_or("Original subnet journal absent")?;
        let mut next = old.clone();
        let intent = update(&mut next, &owned.intent)?;
        // A post-rename durability failure may leave either exact state visible.
        // Retain both before publication; recovery cannot adopt arbitrary progress.
        owned.pending_intent = Some(PendingIntent {
            before: owned.intent.clone(),
            after: intent.clone(),
        });
        self.owner
            .save_subnet_sessions_locked(service, &state, &old, &next)?;
        owned.intent = intent;
        owned.pending_intent = None;
        Ok(())
    }
    async fn ensure_registration(&self, service: &CenteralService) -> Result<()> {
        use crate::service::{
            AccountRevisionRollback, AccountStateSyncChangeMask, MAX_ACCOUNT_APPS,
            prepare_account_state_revision_scoped,
        };
        // Match ordinary registration/unregister serialization. Both waits are
        // precommit; an entered synchronous save is never cancelled by Stop.
        let (registration_guard, mut state) = self
            .before_stop(async {
                #[cfg(test)]
                self.registration_waiting.notify_one();
                let registration_guard = service.controlled.registration_gate.lock().await;
                let state = service.state.lock().await;
                Ok((registration_guard, state))
            })
            .await?;
        {
            self.controller.service(false)?;
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            if slot
                .owner
                .as_ref()
                .is_none_or(|owner| !Arc::ptr_eq(owner, &self.owner))
            {
                return Err("Original subnet Store owner replaced before registration".into());
            }
            packets::connection_current(
                service,
                &state,
                &slot,
                self.authority
                    .as_ref()
                    .ok_or("Recovery cannot register a packet application")?,
            )?;
            if state
                .apps
                .iter()
                .find(|app| app.id == self.context.registration.id)
                != self.registration.as_ref()
            {
                return Err(
                    "Reviewed subnet packet registration changed; no record replaced".into(),
                );
            }
            if *self.stop.borrow() {
                return Err("Original subnet session stopped before registration".into());
            }
            if self.registration.is_none() {
                if state.apps.len() >= MAX_ACCOUNT_APPS {
                    return Err("Application registration limit reached".into());
                }
                let previous_len = state.apps.len();
                let mask = AccountStateSyncChangeMask {
                    apps: true,
                    ..Default::default()
                };
                let mut revisions = AccountRevisionRollback::snapshot(&state, mask);
                state.apps.push(self.context.registration.clone());
                if let Err(error) =
                    prepare_account_state_revision_scoped(&mut state, &mut revisions, mask)
                        .and_then(|_| service.persist_with_commit_guard(&state, slot))
                {
                    state.apps.truncate(previous_len);
                    revisions.restore(&mut state);
                    return Err(error);
                }
            }
            service.tcp_v2.allow_app(&self.context.registration.id);
            self.registration_ready.store(true, Ordering::Release);
        }
        drop(state);
        drop(registration_guard);
        if self.registration.is_none() {
            service.broadcast_current_account_state().await;
        }
        self.check(service).await
    }
    async fn open_or_accept(&self, service: &CenteralService, owned: &mut Owned) -> Result<()> {
        self.ensure_registration(service).await?;
        if self.context.consumer {
            let response = self
                .before_stop(async {
                    Ok(service
                        .handle(
                            &self.context.registration.id,
                            Request::GetSessionOperation {
                                operation: owned.intent.operation.clone(),
                            },
                        )
                        .await)
                })
                .await?;
            if response != Response::SessionOperation(None) {
                return Err(
                    "Allocated subnet operation is not fresh; original outcome retained".into(),
                );
            }
        } else {
            let original = owned
                .session
                .as_ref()
                .ok_or("Reviewed incoming subnet session absent")?;
            let state = service.state.lock().await;
            check_incoming(&state, &self.context, original)?;
            owned.session_verified = true;
            self.session_identity
                .set(original.clone())
                .map_err(|_| "Original session identity already published")?;
        }
        self.check(service).await?;
        self.update_intent(service, owned, |journal, intent| journal.enter(intent))
            .await?;
        if !self.context.consumer {
            let id = owned
                .session
                .as_ref()
                .ok_or("Original incoming session absent")?
                .id
                .clone();
            self.update_intent(service, owned, |journal, intent| {
                journal.bind_session(intent, id)
            })
            .await?;
        }
        self.check(service).await?;
        owned.mutation_started = true;
        // No select/timeout surrounds an entered Open/Accept/Reject. Stop retains this task.
        let response = if self.context.consumer {
            service
                .handle(
                    &self.context.registration.id,
                    Request::OpenSessionIdempotent {
                        operation: owned.intent.operation.clone(),
                        target: Target::Device {
                            device_id: hex::encode(self.context.remote()),
                        },
                        protocol: self.context.registration.protocols[0].clone(),
                        transport: SessionTransport::Datagram,
                        metadata: session_metadata(&self.context.terms)?,
                    },
                )
                .await
        } else if self.decision == Decision::Decline {
            service
                .handle(
                    &self.context.registration.id,
                    Request::RejectSession {
                        session_id: owned
                            .session
                            .as_ref()
                            .ok_or("Original incoming session absent")?
                            .id
                            .clone(),
                    },
                )
                .await
        } else {
            service
                .handle(
                    &self.context.registration.id,
                    Request::AcceptSession {
                        session_id: owned
                            .session
                            .as_ref()
                            .ok_or("Original incoming session absent")?
                            .id
                            .clone(),
                    },
                )
                .await
        };
        owned.mutation_finished = true;
        if self.context.consumer {
            let Response::Session(session) = response else {
                return Err("Original subnet Open did not return its session".into());
            };
            // Retain before validation or durable publication can fail.
            owned.session = Some(session.clone());
            let state = service.state.lock().await;
            if current_owned_session(&state, &self.context, &session).is_none() {
                return Err("Original subnet Open returned different ownership".into());
            }
            owned.session_verified = true;
            self.session_identity
                .set(session.clone())
                .map_err(|_| "Original session identity already published")?;
            drop(state);
            self.update_intent(service, owned, |journal, intent| {
                journal.bind_session(intent, session.id)
            })
            .await?;
        } else if response != Response::Applied {
            return Err("Original subnet decision was not applied".into());
        }
        if self.decision == Decision::Decline {
            let original = owned
                .session
                .as_ref()
                .ok_or("Original declined session absent")?;
            let state = service.state.lock().await;
            if !state.sessions.iter().any(|current| {
                same_session(original, current)
                    && current.status == SessionStatus::Rejected
                    && matches_session(&state, &self.context, current)
            }) {
                return Err("Original local subnet rejection is unconfirmed".into());
            }
        }
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session = owned.session.as_ref().map(|s| s.id.clone());
        Ok(())
    }
    async fn run(&self, service: &CenteralService, owned: &mut Owned) -> Result<()> {
        self.open_or_accept(service, owned).await?;
        if self.decision == Decision::Decline {
            return Ok(());
        }
        let deadline = Instant::now() + SETUP;
        loop {
            self.check(service).await?;
            if self.decision == Decision::PlatformConsumer
                && self.enrollment.get().is_some_and(|peer| peer.stopping())
            {
                return Err("Original platform Consumer packet admission closed".into());
            }
            let original = owned
                .session
                .as_ref()
                .ok_or("Original subnet session absent")?;
            let session = self
                .before_stop(async {
                    let state = service.state.lock().await;
                    let session = state
                        .sessions
                        .iter()
                        .find(|s| s.id == original.id)
                        .ok_or("Original subnet session disappeared")?;
                    if !same_session(original, session)
                        || !matches_session(&state, &self.context, session)
                        || !matches!(
                            session.status,
                            SessionStatus::Requested | SessionStatus::Open
                        )
                    {
                        return Err("Original subnet session or route changed".into());
                    }
                    Ok(session.clone())
                })
                .await?;
            if session.status == SessionStatus::Open
                && owned.packet.is_none()
                && self.enrollment.get().is_none()
            {
                let review = self
                    .before_stop(self.controller.review_subnet_packet_session(
                        &hex::encode(self.context.remote()),
                        &session.id,
                        self.context.terms.prefix,
                        self.context.terms.grant_revision,
                        self.context.consumer,
                    ))
                    .await?;
                // These waits precede enrollment publication; the existing API has no
                // await after it publishes/spawns the original packet owner.
                let packet = self
                    .before_stop(self.controller.start_subnet_packet_session(review))
                    .await?;
                let peer = packet.original_enrollment();
                owned.packet = Some(packet);
                self.enrollment
                    .set(peer)
                    .map_err(|_| "Original subnet enrollment already retained")?;
                if *self.stop.borrow() {
                    self.request_stop();
                    return Err("Subnet stopped during enrollment".into());
                }
                self.phase(Phase::Negotiating);
            }
            if let Some(packet) = &owned.packet {
                let status = packet.status()?;
                if let Some(error) = status.error {
                    return Err(error);
                }
                if status.stopping {
                    return Err("Original subnet packet admission stopped".into());
                }
                if status.negotiated {
                    self.before_stop(packet.validate_current()).await?;
                    if self.decision == Decision::PlatformConsumer {
                        let packet = owned
                            .packet
                            .take()
                            .ok_or("Original negotiated packet missing")?;
                        let prepared = self.before_stop(packet.into_native_writer()).await?;
                        self.update_intent(service, owned, |journal, intent| {
                            journal.mark_native_entered(intent)
                        })
                        .await?;
                        self.platform
                            .set(platform::PlatformNative::new(prepared)?)
                            .map_err(|_| "Original platform Consumer already retained")?;
                        self.platform_ready.notify_waiters();
                        self.phase(Phase::AwaitingConsent);
                    } else {
                        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
                        {
                            let packet = owned
                                .packet
                                .take()
                                .ok_or("Original negotiated packet missing")?;
                            let prepared = self.before_stop(packet.into_native_writer()).await?;
                            self.update_intent(service, owned, |journal, intent| {
                                journal.mark_native_entered(intent)
                            })
                            .await?;
                            let native = prepared.start_linux_native()?;
                            self.native
                                .set(native)
                                .map_err(|_| "Original native consumer already retained")?;
                            if *self.stop.borrow() {
                                self.request_stop();
                                return Err("Subnet stopped during native start".into());
                            }
                            self.phase(Phase::PreparingNative);
                        }
                        #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
                        return Err("Native subnet Router is unavailable on this platform".into());
                    }
                }
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            if let Some(native) = self.native.get() {
                let status = native.snapshot()?;
                if let Some(error) = status
                    .operation_error
                    .clone()
                    .or(status.cleanup_error.clone())
                {
                    return Err(error);
                }
                use packets::DeviceSubnetConsumerPhase as NativePhase;
                self.phase(match status.phase {
                    NativePhase::Preparing => Phase::PreparingNative,
                    NativePhase::AwaitingConsent => Phase::AwaitingConsent,
                    NativePhase::Prepared => Phase::PreparingNative,
                    NativePhase::EnabledReceipt => Phase::EnabledReceipt,
                    NativePhase::CleanupPending | NativePhase::Closed => {
                        return Err("Original native consumer ended".into());
                    }
                });
                self.status.lock().unwrap_or_else(|e| e.into_inner()).native = Some(status);
            }
            if let Some(platform) = self.platform.get()
                && let Some(status) = platform.status()?
            {
                if status.stopping || status.writer_joined {
                    return Err("Original platform Consumer ended".into());
                }
                // Activation is a local lease receipt, not proof of OS route installation.
                self.phase(Phase::EnabledReceipt);
            }
            if Instant::now() >= deadline
                && !matches!(
                    self.snapshot()?.phase,
                    Phase::NegotiatedNoNative
                        | Phase::PreparingNative
                        | Phase::AwaitingConsent
                        | Phase::EnabledReceipt
                )
            {
                return Err("Original subnet session negotiation timed out".into());
            }
            self.before_stop(async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok(())
            })
            .await?;
        }
    }
    async fn cleanup(&self, service: &CenteralService, owned: &mut Owned) -> Result<()> {
        self.request_stop();
        if owned.retired {
            return Ok(());
        }
        {
            let state = service.state.lock().await;
            let local = if self.context.consumer {
                self.context.terms.consumer
            } else {
                self.context.terms.router
            };
            if crate::service::decode_public_key(&state.local_public_key)?
                != self.context.terms.account
                || crate::service::decode_public_key(&state.current_device_id)? != local
                || state.apps.iter().any(|app| {
                    app.id == self.context.registration.id && app != &self.context.registration
                })
            {
                return Err(
                    "Original subnet cleanup account, local identity or app changed".into(),
                );
            }
            let journal = self
                .owner
                .subnet_sessions_locked(service, &state, false)?
                .ok_or("Original subnet journal absent")?;
            if let Some(pending) = &owned.pending_intent {
                let (intent, retired) = pending.resolve(&journal)?;
                owned.intent = intent;
                owned.retired = retired;
                owned.pending_intent = None;
                if retired {
                    return Ok(());
                }
            }
            if owned.intent.terminal && journal.is_retired(&owned.intent.operation) {
                owned.retired = true;
                return Ok(());
            }
            if !journal.records().any(|intent| intent == &owned.intent) {
                return Err("Original subnet cleanup intent changed".into());
            }
        }
        let mut errors = Vec::new();
        if let Some(platform) = self.platform.get() {
            match platform.finish().await {
                Err(error) => errors.push(error),
                Ok(()) if !owned.intent.native_joined => {
                    self.update_intent(service, owned, |journal, intent| {
                        journal.mark_native_joined(intent)
                    })
                    .await?;
                }
                Ok(()) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if let Some(native) = self.native.get() {
            match native.join().await {
                Err(error) => errors.push(error),
                Ok(()) if !owned.intent.native_joined => {
                    self.update_intent(service, owned, |journal, intent| {
                        journal.mark_native_joined(intent)
                    })
                    .await?;
                }
                Ok(()) => {}
            }
            if let Ok(status) = native.snapshot() {
                if let Some(error) = &status.operation_error {
                    self.record_operation_error(error.clone());
                }
                self.status.lock().unwrap_or_else(|e| e.into_inner()).native = Some(status);
            }
        }
        let recovering = self.authority.is_none();
        if !owned.intent.terminal
            && self.context.consumer
            && owned.session.is_none()
            && (owned.mutation_started || (recovering && owned.intent.entered))
        {
            match service
                .handle(
                    &self.context.registration.id,
                    Request::GetSessionOperation {
                        operation: owned.intent.operation.clone(),
                    },
                )
                .await
            {
                Response::SessionOperation(Some(session)) => {
                    let state = service.state.lock().await;
                    if current_owned_session(&state, &self.context, &session).is_none()
                        || owned
                            .intent
                            .session
                            .as_ref()
                            .is_some_and(|id| id != &session.id)
                    {
                        return Err("Original subnet operation resolved to different ownership; not closing it".into());
                    }
                    drop(state);
                    owned.session = Some(session);
                    owned.session_verified = true;
                }
                Response::SessionOperation(None)
                    if owned.intent.session.is_none()
                        && (owned.mutation_finished || recovering) => {}
                _ => {
                    return Err(
                        "Original subnet Open outcome is unresolved; ownership retained".into(),
                    );
                }
            }
        }
        if recovering
            && !owned.intent.terminal
            && !self.context.consumer
            && owned.session.is_none()
            && let Some(id) = &owned.intent.session
        {
            let state = service.state.lock().await;
            let session = state
                .sessions
                .iter()
                .find(|row| &row.id == id)
                .ok_or("Saved incoming subnet session absent; cleanup retained")?;
            if !matches_session(&state, &self.context, session) {
                return Err("Saved incoming subnet identity differs; not closing it".into());
            }
            owned.session = Some(session.clone());
            owned.session_verified = true;
        }
        // An incoming review that never durably bound its session did not enter
        // Accept. Do not introduce an unjournaled Close merely because it was reviewed.
        if let Some(original) = &owned.session
            && (self.context.consumer || owned.intent.session.as_ref() == Some(&original.id))
        {
            let state = service.state.lock().await;
            let current = state.sessions.iter().find(|s| s.id == original.id);
            if !owned.session_verified {
                if current_owned_session(&state, &self.context, original).is_none() {
                    return Err("Unverified subnet session outcome retained; not closing it".into());
                }
                owned.session_verified = true;
            }
            let terminal = terminal_session(original, current);
            if !terminal
                && current.is_none_or(|s| {
                    !same_session(original, s) || !matches_session(&state, &self.context, s)
                })
            {
                return Err(
                    "Original subnet session identity is unresolved; not closing a replacement"
                        .into(),
                );
            }
            drop(state);
            if !terminal
                && service
                    .handle(
                        &self.context.registration.id,
                        Request::CloseSession {
                            session_id: original.id.clone(),
                        },
                    )
                    .await
                    != Response::Applied
            {
                errors.push("Original subnet durable session closure is unconfirmed".into());
            }
            let state = service.state.lock().await;
            if !terminal_session(
                original,
                state.sessions.iter().find(|s| s.id == original.id),
            ) {
                errors.push("Original subnet session has no exact terminal record".into());
            }
        }
        // An unresolved native join can leave the enrollment settlement wait open.
        // Retain that debt without blocking forever on a dependent join.
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        if let Some(peer) = self.enrollment.get()
            && let Err(error) = peer.join().await
        {
            errors.push(error);
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        if owned.intent.native_entered && !owned.intent.native_joined {
            if self.enrollment.get().is_some() {
                // This exact retained enrollment also joins its registered native
                // consumer, including a lost public start result. Recovery has none.
                self.update_intent(service, owned, |journal, intent| {
                    journal.mark_native_joined(intent)
                })
                .await?;
            } else {
                return Err("Original native subnet cleanup remains unresolved; saved session closure is insufficient".into());
            }
        }
        owned.packet.take();
        if !owned.intent.terminal {
            self.update_intent(service, owned, |journal, intent| {
                journal.mark_terminal(intent)
            })
            .await?;
        }
        let prefix = {
            let state = service.state.lock().await;
            self.owner
                .subnet_sessions_locked(service, &state, false)?
                .ok_or("Original subnet journal absent")?
                .retirement_prefix()
        };
        if let Some((namespace, through)) = prefix {
            if service
                .handle(
                    &self.context.registration.id,
                    Request::RetireSessionOperationsThrough { namespace, through },
                )
                .await
                != Response::Applied
            {
                return Err("Original subnet retirement acknowledgement is unconfirmed".into());
            }
            let state = service.state.lock().await;
            let old = self
                .owner
                .subnet_sessions_locked(service, &state, false)?
                .ok_or("Original subnet journal absent")?;
            // Another original worker may have acknowledged this same prefix while
            // the service request was pending. Never move the durable fence backward.
            if old
                .records()
                .any(|intent| intent.operation.sequence <= through)
            {
                let mut next = old.clone();
                next.acknowledge_retirement(through)?;
                self.owner
                    .save_subnet_sessions_locked(service, &state, &old, &next)?;
            }
        }
        let state = service.state.lock().await;
        let journal = self
            .owner
            .subnet_sessions_locked(service, &state, false)?
            .ok_or("Original subnet journal absent")?;
        if journal
            .records()
            .any(|intent| intent.operation == owned.intent.operation)
        {
            return Err(
                "Original subnet terminal operation awaits earlier retirement prefix".into(),
            );
        }
        owned.retired = true;
        Ok(())
    }
    /// The caller may cancel this future; the original job and Owned capabilities
    /// remain in this Worker. No caller_control lock is needed by its cleanup.
    pub(super) async fn join(self: &Arc<Self>, service: &CenteralService) -> Outcome {
        self.request_stop();
        let mut job = self.job.lock().await;
        job.join().await;
        if job.ownership_missing {
            self.record_operation_error(
                job.panic
                    .clone()
                    .unwrap_or_else(|| "Original worker ownership is unresolved".into()),
            );
            self.record_cleanup(Err("Missing original worker prevents cleanup replay".into()));
            let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            return Outcome {
                operation: status.operation.clone(),
                operation_error: status.operation_error.clone(),
                cleanup_error: status.cleanup_error.clone(),
                whole_joined: false,
            };
        }
        let needs_cleanup = !self.owned.lock().await.retired;
        if needs_cleanup {
            // Cleanup mutations belong to another retained original task, never
            // the cancellable join caller. Cancellation preserves this handle.
            let running = self.clone();
            let service = service.clone();
            job.joined = false;
            job.started = true;
            job.task = Some(tokio::spawn(async move {
                let mut owned = running.owned.lock().await;
                let result = running.cleanup(&service, &mut owned).await;
                running.record_cleanup(result);
            }));
            job.join().await;
        }
        let owned = self.owned.lock().await;
        if let Some(error) = &job.panic {
            self.record_operation_error(error.clone());
        }
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.whole_joined =
            job.joined && !job.ownership_missing && owned.retired && status.cleanup_error.is_none();
        status.phase = if status.whole_joined {
            Phase::Closed
        } else {
            Phase::CleanupPending
        };
        Outcome {
            operation: status.operation.clone(),
            operation_error: status.operation_error.clone(),
            cleanup_error: status.cleanup_error.clone(),
            whole_joined: status.whole_joined,
        }
    }
    /// A decline is finite. Waiting for its existing task does not cancel the
    /// pending decision; explicit Stop and lost-delivery recovery remain available.
    pub(super) async fn finish_decline(&self) -> Result<()> {
        if self.decision != Decision::Decline {
            return Err("Original operation is not a decline".into());
        }
        self.job.lock().await.join().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::SessionRoute;
    use centeral_sdk::subnet::Ipv4Prefix;
    use std::net::Ipv4Addr;

    fn fixture(consumer: bool) -> (Context, SessionRecord, ServiceState) {
        let context = Context {
            provider: "11".repeat(16),
            epoch: 1,
            generation: 2,
            book_revision: 3,
            checkpoint_revision: 4,
            registration: packets::registration(),
            terms: packets::SessionTerms {
                account: [1; 32],
                consumer: [2; 32],
                router: [3; 32],
                consumer_address: Ipv4Addr::new(100, 64, 0, 2),
                prefix: Ipv4Prefix::new(Ipv4Addr::new(192, 168, 50, 0), 24).unwrap(),
                grant_revision: 1,
                publication_revision: 1,
                expires_at_ms: u64::MAX,
            },
            consumer,
        };
        let record = SessionRecord {
            id: "owned-subnet-session".into(),
            owner_app: context.registration.id.clone(),
            target: Target::device(hex::encode([3; 32])),
            protocol: context.registration.protocols[0].clone(),
            transport: SessionTransport::Datagram,
            status: SessionStatus::Requested,
            metadata: session_metadata(&context.terms).unwrap(),
            created_at: 9,
        };
        let route = SessionRoute {
            controlled: None,
            account_public_key: hex::encode([1; 32]),
            device_id: Some(hex::encode(context.remote())),
            initiated_by_local: consumer,
            status: SessionStatus::Requested,
        };
        let mut state = ServiceState::default();
        state.session_routes.insert(record.id.clone(), vec![route]);
        state.sessions.push(record.clone());
        state.local_public_key = hex::encode(context.terms.account);
        let local = if consumer {
            context.terms.consumer
        } else {
            context.terms.router
        };
        state.current_device_id = hex::encode(local);
        for key in [local, context.remote()] {
            state.devices.push(centeral_sdk::protocol::DeviceRecord {
                id: hex::encode(key),
                name: "owned fixture".into(),
                platform: "fixture".into(),
                added_at: 1,
                last_seen_at: 1,
                current: key == local,
                revoked: false,
            });
        }
        state.apps.push(context.registration.clone());
        (context, record, state)
    }
    #[test]
    fn session_requires_canonical_terms_and_exact_authenticated_direction() {
        for consumer in [true, false] {
            let (context, record, mut state) = fixture(consumer);
            assert!(matches_session(&state, &context, &record));
            state.session_routes.get_mut(&record.id).unwrap()[0].initiated_by_local = !consumer;
            assert!(!matches_session(&state, &context, &record));
        }
        let (context, mut record, state) = fixture(true);
        record.metadata.insert("extra".into(), "authority".into());
        assert!(!matches_session(&state, &context, &record));
        record.metadata = session_metadata(&context.terms).unwrap();
        record.protocol = "centeral.mesh.ip.v1".into();
        assert!(!matches_session(&state, &context, &record));
    }
    #[test]
    fn incoming_review_rejects_replaced_requests_and_foreign_or_ambiguous_routes() {
        let (context, original, state) = fixture(false);
        assert!(check_incoming(&state, &context, &original).is_ok());
        let mut changed = state.clone();
        changed.sessions[0].created_at += 1;
        assert!(check_incoming(&changed, &context, &original).is_err());
        changed = state.clone();
        changed.sessions.push(original.clone());
        assert!(check_incoming(&changed, &context, &original).is_err());
        changed = state.clone();
        changed.sessions[0].status = SessionStatus::Open;
        assert!(check_incoming(&changed, &context, &original).is_err());
        changed = state.clone();
        changed.session_routes.get_mut(&original.id).unwrap()[0].initiated_by_local = true;
        assert!(check_incoming(&changed, &context, &original).is_err());
        changed = state.clone();
        changed.session_routes.get_mut(&original.id).unwrap()[0].account_public_key =
            hex::encode([8; 32]);
        assert!(check_incoming(&changed, &context, &original).is_err());
        changed = state.clone();
        changed.session_routes.get_mut(&original.id).unwrap()[0].device_id =
            Some(hex::encode([8; 32]));
        assert!(check_incoming(&changed, &context, &original).is_err());
        changed = state.clone();
        let route = changed.session_routes[&original.id][0].clone();
        changed
            .session_routes
            .get_mut(&original.id)
            .unwrap()
            .push(route);
        assert!(check_incoming(&changed, &context, &original).is_err());
        let mut outgoing = context;
        outgoing.consumer = true;
        assert!(check_incoming(&state, &outgoing, &original).is_err());
    }
    #[test]
    fn incoming_terms_are_bounded_canonical_and_match_current_publication_in_full() {
        let (context, original, state) = fixture(false);
        let mut changed = original.clone();
        changed.metadata.get_mut(TERMS_KEY).unwrap().push(' ');
        assert!(incoming_terms(&changed).is_err());
        changed = original.clone();
        changed.metadata.insert("extra".into(), "authority".into());
        assert!(incoming_terms(&changed).is_err());
        changed = original.clone();
        changed.metadata.insert(TERMS_KEY.into(), " ".repeat(4097));
        assert!(incoming_terms(&changed).is_err());
        let mut terms = context.terms.clone();
        terms.grant_revision = 0;
        changed.metadata = session_metadata(&terms).unwrap();
        assert!(incoming_terms(&changed).is_err());
        for field in 0..4 {
            let mut current = context.clone();
            match field {
                0 => current.terms.publication_revision += 1,
                1 => current.terms.expires_at_ms -= 1,
                2 => current.terms.consumer_address = Ipv4Addr::new(100, 64, 0, 4),
                _ => current.terms.account = [7; 32],
            }
            assert!(check_incoming(&state, &current, &original).is_err());
        }
    }
    #[test]
    fn router_registry_retirement_closes_identity_and_membership_admission() {
        let (context, original, state) = fixture(false);
        assert!(registry_current(&state, &context, true, Some(&original)));
        for field in 0..4 {
            let mut changed = state.clone();
            match field {
                0 => changed.local_public_key = hex::encode([8; 32]),
                1 => changed.current_device_id = hex::encode([8; 32]),
                2 => changed.devices[0].revoked = true,
                _ => changed.devices[1].revoked = true,
            }
            assert!(!registry_current(&changed, &context, true, Some(&original)));
        }
    }
    #[test]
    fn ambiguous_or_foreign_route_never_qualifies_for_original_cleanup() {
        let (context, record, mut state) = fixture(true);
        let original = state.session_routes[&record.id][0].clone();
        state
            .session_routes
            .get_mut(&record.id)
            .unwrap()
            .push(original.clone());
        assert!(!matches_session(&state, &context, &record));
        state
            .session_routes
            .insert(record.id.clone(), vec![original]);
        state.session_routes.get_mut(&record.id).unwrap()[0].account_public_key =
            hex::encode([7; 32]);
        assert!(!matches_session(&state, &context, &record));
    }
    #[test]
    fn terminal_observation_needs_original_identity_not_absence_or_same_id() {
        let (_, original, _) = fixture(true);
        assert!(!terminal_session(&original, None));
        assert!(!terminal_session(&original, Some(&original)));
        let mut terminal = original.clone();
        terminal.status = SessionStatus::Closed;
        assert!(terminal_session(&original, Some(&terminal)));
        terminal.created_at += 1;
        assert!(!terminal_session(&original, Some(&terminal)));
        terminal = original.clone();
        terminal.status = SessionStatus::Rejected;
        assert!(terminal_session(&original, Some(&terminal)));
        terminal.metadata.clear();
        assert!(!terminal_session(&original, Some(&terminal)));
    }
    #[test]
    fn delayed_open_or_get_reply_allows_exact_current_status_progress() {
        let (context, reply, mut state) = fixture(true);
        state.sessions[0].status = SessionStatus::Open;
        state.session_routes.get_mut(&reply.id).unwrap()[0].status = SessionStatus::Open;
        assert_eq!(
            current_owned_session(&state, &context, &reply)
                .unwrap()
                .status,
            SessionStatus::Open
        );
        state.sessions[0].status = SessionStatus::Closed;
        state.session_routes.get_mut(&reply.id).unwrap()[0].status = SessionStatus::Closed;
        assert_eq!(
            current_owned_session(&state, &context, &reply)
                .unwrap()
                .status,
            SessionStatus::Closed
        );
        state.sessions[0].created_at += 1;
        assert!(current_owned_session(&state, &context, &reply).is_none());
    }
    #[test]
    fn uncertain_publication_accepts_only_exact_retained_predecessor_or_successor() {
        let (context, _, _) = fixture(true);
        let mut old =
            store::SubnetSessionJournal::new(context.terms.account, context.terms.consumer);
        let before = old.allocate(context).unwrap();
        let mut next = old.clone();
        let after = next.enter(&before).unwrap();
        let pending = PendingIntent {
            before: before.clone(),
            after: after.clone(),
        };
        assert_eq!(pending.resolve(&old).unwrap(), (before, false));
        assert_eq!(pending.resolve(&next).unwrap(), (after.clone(), false));
        next.bind_session(&after, "unexpected-later-transition".into())
            .unwrap();
        assert!(pending.resolve(&next).is_err());
    }
    #[test]
    fn uncertain_terminal_publication_can_reconcile_only_its_exact_retired_namespace() {
        let (context, _, _) = fixture(true);
        let mut journal =
            store::SubnetSessionJournal::new(context.terms.account, context.terms.consumer);
        let before = journal.allocate(context.clone()).unwrap();
        let after = journal.mark_terminal(&before).unwrap();
        let pending = PendingIntent {
            before,
            after: after.clone(),
        };
        journal
            .acknowledge_retirement(after.operation.sequence)
            .unwrap();
        assert_eq!(pending.resolve(&journal).unwrap(), (after, true));
        let mut other =
            store::SubnetSessionJournal::new(context.terms.account, context.terms.consumer);
        let foreign = other.allocate(context).unwrap();
        other.mark_terminal(&foreign).unwrap();
        other
            .acknowledge_retirement(foreign.operation.sequence)
            .unwrap();
        assert!(pending.resolve(&other).is_err());
    }
    #[test]
    fn registry_events_allow_requested_open_and_progress_but_stop_on_terminal_or_replacement() {
        for consumer in [true, false] {
            let (context, original, mut state) = fixture(consumer);
            assert!(registry_current(&state, &context, true, Some(&original)));
            state.sessions[0].status = SessionStatus::Open;
            state.session_routes.get_mut(&original.id).unwrap()[0].status = SessionStatus::Open;
            state.devices[1].last_seen_at += 1;
            assert!(registry_current(&state, &context, true, Some(&original)));
            state.sessions[0].created_at += 1;
            assert!(!registry_current(&state, &context, true, Some(&original)));
            state.sessions[0].created_at = original.created_at;
            state.sessions[0].status = SessionStatus::Closed;
            state.session_routes.get_mut(&original.id).unwrap()[0].status = SessionStatus::Closed;
            assert!(!registry_current(&state, &context, true, Some(&original)));
        }
    }
    #[test]
    fn registry_events_fence_identity_membership_and_disclosed_registration() {
        let (context, _, state) = fixture(true);
        let mut changed = state.clone();
        changed.devices[1].revoked = true;
        assert!(!registry_current(&changed, &context, true, None));
        changed = state.clone();
        changed.local_public_key = hex::encode([7; 32]);
        assert!(!registry_current(&changed, &context, true, None));
        changed = state.clone();
        changed.current_device_id = hex::encode([7; 32]);
        assert!(!registry_current(&changed, &context, true, None));
        changed = state.clone();
        changed.apps.clear();
        assert!(registry_current(&changed, &context, false, None));
        assert!(!registry_current(&changed, &context, true, None));
        changed.apps.push(context.registration.clone());
        assert!(registry_current(&changed, &context, false, None));
        changed.apps[0].display_name.push_str(" changed");
        assert!(!registry_current(&changed, &context, false, None));
    }
    #[tokio::test]
    async fn cancelled_join_retains_original_job_then_joins_exact_task() {
        let (finish, receive) = tokio::sync::oneshot::channel();
        let mut job = Job {
            started: true,
            task: Some(tokio::spawn(async move {
                let _ = receive.await;
            })),
            ..Job::default()
        };
        let timeout = tokio::time::timeout(Duration::from_millis(10), job.join()).await;
        let retained = job.task.is_some() && !job.joined;
        let _ = finish.send(());
        job.join().await;
        assert!(timeout.is_err() && retained);
        assert!(job.joined && job.task.is_none() && job.panic.is_none());
        job.join().await;
        assert!(job.joined && job.panic.is_none());
    }
    #[tokio::test]
    async fn unstarted_owner_can_join_but_missing_started_task_retains_debt() {
        let mut unstarted = Job::default();
        unstarted.join().await;
        assert!(unstarted.joined && unstarted.panic.is_none());
        let mut missing = Job {
            started: true,
            ..Job::default()
        };
        missing.join().await;
        assert!(missing.joined && missing.panic.is_some() && missing.ownership_missing);
        missing.join().await;
        assert!(missing.panic.is_some());
    }
    #[tokio::test]
    async fn original_task_panic_is_joined_but_retains_distinct_operation_error() {
        let mut job = Job {
            started: true,
            task: Some(tokio::spawn(async {
                panic!("owned fixture failure");
            })),
            ..Job::default()
        };
        job.join().await;
        assert!(job.joined && job.task.is_none() && job.panic.is_some() && !job.ownership_missing);
        let retained = job.panic.clone();
        job.join().await;
        assert_eq!(job.panic, retained);
    }
}
