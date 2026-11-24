//! One Windows preparation ledger per original authenticated Provider generation.
#![forbid(unsafe_code)]

#[path = "windows_setup_retirement.rs"]
pub(super) mod setup_retirement;

use super::{
    CenteralService,
    windows_underlay_driver::{WindowsReservation, reserve},
};
use centeral_sdk::{
    protocol::{Response, SessionOperationId},
    underlay::{
        HandoffTicket, LeaseBinding, PrepareUnderlay, RetireUnderlayOperationsThrough,
        UnderlayPhase, UnderlayQuery, UnderlayRetirementQuery, UnderlayStatus,
        WindowsActivationReview, WindowsActivationUnavailableReason, WindowsBindUnderlayHelper,
        WindowsBoundUnderlayHelper, WindowsPipeName, WindowsPreparedUnderlay, WindowsProcessStamp,
        WindowsUnderlayProviderIdentity, WindowsUnderlayRequest, WindowsUnderlayResponse,
    },
};
use centeral_vpn::windows_helper_attachment::{
    PendingWindowsAttachment, from_sdk_stamp, to_sdk_pipe,
};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

const MAX_OPERATIONS: usize = 64;
const MAX_NAMESPACES: usize = 64;
const INCOMPLETE_BACKENDS: &str = "windows_adapter_dns_tcp_unavailable";
const CLEANUP_PENDING: &str = "windows_original_cleanup_pending";
const REVOKED: &str = "windows_preparation_revoked";
const EXPIRED: &str = "windows_attachment_expired";
const ATTACHMENT_REJECTED: &str = "windows_attachment_rejected";
type Outcome<T> = Result<T, &'static str>;
type OperationKey = (String, String, u64);
type NamespaceKey = (String, String);

#[derive(Default)]
struct Ledger {
    operations: BTreeMap<OperationKey, Arc<Operation>>,
    retired: BTreeMap<NamespaceKey, u64>,
    epoch: u64,
    shutting_down: bool,
}

fn key(app: &str, operation: &SessionOperationId) -> OperationKey {
    (app.into(), operation.namespace.clone(), operation.sequence)
}

impl Ledger {
    fn retired_through(&self, app: &str, namespace: &str) -> u64 {
        self.retired
            .get(&(app.into(), namespace.into()))
            .copied()
            .unwrap_or(0)
    }

    fn next_epoch(&mut self, operation: &OperationKey) -> Outcome<u64> {
        if operation.2 <= self.retired_through(&operation.0, &operation.1) {
            return Err("Windows underlay operation retired");
        }
        if self.operations.len() >= MAX_OPERATIONS
            || self
                .operations
                .values()
                .any(|operation| operation.status().phase != UnderlayPhase::Closed)
        {
            return Err("Windows underlay ledger full or original runtime busy");
        }
        self.epoch = self
            .epoch
            .checked_add(1)
            .ok_or("Windows underlay epoch exhausted")?;
        Ok(self.epoch)
    }
}

fn check_activation_ledger(ledger: &Ledger, app: &str, intent: &PrepareUnderlay) -> Outcome<()> {
    if ledger.shutting_down {
        return Err("Windows Provider is retiring");
    }
    if intent.operation_id.sequence <= ledger.retired_through(app, &intent.operation_id.namespace) {
        return Err("Windows underlay operation retired");
    }
    if ledger
        .operations
        .get(&key(app, &intent.operation_id))
        .is_some_and(|op| op.intent != *intent)
    {
        return Err("Windows operation intent conflict");
    }
    Ok(())
}

fn replay_prepared(
    original_intent: &PrepareUnderlay,
    original_receipt: &WindowsPreparedUnderlay,
    requested_intent: &PrepareUnderlay,
) -> Outcome<WindowsPreparedUnderlay> {
    if original_intent == requested_intent {
        Ok(original_receipt.clone())
    } else {
        Err("Windows operation intent conflict")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn open_window(deadline: Instant, stop: &watch::Receiver<bool>) -> Outcome<()> {
    if *stop.borrow() || stop.has_changed().is_err() {
        return Err(REVOKED);
    }
    if Instant::now() >= deadline {
        return Err(EXPIRED);
    }
    Ok(())
}

async fn in_window<T>(
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
    work: impl Future<Output = Outcome<T>>,
) -> Outcome<T> {
    open_window(deadline, stop)?;
    let result = tokio::select! { biased;
        _ = stop.wait_for(|stopped| *stopped) => Err(REVOKED),
        _ = tokio::time::sleep_until(deadline) => Err(EXPIRED),
        result = work => result,
    };
    open_window(deadline, stop)?;
    result
}

struct Operation {
    intent: PrepareUnderlay,
    prepared: WindowsPreparedUnderlay,
    reservation: Arc<WindowsReservation>,
    adapter: super::windows_adapter_stage::AdapterStage,
    profile: std::path::PathBuf,
    bootstrap: Mutex<
        Option<(
            super::windows_bootstrap_dns::BootstrapConsent,
            Arc<super::windows_bootstrap_dns::WindowsBootstrapDns>,
        )>,
    >,
    deadline: Instant,
    state: Mutex<Progress>,
    stop: watch::Sender<bool>,
    worker: AsyncMutex<Option<JoinHandle<()>>>,
}

struct Progress {
    status: UnderlayStatus,
    attach: Option<oneshot::Sender<PendingWindowsAttachment>>,
    bound: Option<(WindowsProcessStamp, WindowsPipeName)>,
}

impl Progress {
    fn bound_reply(
        &self,
        requested_child: &WindowsProcessStamp,
    ) -> Option<Outcome<WindowsBoundUnderlayHelper>> {
        self.bound.as_ref().map(|(child, pipe)| {
            if child != requested_child {
                return Err("Windows helper bind conflict");
            }
            Ok(WindowsBoundUnderlayHelper {
                child: child.clone(),
                pipe: pipe.clone(),
                status: self.status.clone(),
            })
        })
    }

    fn confirm_helper(&mut self) -> bool {
        if self.status.phase != UnderlayPhase::WaitingForHelper || self.bound.is_none() {
            return false;
        }
        self.status.helper_bound = true;
        true
    }

    fn finish_cleanup(&mut self, released: bool) {
        self.status.cleanup_pending = !released;
        self.status.phase = if released {
            UnderlayPhase::Closed
        } else {
            UnderlayPhase::CleanupPending
        };
        self.status
            .diagnostics
            .retain(|value| value != CLEANUP_PENDING);
        if !released {
            self.status.diagnostics.push(CLEANUP_PENDING.into());
        }
    }
}

impl Operation {
    fn status(&self) -> UnderlayStatus {
        lock(&self.state).status.clone()
    }

    /// Revocation precedes closing admission to the original worker.
    fn revoke(&self) {
        let mut progress = lock(&self.state);
        self.adapter.suspend_packets();
        self.reservation.revoke();
        self.stop.send_replace(true);
        lock(&self.bootstrap).take();
        if matches!(
            progress.status.phase,
            UnderlayPhase::WaitingForHelper | UnderlayPhase::Ready
        ) {
            progress.status.phase = UnderlayPhase::Closing;
        }
    }

    fn close(&self, diagnostic: &'static str) {
        self.adapter.finish_address_observation();
        self.revoke();
        let mut progress = lock(&self.state);
        progress.attach = None;
        if !progress
            .status
            .diagnostics
            .iter()
            .any(|value| value == diagnostic)
        {
            progress.status.diagnostics.push(diagnostic.into());
        }
    }

    async fn cleanup(&self) {
        let released = if self.adapter.activation_closed() {
            matches!(self.reservation.release_after_routes().await, Ok(true))
        } else {
            setup_retirement::release_original_after_setup(self.adapter.setup_retirement(), || {
                self.reservation.release_after_routes()
            })
            .await
        };
        lock(&self.state).finish_cleanup(released);
    }

    async fn join(&self) {
        let mut worker = self.worker.lock().await;
        if let Some(task) = worker.as_mut() {
            if task.await.is_err() {
                self.revoke();
                let mut progress = lock(&self.state);
                progress.attach = None;
                progress.finish_cleanup(false);
            }
            *worker = None;
        }
    }

    async fn retry_cleanup(self: &Arc<Self>) {
        let mut worker = self.worker.lock().await;
        if worker.as_ref().is_some_and(|task| !task.is_finished()) {
            // The original pipe and recovery read still belong to this worker.
            return;
        }
        if let Some(task) = worker.as_mut() {
            if task.await.is_err() {
                self.revoke();
                let mut progress = lock(&self.state);
                progress.attach = None;
                progress.finish_cleanup(false);
            }
            *worker = None;
        }
        if self.status().phase == UnderlayPhase::CleanupPending
            && (self.adapter.activation_closed() || self.adapter.setup_retirement().complete())
        {
            let operation = self.clone();
            *worker = Some(tokio::spawn(async move { operation.cleanup().await }));
        }
    }

    async fn revalidate_in_window(&self, stop: &mut watch::Receiver<bool>) -> Outcome<()> {
        in_window(self.deadline, stop, async {
            self.reservation.revalidate().await.map_err(|_| REVOKED)
        })
        .await
    }

    fn check_original_address_setup(&self) -> std::io::Result<()> {
        let (local, remote) = self
            .reservation
            .original_addresses()
            .map_err(std::io::Error::other)?;
        let bootstrap = lock(&self.bootstrap)
            .as_ref()
            .map(|(consent, _)| consent.server().ip());
        if centeral_vpn::windows_adapter_protocol::address_setup_collides(
            &self.intent.configuration,
            local.ip(),
            remote.ip(),
            bootstrap,
        ) {
            return Err(std::io::Error::other(
                "negotiated tunnel address overlaps the original Provider path",
            ));
        }
        Ok(())
    }

    async fn protect_activation_original(&self) -> std::io::Result<()> {
        let resolver = lock(&self.bootstrap)
            .as_ref()
            .map(|(_, resolver)| resolver.clone())
            .ok_or_else(|| std::io::Error::other("reviewed original bootstrap DNS unavailable"))?;
        self.check_original_address_setup()?;
        self.reservation
            .prepare_original_udp_and_dns(resolver.clone())
            .await
            .map_err(std::io::Error::other)?;
        resolver.validate_original()?;
        let mut progress = lock(&self.state);
        self.reservation
            .protection_current()
            .map_err(std::io::Error::other)?;
        if *self.stop.borrow()
            || progress.status.phase != UnderlayPhase::WaitingForHelper
            || !progress.status.helper_bound
        {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        progress.status.coverage_revision = 1;
        progress.status.phase = UnderlayPhase::Ready;
        Ok(())
    }

    async fn wait_for_helper(
        &self,
        mut stop: watch::Receiver<bool>,
        attachment: oneshot::Receiver<PendingWindowsAttachment>,
    ) -> Outcome<()> {
        self.revalidate_in_window(&mut stop).await?;
        let pending = in_window(self.deadline, &mut stop, async {
            attachment.await.map_err(|_| ATTACHMENT_REJECTED)
        })
        .await?;
        let peer = pending
            .accept(|| {
                self.reservation
                    .check_current()
                    .map_err(std::io::Error::other)
            })
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::Interrupted => REVOKED,
                std::io::ErrorKind::TimedOut => EXPIRED,
                _ => ATTACHMENT_REJECTED,
            })?;
        self.revalidate_in_window(&mut stop).await?;
        peer.revalidate().map_err(|_| REVOKED)?;
        let child = {
            let mut progress = lock(&self.state);
            open_window(self.deadline, &stop)?;
            if !progress.confirm_helper() {
                return Err(REVOKED);
            }
            progress.bound.as_ref().ok_or(REVOKED)?.0.clone()
        };
        self.adapter
            .drive(
                peer,
                &self.prepared.binding,
                &child,
                stop,
                self.deadline,
                &self.intent.configuration,
                || {
                    self.reservation
                        .check_current()
                        .map_err(std::io::Error::other)
                },
                || self.check_original_address_setup(),
                self.protect_activation_original(),
                || {
                    self.revoke();
                    lock(&self.state).finish_cleanup(false);
                },
            )
            .await
            .map_err(|_| "windows_adapter_stage_unsettled")?;
        Ok(())
    }
}

pub(super) struct WindowsUnderlay {
    identity: WindowsUnderlayProviderIdentity,
    lifecycle: AsyncMutex<()>,
    activation_probe: Arc<tokio::sync::Semaphore>,
    ledger: Mutex<Ledger>,
}

impl WindowsUnderlay {
    pub(super) fn new(identity: WindowsUnderlayProviderIdentity) -> Self {
        Self {
            identity,
            lifecycle: AsyncMutex::new(()),
            activation_probe: Arc::new(tokio::sync::Semaphore::new(1)),
            ledger: Mutex::new(Ledger::default()),
        }
    }

    fn original(&self, id: &str, generation: u64) -> Outcome<()> {
        if id == self.identity.provider_instance_id
            && generation == self.identity.provider_generation
        {
            Ok(())
        } else {
            Err("foreign Windows Provider generation")
        }
    }

    fn query(&self, app: &str, query: &UnderlayQuery) -> Outcome<Option<Arc<Operation>>> {
        self.original(&query.provider_instance_id, query.provider_generation)?;
        if !query.operation_id.is_valid() {
            return Err("invalid Windows operation identity");
        }
        Ok(lock(&self.ledger)
            .operations
            .get(&key(app, &query.operation_id))
            .cloned())
    }

    fn exact(&self, app: &str, binding: &LeaseBinding) -> Outcome<Arc<Operation>> {
        if !binding.is_valid() || binding.owner_app_id != app {
            return Err("invalid Windows underlay binding");
        }
        self.query(
            app,
            &UnderlayQuery {
                provider_instance_id: binding.provider_instance_id.clone(),
                provider_generation: binding.provider_generation,
                operation_id: binding.operation_id.clone(),
            },
        )?
        .filter(|operation| operation.prepared.binding == *binding)
        .ok_or("original Windows underlay binding unavailable")
    }

    fn check_intent(&self, intent: &PrepareUnderlay) -> Outcome<()> {
        self.original(&intent.provider_instance_id, intent.provider_generation)?;
        if !intent.operation_id.is_valid()
            || !(1..=120).contains(&intent.attach_timeout_secs)
            || intent.account_id != self.identity.account_id
            || intent.configuration.digest().ok().as_ref() != Some(&intent.config_digest)
        {
            return Err("invalid Windows preparation intent");
        }
        Ok(())
    }

    async fn review_activation(
        &self,
        service: &CenteralService,
        app: &str,
        intent: &PrepareUnderlay,
    ) -> Outcome<WindowsActivationReview> {
        self.check_intent(intent)?;
        let authority = service
            .vpn_authority
            .as_ref()
            .ok_or("Windows VPN authority unavailable")?;
        authority.validate_windows(app, intent).await?;
        let configuration = intent.configuration.clone();
        let review = if configuration.network.ipv6.is_none()
            && configuration
                .network
                .dns
                .iter()
                .all(std::net::IpAddr::is_ipv4)
        {
            let running = self
                .activation_probe
                .clone()
                .try_acquire_owned()
                .map_err(|_| "Windows DNS preflight busy")?;
            let profile = service.base_path.clone();
            let probe = tokio::task::spawn_blocking(move || {
                let _running = running;
                centeral_vpn::windows_nrpt_profile(&profile)?;
                centeral_vpn::windows_nrpt_probe(&configuration)
            });
            match tokio::time::timeout(Duration::from_secs(4), probe)
                .await
                .map_err(|_| "Windows DNS preflight timed out")?
                .map_err(|_| "Windows DNS preflight failed")?
            {
                Ok(()) => WindowsActivationReview::CanAttempt,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    WindowsActivationReview::Unavailable(
                        WindowsActivationUnavailableReason::CleanupNeeded,
                    )
                }
                Err(_) => WindowsActivationReview::Unavailable(
                    WindowsActivationUnavailableReason::DnsPolicyUnavailable,
                ),
            }
        } else {
            WindowsActivationReview::Unavailable(
                WindowsActivationUnavailableReason::DnsPolicyUnavailable,
            )
        };
        authority.validate_windows(app, intent).await?;
        check_activation_ledger(&lock(&self.ledger), app, intent)?;
        Ok(review)
    }

    async fn prepare(
        &self,
        service: &CenteralService,
        app: &str,
        intent: PrepareUnderlay,
    ) -> Outcome<WindowsPreparedUnderlay> {
        self.check_intent(&intent)?;
        let _lifecycle = self.lifecycle.lock().await;
        let operation_key = key(app, &intent.operation_id);
        let epoch = {
            let mut ledger = lock(&self.ledger);
            if let Some(existing) = ledger.operations.get(&operation_key) {
                return replay_prepared(&existing.intent, &existing.prepared, &intent);
            }
            if ledger.shutting_down {
                return Err("Windows Provider is retiring");
            }
            ledger.next_epoch(&operation_key)?
        };
        let mut lease = [0u8; 16];
        let mut ticket = [0u8; 32];
        getrandom::fill(&mut lease).map_err(|_| "Windows lease identity unavailable")?;
        getrandom::fill(&mut ticket).map_err(|_| "Windows handoff ticket unavailable")?;
        if ticket == [0; 32] {
            return Err("Windows handoff ticket unavailable");
        }
        let binding = LeaseBinding {
            provider_instance_id: intent.provider_instance_id.clone(),
            provider_generation: intent.provider_generation,
            account_id: intent.account_id.clone(),
            session_id: intent.session_id.clone(),
            owner_app_id: app.into(),
            peer_account_id: intent.peer_account_id.clone(),
            peer_id: intent.peer_id.clone(),
            operation_id: intent.operation_id.clone(),
            lease_id: hex::encode(lease),
            underlay_epoch: epoch,
            config_digest: intent.config_digest.clone(),
        };
        if !binding.is_valid() {
            return Err("invalid Windows lease binding");
        }
        let attach_timeout = Duration::from_secs(u64::from(intent.attach_timeout_secs));
        let reservation =
            tokio::time::timeout(attach_timeout, reserve(service, app, &intent, &binding))
                .await
                .map_err(|_| "Windows original reservation timed out")??;
        let prepared = WindowsPreparedUnderlay {
            binding: binding.clone(),
            ticket: HandoffTicket(ticket),
            attach_timeout_secs: intent.attach_timeout_secs,
        };
        let deadline = Instant::now() + attach_timeout;
        let (stop, stopped) = watch::channel(false);
        let (attach, attachment) = oneshot::channel();
        let operation = Arc::new(Operation {
            intent,
            prepared: prepared.clone(),
            reservation,
            adapter: Default::default(),
            profile: service.base_path.clone(),
            bootstrap: Mutex::new(None),
            deadline,
            state: Mutex::new(Progress {
                status: UnderlayStatus {
                    binding,
                    phase: UnderlayPhase::WaitingForHelper,
                    coverage_revision: 0,
                    helper_bound: false,
                    cleanup_pending: false,
                    diagnostics: Vec::new(),
                },
                attach: Some(attach),
                bound: None,
            }),
            stop,
            worker: AsyncMutex::new(None),
        });
        lock(&self.ledger)
            .operations
            .insert(operation_key, operation.clone());
        // This is a fresh lock. Do not introduce a cancellation point after reserve.
        let mut worker = operation
            .worker
            .try_lock()
            .expect("new Windows operation worker lock");
        let retained = operation.clone();
        *worker = Some(tokio::spawn(async move {
            // Keep the original pipe, helper and native handoff in this worker
            // until a qualified exact terminal receipt or retained debt.
            let diagnostic = retained
                .wait_for_helper(stopped, attachment)
                .await
                .err()
                .unwrap_or_else(|| {
                    if retained.adapter.is_ipv4_activation() {
                        "windows_ipv4_activation_ended"
                    } else {
                        INCOMPLETE_BACKENDS
                    }
                });
            retained.close(diagnostic);
            retained.cleanup().await;
        }));
        Ok(prepared)
    }

    async fn bind(
        &self,
        app: &str,
        helper: WindowsBindUnderlayHelper,
    ) -> Outcome<WindowsBoundUnderlayHelper> {
        if !helper.child.is_well_formed() {
            return Err("invalid Windows helper process stamp");
        }
        let operation = self.exact(app, &helper.binding)?;
        if let Some(reply) = lock(&operation.state).bound_reply(&helper.child) {
            return reply;
        }
        let mut stop = operation.stop.subscribe();
        let validation = operation.revalidate_in_window(&mut stop).await;
        let mut progress = lock(&operation.state);
        if let Some(reply) = progress.bound_reply(&helper.child) {
            return reply;
        }
        validation?;
        open_window(operation.deadline, &stop)?;
        if progress.status.phase != UnderlayPhase::WaitingForHelper {
            return Err(REVOKED);
        }
        let child = from_sdk_stamp(&helper.child);
        let pending = PendingWindowsAttachment::bind(
            helper.binding,
            operation.prepared.ticket.clone(),
            &child,
            operation.deadline,
            operation.stop.subscribe(),
        )
        .map_err(|_| "Windows original helper pipe unavailable")?;
        open_window(operation.deadline, &stop)?;
        let pipe = to_sdk_pipe(pending.name());
        if pipe.nonce == [0; 32] {
            return Err("Windows original helper pipe unavailable");
        }
        progress
            .attach
            .take()
            .ok_or("Windows attachment unavailable")?
            .send(pending)
            .map_err(|_| "Windows attachment window closed")?;
        progress.bound = Some((helper.child.clone(), pipe.clone()));
        Ok(WindowsBoundUnderlayHelper {
            child: helper.child,
            pipe,
            status: progress.status.clone(),
        })
    }

    async fn stop(&self, app: &str, binding: &LeaseBinding) -> Outcome<UnderlayStatus> {
        let _lifecycle = self.lifecycle.lock().await;
        let original = self.exact(app, binding)?;
        original.adapter.request_activation_close();
        original.revoke();
        original.retry_cleanup().await;
        Ok(original.status())
    }

    fn retired_through(&self, app: &str, query: &UnderlayRetirementQuery) -> Outcome<u64> {
        self.original(&query.provider_instance_id, query.provider_generation)?;
        if !SessionOperationId::valid_namespace(&query.namespace) {
            return Err("invalid Windows retirement namespace");
        }
        Ok(lock(&self.ledger).retired_through(app, &query.namespace))
    }

    async fn retire(
        &self,
        service: &CenteralService,
        app: &str,
        retirement: RetireUnderlayOperationsThrough,
    ) -> Outcome<()> {
        let _lifecycle = self.lifecycle.lock().await;
        let query = UnderlayRetirementQuery {
            provider_instance_id: retirement.provider_instance_id,
            provider_generation: retirement.provider_generation,
            namespace: retirement.namespace,
        };
        let previous = self.retired_through(app, &query)?;
        if retirement.through == 0 {
            return Err("invalid Windows retirement prefix");
        }
        if retirement.through <= previous {
            return Ok(());
        }
        let namespace_key = (app.into(), query.namespace);
        let in_prefix = |key: &OperationKey| {
            key.0 == namespace_key.0 && key.1 == namespace_key.1 && key.2 <= retirement.through
        };
        let original = {
            let ledger = lock(&self.ledger);
            if previous == 0 && ledger.retired.len() >= MAX_NAMESPACES {
                return Err("Windows retirement ledger full");
            }
            let mut original = Vec::new();
            for (key, operation) in &ledger.operations {
                if in_prefix(key) {
                    if operation.status().phase != UnderlayPhase::Closed {
                        return Err("Windows retirement includes incomplete cleanup");
                    }
                    original.push(operation.clone());
                }
            }
            original
        };
        for operation in &original {
            operation.join().await;
            if operation.status().phase != UnderlayPhase::Closed {
                return Err("Windows retirement includes incomplete cleanup");
            }
        }
        let sessions: Vec<_> = original
            .iter()
            .map(|operation| operation.prepared.binding.session_id.clone())
            .collect();
        let authority = service
            .vpn_authority
            .as_ref()
            .ok_or("Windows VPN authority unavailable")?;
        authority
            .retire_closed_windows_sessions(app, &sessions)
            .await?;
        let mut ledger = lock(&self.ledger);
        ledger.operations.retain(|key, _| !in_prefix(key));
        ledger.retired.insert(namespace_key, retirement.through);
        Ok(())
    }

    fn revoke_where(&self, matches: impl Fn(&LeaseBinding) -> bool) {
        let ledger = lock(&self.ledger);
        for operation in ledger.operations.values() {
            if matches(&operation.prepared.binding) {
                operation.revoke();
            }
        }
    }

    pub(super) fn suspend_session(&self, session_id: &str) {
        self.revoke_where(|binding| binding.session_id == session_id);
    }

    pub(super) fn suspend_all(&self) {
        self.revoke_where(|_| true);
    }

    pub(super) async fn shutdown(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().await;
        let operations: Vec<_> = {
            let mut ledger = lock(&self.ledger);
            ledger.shutting_down = true;
            ledger.operations.values().cloned().collect()
        };
        for operation in &operations {
            operation.adapter.request_activation_close();
            operation.revoke();
            operation.retry_cleanup().await;
            // A live original recovery can outlast this barrier. Preserve its
            // retained JoinHandle and return debt so shutdown can retry later.
            let _ = tokio::time::timeout(Duration::from_secs(10), operation.join()).await;
        }
        if operations
            .iter()
            .any(|operation| operation.status().phase != UnderlayPhase::Closed)
        {
            return Err(CLEANUP_PENDING.into());
        }
        Ok(())
    }

    pub(super) async fn handle(
        &self,
        service: &CenteralService,
        app: &str,
        request: WindowsUnderlayRequest,
    ) -> Response {
        use WindowsUnderlayRequest as Request;
        use WindowsUnderlayResponse as Reply;
        let response = match request {
            Request::Identity => Ok(Reply::Identity(self.identity.clone())),
            Request::ReviewActivation { intent } => self
                .review_activation(service, app, &intent)
                .await
                .map(|review| match review {
                    WindowsActivationReview::CanAttempt => Reply::ActivationCanAttempt {
                        owner_app_id: app.into(),
                        intent,
                    },
                    WindowsActivationReview::Unavailable(reason) => Reply::ActivationUnavailable {
                        owner_app_id: app.into(),
                        intent,
                        reason,
                    },
                }),
            Request::Prepare { intent } => self
                .prepare(service, app, intent)
                .await
                .map(Reply::Prepared),
            Request::Bind { helper } => self.bind(app, helper).await.map(Reply::Bound),
            Request::Get { query } => self.query(app, &query).map(|operation| Reply::Status {
                owner_app_id: app.into(),
                query,
                status: operation.map(|operation| operation.status()),
            }),
            Request::Stop { binding } => self.stop(app, &binding).await.map(Reply::Stopped),
            Request::Retire { retirement } => self
                .retire(service, app, retirement.clone())
                .await
                .map(|()| Reply::Retired {
                    owner_app_id: app.into(),
                    retirement,
                }),
            Request::RetiredThrough { query } => {
                self.retired_through(app, &query)
                    .map(|through| Reply::RetiredThrough {
                        owner_app_id: app.into(),
                        query,
                        through,
                    })
            }
        };
        match response {
            Ok(response) => Response::WindowsUnderlay(response),
            Err(error) => super::rejected("windows_underlay", error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMESPACE: &str = "0123456789abcdef0123456789abcdef";

    fn fixture() -> (PrepareUnderlay, WindowsPreparedUnderlay) {
        let configuration: centeral_sdk::vpn::ClientConfiguration =
            serde_json::from_value(serde_json::json!({
                "network": { "mtu": 1280, "ipv4": "10.44.0.2", "ipv6": null, "dns": ["1.1.1.1"] },
                "access": "internet_only",
                "expires_at_unix_seconds": 1,
                "dns_policy": "exit_only"
            }))
            .unwrap();
        let binding = LeaseBinding {
            provider_instance_id: "provider".into(),
            provider_generation: 2,
            account_id: "account".into(),
            session_id: "session".into(),
            owner_app_id: "owner".into(),
            peer_account_id: "peer".into(),
            peer_id: "device".into(),
            operation_id: SessionOperationId {
                namespace: NAMESPACE.into(),
                sequence: 7,
            },
            lease_id: "lease".into(),
            underlay_epoch: 9,
            config_digest: configuration.digest().unwrap(),
        };
        let intent = PrepareUnderlay {
            provider_instance_id: binding.provider_instance_id.clone(),
            provider_generation: binding.provider_generation,
            account_id: binding.account_id.clone(),
            session_id: binding.session_id.clone(),
            peer_account_id: binding.peer_account_id.clone(),
            peer_id: binding.peer_id.clone(),
            operation_id: binding.operation_id.clone(),
            config_digest: binding.config_digest.clone(),
            configuration,
            attach_timeout_secs: 20,
        };
        let prepared = WindowsPreparedUnderlay {
            binding,
            ticket: HandoffTicket([19; 32]),
            attach_timeout_secs: 20,
        };
        (intent, prepared)
    }

    #[test]
    fn activation_review_is_read_only_and_respects_original_retirement() {
        use centeral_sdk::vpn::ClientDnsPolicy;
        let (mut intent, _) = fixture();
        let mut ledger = Ledger::default();
        for policy in [
            ClientDnsPolicy::ExitOnly,
            ClientDnsPolicy::PreserveSplitDomains,
        ] {
            intent.configuration.dns_policy = policy;
            intent.config_digest = intent.configuration.digest().unwrap();
            assert_eq!(check_activation_ledger(&ledger, "owner", &intent), Ok(()));
        }
        assert!(ledger.operations.is_empty());
        assert_eq!(ledger.epoch, 0);
        ledger.retired.insert(
            ("owner".into(), NAMESPACE.into()),
            intent.operation_id.sequence,
        );
        assert!(check_activation_ledger(&ledger, "owner", &intent).is_err());
        assert!(check_activation_ledger(&ledger, "other", &intent).is_ok());
        ledger.shutting_down = true;
        assert!(check_activation_ledger(&ledger, "other", &intent).is_err());
    }

    #[test]
    fn identical_replay_uses_original_binding_and_ticket() {
        let (intent, prepared) = fixture();
        assert_eq!(
            replay_prepared(&intent, &prepared, &intent),
            Ok(prepared.clone())
        );
        let mut changed = intent.clone();
        changed.attach_timeout_secs += 1;
        assert!(replay_prepared(&intent, &prepared, &changed).is_err());
    }

    #[test]
    fn retirement_rejects_delayed_operations_and_unallocated_holes_for_exact_owner() {
        let mut ledger = Ledger::default();
        ledger.retired.insert(("owner".into(), NAMESPACE.into()), 7);
        let (mut intent, _) = fixture();
        assert!(
            ledger
                .next_epoch(&key("owner", &intent.operation_id))
                .is_err()
        );
        intent.operation_id.sequence = 1;
        assert!(
            ledger
                .next_epoch(&key("owner", &intent.operation_id))
                .is_err()
        );
        assert_eq!(
            ledger.next_epoch(&key("other", &intent.operation_id)),
            Ok(1)
        );
        intent.operation_id.sequence = 8;
        assert_eq!(
            ledger.next_epoch(&key("owner", &intent.operation_id)),
            Ok(2)
        );
    }

    #[tokio::test]
    async fn stalled_authority_check_is_bounded_by_stop_or_expiry() {
        let (stop, mut stopped) = watch::channel(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut stalled = Box::pin(in_window(
            deadline,
            &mut stopped,
            std::future::pending::<Outcome<()>>(),
        ));
        std::future::poll_fn(|cx| {
            assert!(stalled.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        stop.send_replace(true);
        assert_eq!(stalled.await, Err(REVOKED));
        let (_stop, mut stopped) = watch::channel(false);
        let expired = in_window(Instant::now(), &mut stopped, async {
            panic!("expired window entered authority check");
        })
        .await;
        assert_eq!(expired, Outcome::<()>::Err(EXPIRED));
    }

    #[test]
    fn helper_registration_does_not_claim_accepted_handoff() {
        let (_, prepared) = fixture();
        let status = UnderlayStatus {
            binding: prepared.binding,
            phase: UnderlayPhase::WaitingForHelper,
            coverage_revision: 0,
            helper_bound: false,
            cleanup_pending: false,
            diagnostics: Vec::new(),
        };
        let mut progress = Progress {
            status,
            attach: None,
            bound: None,
        };
        assert!(!progress.confirm_helper());
        progress.bound = Some((
            WindowsProcessStamp {
                pid: 1234,
                creation_filetime: 2345,
                user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0],
            },
            WindowsPipeName { nonce: [28; 32] },
        ));
        assert!(!progress.status.helper_bound);
        assert!(progress.confirm_helper());
        assert!(progress.status.helper_bound);
        assert_eq!(progress.status.phase, UnderlayPhase::WaitingForHelper);
        progress.status.helper_bound = false;
        progress.status.phase = UnderlayPhase::Closing;
        assert!(!progress.confirm_helper());
        assert!(!progress.status.helper_bound);
    }

    #[test]
    fn incomplete_backends_and_uncertain_cleanup_never_gain_coverage() {
        let (_, prepared) = fixture();
        let mut progress = Progress {
            status: UnderlayStatus {
                binding: prepared.binding.clone(),
                phase: UnderlayPhase::Closing,
                coverage_revision: 0,
                helper_bound: true,
                cleanup_pending: false,
                diagnostics: vec![INCOMPLETE_BACKENDS.into()],
            },
            attach: None,
            bound: None,
        };
        progress.finish_cleanup(false);
        progress.finish_cleanup(false);
        assert_eq!(progress.status.phase, UnderlayPhase::CleanupPending);
        assert_eq!(
            progress.status.diagnostics,
            [INCOMPLETE_BACKENDS, CLEANUP_PENDING]
        );
        progress.finish_cleanup(true);
        assert_eq!(progress.status.phase, UnderlayPhase::Closed);
        assert_eq!(progress.status.coverage_revision, 0);
        assert_eq!(progress.status.binding, prepared.binding);
        assert_eq!(progress.status.diagnostics, [INCOMPLETE_BACKENDS]);
    }
}

/// Immutable contents displayed for an explicit local bootstrap DNS decision.
/// Only the desktop's retained ServiceRuntime can issue one. Wire requests have
/// no constructor for this in-process capability.
pub struct WindowsBootstrapDnsReview {
    operation: std::sync::Weak<Operation>,
    runtime: std::sync::Weak<super::runtime_retirement::Retirement>,
    consent: super::windows_bootstrap_dns::BootstrapConsent,
}
impl WindowsBootstrapDnsReview {
    pub fn binding(&self) -> &LeaseBinding {
        self.consent.binding()
    }
    pub fn server(&self) -> std::net::SocketAddr {
        self.consent.server()
    }
    pub fn questions(&self) -> impl Iterator<Item = (&str, bool)> {
        self.consent.questions()
    }
    /// Consumes this exact displayed review. Approval is scoped to plaintext
    /// bootstrap DNS on UDP and TCP, on the original physical interface only.
    pub fn confirm(self) -> Result<(), String> {
        let runtime = self.runtime.upgrade().ok_or("original Provider retired")?;
        if runtime.status() != super::runtime_retirement::RetirementStatus::Active {
            return Err("original Provider is retiring".into());
        }
        let operation = self
            .operation
            .upgrade()
            .ok_or("original Windows operation retired")?;
        operation
            .reservation
            .check_current()
            .map_err(str::to_owned)?;
        let resolver = super::windows_bootstrap_dns::WindowsBootstrapDns::prepare(
            operation.reservation.clone(),
            &operation.prepared.binding,
            &self.consent,
        )
        .map_err(|e| e.to_string())?;
        let mut slot = lock(&operation.bootstrap);
        open_window(operation.deadline, &operation.stop.subscribe()).map_err(str::to_owned)?;
        if slot.is_some() {
            return Err("original Windows bootstrap DNS already approved".into());
        }
        *slot = Some((self.consent, Arc::new(resolver)));
        Ok(())
    }
}
impl WindowsUnderlay {
    pub(super) fn review_bootstrap_dns(
        &self,
        runtime: &Arc<super::runtime_retirement::Retirement>,
        binding: &LeaseBinding,
        server: std::net::SocketAddr,
        questions: &[(String, bool)],
    ) -> Result<WindowsBootstrapDnsReview, String> {
        let operation = self
            .exact(&binding.owner_app_id, binding)
            .map_err(str::to_owned)?;
        open_window(operation.deadline, &operation.stop.subscribe()).map_err(str::to_owned)?;
        operation
            .reservation
            .check_current()
            .map_err(str::to_owned)?;
        let consent = super::windows_bootstrap_dns::BootstrapConsent::for_local_review(
            binding.clone(),
            server,
            questions,
        )
        .map_err(|e| e.to_string())?;
        Ok(WindowsBootstrapDnsReview {
            operation: Arc::downgrade(&operation),
            runtime: Arc::downgrade(runtime),
            consent,
        })
    }
}

/// Local review is tied to the exact process handle retained by the application
/// that launched the helper. No serialized request can mint this decision.
pub struct WindowsAdapterProvisionReview {
    runtime: std::sync::Weak<super::runtime_retirement::Retirement>,
    operation: std::sync::Weak<Operation>,
    binding: LeaseBinding,
    child: WindowsProcessStamp,
}
impl WindowsAdapterProvisionReview {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    pub fn child(&self) -> &WindowsProcessStamp {
        &self.child
    }
    pub fn confirm(self) -> Result<(), String> {
        self.confirm_for(super::windows_adapter_stage::Purpose::AdapterOnly)
    }
    pub(super) fn confirm_addresses(self) -> Result<(), String> {
        self.confirm_for(super::windows_adapter_stage::Purpose::WithAddresses)
    }
    pub(super) fn confirm_forwarding(self) -> Result<(), String> {
        self.confirm_for(super::windows_adapter_stage::Purpose::WithForwarding)
    }
    pub(super) fn confirm_ipv4_activation(self, sample: std::net::Ipv4Addr) -> Result<(), String> {
        self.confirm_ipv4_profile(Some(sample))
    }
    pub(super) fn confirm_ipv4_dns_recovery(self) -> Result<(), String> {
        self.confirm_ipv4_profile(None)
    }
    fn confirm_ipv4_profile(self, sample: Option<std::net::Ipv4Addr>) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        let runtime = self.runtime.upgrade().ok_or("original Provider retired")?;
        if runtime.status() != super::runtime_retirement::RetirementStatus::Active {
            return Err("original Provider is retiring".into());
        }
        let op = self
            .operation
            .upgrade()
            .ok_or("original Windows operation retired")?;
        let (volume_serial, file_id) =
            centeral_vpn::windows_nrpt_profile(&op.profile).map_err(|e| e.to_string())?;
        let profile = centeral_vpn::windows_adapter_protocol::Ipv4ActivationProfile {
            path: op.profile.as_os_str().encode_wide().collect(),
            volume_serial,
            file_id,
            user_sid: self.child.user_sid.clone(),
        };
        op.reservation.check_current().map_err(str::to_owned)?;
        let progress = lock(&op.state);
        open_window(op.deadline, &op.stop.subscribe()).map_err(str::to_owned)?;
        if progress.status.helper_bound
            || progress.status.phase != UnderlayPhase::WaitingForHelper
            || progress
                .bound
                .as_ref()
                .is_some_and(|(child, _)| child != &self.child)
        {
            return Err("original helper review changed".into());
        }
        match sample {
            Some(sample) => {
                if lock(&op.bootstrap).is_none() {
                    return Err("original bootstrap DNS not reviewed".into());
                }
                op.adapter.approve_ipv4(self.child, sample, profile)
            }
            None => op.adapter.approve_dns_recovery(self.child, profile),
        }
        .map_err(|e| e.to_string())
    }

    fn confirm_for(self, purpose: super::windows_adapter_stage::Purpose) -> Result<(), String> {
        let runtime = self.runtime.upgrade().ok_or("original Provider retired")?;
        if runtime.status() != super::runtime_retirement::RetirementStatus::Active {
            return Err("original Provider is retiring".into());
        }
        let op = self
            .operation
            .upgrade()
            .ok_or("original Windows operation retired")?;
        op.reservation.check_current().map_err(str::to_owned)?;
        let progress = lock(&op.state);
        open_window(op.deadline, &op.stop.subscribe()).map_err(str::to_owned)?;
        if progress.status.helper_bound
            || progress.status.phase != UnderlayPhase::WaitingForHelper
            || progress
                .bound
                .as_ref()
                .is_some_and(|(child, _)| child != &self.child)
        {
            return Err("original helper review changed".into());
        }
        op.adapter
            .approve(self.child, purpose)
            .map_err(|e| e.to_string())
    }
}
impl WindowsUnderlay {
    pub(super) fn review_adapter(
        &self,
        runtime: &Arc<super::runtime_retirement::Retirement>,
        binding: &LeaseBinding,
        child: std::os::windows::io::BorrowedHandle<'_>,
    ) -> Result<WindowsAdapterProvisionReview, String> {
        let operation = self
            .exact(&binding.owner_app_id, binding)
            .map_err(str::to_owned)?;
        open_window(operation.deadline, &operation.stop.subscribe()).map_err(str::to_owned)?;
        operation
            .reservation
            .check_current()
            .map_err(str::to_owned)?;
        let observed = centeral_vpn::windows_helper_attachment::ProcessIdentity::observe(child)
            .map_err(|e| e.to_string())?;
        let (pid, creation_filetime, sid) = observed.parts();
        Ok(WindowsAdapterProvisionReview {
            runtime: Arc::downgrade(runtime),
            operation: Arc::downgrade(&operation),
            binding: binding.clone(),
            child: WindowsProcessStamp {
                pid,
                creation_filetime,
                user_sid: sid.to_vec(),
            },
        })
    }
}

impl super::ServiceRuntime {
    /// Read the setup-only result from this exact retained Windows operation.
    /// UnderlayStatus remains the source for cleanup and traffic coverage.
    pub fn windows_adapter_address_setup_result(
        &self,
        binding: &LeaseBinding,
    ) -> Result<centeral_vpn::windows_adapter_protocol::AddressSetupStatus, String> {
        let owner = self
            .tasks
            .managed_service
            .as_ref()
            .and_then(|service| service.windows_underlay.as_ref())
            .ok_or("Windows Provider unavailable")?;
        let operation = owner
            .exact(&binding.owner_app_id, binding)
            .map_err(str::to_owned)?;
        operation
            .adapter
            .address_result()
            .map_err(|error| error.to_string())
    }
}

impl super::ServiceRuntime {
    /// Register the exact post-Established lane against verified native activation.
    pub fn register_windows_packet_forwarder(
        &self,
        binding: &LeaseBinding,
        activation: &centeral_vpn::client::WindowsForwardingActivation,
    ) -> Result<tokio::sync::mpsc::Sender<centeral_vpn::client::WindowsPacketHandoff>, String> {
        let owner = self
            .tasks
            .managed_service
            .as_ref()
            .and_then(|service| service.windows_underlay.as_ref())
            .ok_or("Windows Provider unavailable")?;
        let operation = owner
            .exact(&binding.owner_app_id, binding)
            .map_err(str::to_owned)?;
        operation
            .reservation
            .protection_current()
            .map_err(str::to_owned)?;
        operation
            .adapter
            .packet_forwarder_for_verified_routes(
                activation,
                &operation.prepared.binding,
                &operation.intent.configuration,
            )
            .map_err(|error| error.to_string())
    }
}

impl super::ServiceRuntime {
    pub fn windows_ipv4_dns_recovery_status(
        &self,
        binding: &LeaseBinding,
    ) -> Result<Option<centeral_vpn::windows_adapter_protocol::Ipv4DnsRecoveryOutcome>, String>
    {
        let owner = self
            .tasks
            .managed_service
            .as_ref()
            .and_then(|service| service.windows_underlay.as_ref())
            .ok_or("Windows Provider unavailable")?;
        let operation = owner
            .exact(&binding.owner_app_id, binding)
            .map_err(str::to_owned)?;
        operation
            .adapter
            .dns_recovery_status()
            .map_err(|error| error.to_string())
    }

    fn windows_ipv4_operation(&self, binding: &LeaseBinding) -> Result<Arc<Operation>, String> {
        let owner = self
            .tasks
            .managed_service
            .as_ref()
            .and_then(|service| service.windows_underlay.as_ref())
            .ok_or("Windows Provider unavailable")?;
        let operation = owner
            .exact(&binding.owner_app_id, binding)
            .map_err(str::to_owned)?;
        if !operation.adapter.is_ipv4_activation() {
            return Err("original operation is not an IPv4 activation".into());
        }
        Ok(operation)
    }

    pub fn windows_ipv4_activation_status(
        &self,
        binding: &LeaseBinding,
    ) -> Result<super::windows_adapter_stage::WindowsIpv4ActivationStatus, String> {
        let original = self.windows_ipv4_operation(binding)?;
        let current = *original.adapter.activation_status().borrow();
        if matches!(
            current,
            super::windows_adapter_stage::WindowsIpv4ActivationStatus::EffectiveIpv4 { .. }
        ) && original.reservation.protection_current().is_err()
        {
            return Ok(
                super::windows_adapter_stage::WindowsIpv4ActivationStatus::SuspensionPending,
            );
        }
        Ok(current)
    }

    pub fn windows_ipv4_activation_revocation(
        &self,
        binding: &LeaseBinding,
    ) -> Result<watch::Receiver<bool>, String> {
        Ok(self.windows_ipv4_operation(binding)?.reservation.loss())
    }

    pub fn stop_windows_ipv4_packets(&self, binding: &LeaseBinding) {
        if let Ok(original) = self.windows_ipv4_operation(binding) {
            original.adapter.suspend_packets();
        }
    }

    pub async fn suspend_windows_ipv4_activation(
        &self,
        binding: &LeaseBinding,
        deadline: Instant,
    ) -> Result<centeral_vpn::client::Suspension, String> {
        use super::windows_adapter_stage::WindowsIpv4ActivationStatus as Status;
        let original = self.windows_ipv4_operation(binding)?;
        original.adapter.suspend_packets();
        let mut result = original.adapter.activation_status();
        let retained = matches!(tokio::time::timeout_at(deadline,result.wait_for(|status|
            matches!(status,Status::SuspendedRetained|Status::SuspensionIncomplete|Status::Closed|Status::Failed))).await,
            Ok(Ok(status)) if *status==Status::SuspendedRetained);
        Ok(centeral_vpn::client::Suspension {
            packets_stopped: retained,
            workers_joined: retained,
            interception_retained: retained,
            unreachable_defaults_active: false,
        })
    }

    pub async fn retire_windows_ipv4_activation(
        &self,
        binding: &LeaseBinding,
        deadline: Instant,
    ) -> Result<Option<centeral_vpn::client::RouteClosure>, String> {
        let original = self.windows_ipv4_operation(binding)?;
        original.adapter.request_activation_close();
        original.revoke();
        let mut result = original.adapter.activation_status();
        if !original.adapter.activation_closed() && !original.adapter.setup_retirement().complete()
        {
            let _ = tokio::time::timeout_at(
                deadline,
                result.wait_for(|state| {
                    *state == super::windows_adapter_stage::WindowsIpv4ActivationStatus::Closed
                }),
            )
            .await;
        }
        original.retry_cleanup().await;
        Ok(
            (original.adapter.activation_closed()
                || original.adapter.setup_retirement().complete())
            .then_some(centeral_vpn::client::RouteClosure {
                packets_stopped: true,
                workers_joined: true,
                tun_closed: true,
                routes_restored: true,
                dns_restored: true,
            }),
        )
    }
}
