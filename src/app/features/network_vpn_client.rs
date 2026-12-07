//! Retained owner for one explicitly started native VPN client operation.
//! The parent actor must retain this Flow until is_quiescent(); dropping a Flow
//! is not a shutdown operation. Never abort its run or a borrowed cleanup future.
use centeral_sdk::{Client, vpn::ClientDnsPolicy};
use centeral_vpn::{
    client::{self, DisconnectIntent, Failure, Status, gui_authority::GuiExclusionAuthority},
    client_network_adapter::{HelperClientNetworkLease, HelperClientRouteBackend},
    journal::OwnedAdmissionJournal,
    recovery::{self, RecoveryError, RecoveryOutcome, RecoveryState},
};
use std::{future::Future, sync::Arc};
use tokio::{sync::watch, task::JoinHandle};

type Completion = client::Completion<HelperClientNetworkLease, OwnedAdmissionJournal>;
type RunResult = Result<Completion, Failure>;

/// Cloning controls never clones the operation, route owner, or cleanup task.
#[derive(Clone)]
pub struct Controls {
    user_stop: watch::Sender<bool>,
    owner: watch::Sender<Option<DisconnectIntent>>,
}
impl Controls {
    /// Explicit Disable may remove the retained fail-closed route protection.
    pub fn request_stop(&self) {
        self.user_stop.send_replace(true);
        self.owner
            .send_replace(Some(DisconnectIntent::DisableRequested));
    }
    /// Losing the Provider/transport must preserve the backend's fail-closed state.
    /// It cannot undo an explicit Disable that has already been requested.
    pub fn transport_lost(&self) {
        self.owner.send_if_modified(|intent| {
            if *intent == Some(DisconnectIntent::DisableRequested)
                || *intent == Some(DisconnectIntent::TransportLost)
            {
                false
            } else {
                *intent = Some(DisconnectIntent::TransportLost);
                true
            }
        });
    }
    fn disable_requested(&self) -> bool {
        *self.user_stop.borrow() || *self.owner.borrow() == Some(DisconnectIntent::DisableRequested)
    }
}

#[must_use = "retain this VPN operation until joined cleanup and durable admission closure are confirmed"]
pub struct Flow {
    // Also retained after an early error so the original source is not silently
    // replaced while its durable operation may still require recovery.
    source: Option<Arc<Client>>,
    journal: Arc<OwnedAdmissionJournal>,
    controls: Controls,
    status: watch::Receiver<Status>,
    run: Option<JoinHandle<RunResult>>,
    completion: Option<Completion>,
    run_failure: Option<Failure>,
    join_failure: Option<String>,
    cleanup_error: Option<String>,
    operation_recovery_required: bool,
    recovery_supported: bool,
    recovery_operation: Option<centeral_sdk::protocol::SessionOperationId>,
    recovery_provider: Option<client::ProviderBinding>,
    recovered: Option<RecoveryOutcome>,
    joined: bool,
    quiescent: bool,
}
impl std::fmt::Debug for Flow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VpnFlow")
            .field("joined", &self.joined)
            .field("quiescent", &self.quiescent)
            .finish_non_exhaustive()
    }
}
impl Flow {
    /// This is the only production entry that starts an operation. Constructing
    /// a Network page or its controls does not call it or install any route.
    pub fn start(
        source: Arc<Client>,
        request: client::Request,
        journal: Arc<OwnedAdmissionJournal>,
        expires: u64,
        dns_policy: ClientDnsPolicy,
        require_ipv6: bool,
    ) -> Result<Self, String> {
        let (backend, frontend) = HelperClientRouteBackend::channel();
        let authority = GuiExclusionAuthority::new_with_required_ipv6(
            request.access,
            dns_policy,
            expires,
            frontend,
            require_ipv6,
        )
        .map_err(|failure| format!("VPN preparation failed: {failure:?}"))?;
        let retained_source = source.clone();
        let owned_journal = journal.clone();
        Ok(Self::spawn(
            journal,
            Some(retained_source),
            move |user, owner, status| async move {
                client::run(
                    source.as_ref(),
                    request,
                    owned_journal,
                    authority,
                    backend,
                    client::LifecycleSignals {
                        user_stop: user,
                        owner_revoked: owner,
                        status,
                    },
                )
                .await
            },
        ))
    }
    fn spawn<F, R>(
        journal: Arc<OwnedAdmissionJournal>,
        source: Option<Arc<Client>>,
        runner: R,
    ) -> Self
    where
        F: Future<Output = RunResult> + Send + 'static,
        R: FnOnce(
            watch::Receiver<bool>,
            watch::Receiver<Option<DisconnectIntent>>,
            watch::Sender<Status>,
        ) -> F,
    {
        let (user_stop, user) = watch::channel(false);
        let (owner, owner_events) = watch::channel(None);
        let (status_sender, status) = watch::channel(Status::Connecting);
        let run = tokio::spawn(runner(user, owner_events, status_sender));
        Self {
            source,
            journal,
            controls: Controls { user_stop, owner },
            status,
            run: Some(run),
            completion: None,
            run_failure: None,
            join_failure: None,
            cleanup_error: None,
            operation_recovery_required: false,
            recovery_supported: false,
            recovery_operation: None,
            recovery_provider: None,
            recovered: None,
            joined: false,
            quiescent: false,
        }
    }
    pub fn controls(&self) -> Controls {
        self.controls.clone()
    }
    pub fn terminal_reason(&self) -> Option<Failure> {
        self.completion
            .as_ref()
            .and_then(|value| value.cleanup.outcome.terminal)
            .or(self.run_failure)
    }
    /// False requires a separately verified recovery API, not another run or a
    /// renamed retry. A transient journal IO failure remains safely retryable.
    pub fn cleanup_retryable(&self) -> bool {
        !self.quiescent
            && self.join_failure.is_none()
            && (!self.operation_recovery_required || self.recovery_supported)
    }
    pub fn recovery_outcome(&self) -> Option<&RecoveryOutcome> {
        self.recovered.as_ref()
    }
    pub fn status(&self) -> Status {
        if self.quiescent {
            return match self.terminal_reason() {
                Some(failure) if failure != Failure::Cancelled => Status::Failed(failure),
                _ => Status::Stopped,
            };
        }
        if self.run.is_some() {
            return self.status.borrow().clone();
        }
        if self.join_failure.is_some()
            || self.cleanup_error.is_some()
            || self.controls.disable_requested()
        {
            return Status::CleanupPending;
        }
        match self.status.borrow().clone() {
            suspended @ Status::Suspended(_) => suspended,
            _ => Status::CleanupPending,
        }
    }
    pub fn is_quiescent(&self) -> bool {
        self.quiescent
    }
    /// A regular UI tick never waits for an unfinished operation and never
    /// repeatedly retries filesystem/Provider cleanup. Explicit cleanup retries do.
    pub async fn poll(&mut self) -> Result<bool, String> {
        if self
            .run
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
        {
            return Ok(false);
        }
        if let Some(handle) = self.run.as_mut() {
            // Borrow until joined: cancellation of this waiter cannot discard the handle.
            let result = handle.await;
            self.run = None;
            self.joined = true;
            match result {
                Ok(Ok(completion)) => self.completion = Some(completion),
                Ok(Err(failure)) => self.run_failure = Some(failure),
                Err(error) => {
                    let message = format!(
                        "VPN worker ended unexpectedly; original cleanup ownership remains unresolved: {error}"
                    );
                    self.join_failure = Some(message.clone());
                    self.cleanup_error = Some(message.clone());
                    return Err(message);
                }
            }
            return self.refresh_closure().await;
        }
        self.cached_result()
    }
    /// Each retry is awaited through the retained Completion. `disable=false`
    /// preserves TransportLost semantics and never removes protection by inference.
    pub async fn cleanup(&mut self, disable: bool) -> Result<bool, String> {
        if disable {
            self.controls.request_stop();
        }
        let polled = self.poll().await;
        if self.run.is_some() {
            return polled;
        }
        if let Some(error) = &self.join_failure {
            return Err(error.clone());
        }
        if self.quiescent {
            return Ok(true);
        }
        if let Some(completion) = self.completion.as_mut()
            && !completion.complete
        {
            completion.complete = if disable || self.controls.disable_requested() {
                completion.cleanup.disable().await
            } else {
                completion.cleanup.retry().await
            };
        }
        if self.completion.is_none() && self.operation_recovery_required {
            let Some(source) = self.source.clone() else {
                return self.cached_result();
            };
            let result = recovery::recover(
                source,
                self.journal.clone(),
                disable || self.controls.disable_requested(),
            )
            .await;
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    if matches!(
                        error,
                        RecoveryError::LegacyUnbound
                            | RecoveryError::ProviderChanged
                            | RecoveryError::SessionMismatch
                            | RecoveryError::UnderlayMismatch
                            | RecoveryError::InconsistentHistory
                    ) {
                        self.recovery_supported = false;
                    }
                    let message = error.to_string();
                    self.cleanup_error = Some(message.clone());
                    return Err(message);
                }
            };
            self.record_recovery_outcome(outcome)?;
        }
        self.refresh_closure().await
    }
    fn record_recovery_outcome(&mut self, outcome: RecoveryOutcome) -> Result<(), String> {
        if outcome.operation.as_ref() != self.recovery_operation.as_ref()
            || outcome.operation.is_none()
            || outcome.provider != self.recovery_provider
            || outcome.provider.is_none()
            || (outcome.state == RecoveryState::Closed)
                != outcome.local_network_and_admission_closed
            || (outcome.local_network_and_admission_closed
                && (outcome.state != RecoveryState::Closed
                    || !outcome
                        .evidence
                        .as_ref()
                        .zip(outcome.operation.as_ref())
                        .is_some_and(|(evidence, operation)| evidence.admission_closed(operation))))
        {
            let error =
                "VPN recovery did not confirm the retained operation; its owner remains held"
                    .to_owned();
            self.cleanup_error = Some(error.clone());
            return Err(error);
        }
        // Historical Child::wait is deliberately not a new release gate. The
        // actual network/admission proofs cover all remaining mutation capability.
        self.recovered = Some(outcome);
        Ok(())
    }
    async fn refresh_closure(&mut self) -> Result<bool, String> {
        self.quiescent = false;
        if !self.joined || self.run.is_some() {
            return Ok(false);
        }
        if let Some(error) = &self.join_failure {
            return Err(error.clone());
        }
        if self
            .completion
            .as_ref()
            .is_some_and(|completion| !completion.complete)
        {
            self.cleanup_error = None;
            return Ok(false);
        }
        // run() returns Err only before it constructs the cleanup owner. Even
        // there allocate() may have persisted an intent before returning failure.
        // Reconcile that write before considering an empty journal a closure.
        if let Err(error) = self.journal.reconcile_write().await {
            let message = format!("VPN admission history needs recovery: {error:?}");
            self.cleanup_error = Some(message.clone());
            return Err(message);
        }
        match self.journal.pending().await {
            Ok(None) => {
                if self.operation_recovery_required
                    && !self
                        .recovered
                        .as_ref()
                        .is_some_and(|outcome| outcome.local_network_and_admission_closed)
                {
                    let error = "The retained VPN operation disappeared without confirmed cleanup"
                        .to_owned();
                    self.cleanup_error = Some(error.clone());
                    return Err(error);
                }
                self.cleanup_error = None;
                self.operation_recovery_required = false;
                self.quiescent = self.completion.as_ref().is_some_and(|value| value.complete)
                    || self.run_failure.is_some();
                self.cached_result()
            }
            Ok(Some(pending)) => {
                self.operation_recovery_required = self.completion.is_none();
                if self.recovery_operation.as_ref().is_some_and(|operation| {
                    *operation != pending.operation || self.recovery_provider != pending.provider
                }) {
                    self.recovery_supported = false;
                    let error =
                        "VPN admission changed while its original owner was retained".to_owned();
                    self.cleanup_error = Some(error.clone());
                    return Err(error);
                }
                self.recovery_operation = Some(pending.operation);
                self.recovery_provider = pending.provider.clone();
                self.recovery_supported = self.source.is_some() && pending.provider.is_some();
                let message = match self.run_failure {
                    Some(failure) => format!(
                        "VPN startup ended ({failure:?}) with a retained admission; the original operation still needs recovery"
                    ),
                    None => "VPN cleanup has a retained admission; keep its original owner".into(),
                };
                self.cleanup_error = Some(message.clone());
                Err(message)
            }
            Err(error) => {
                let message = format!("VPN admission closure cannot be verified: {error:?}");
                self.cleanup_error = Some(message.clone());
                Err(message)
            }
        }
    }
    fn cached_result(&self) -> Result<bool, String> {
        if let Some(error) = &self.cleanup_error {
            Err(error.clone())
        } else {
            Ok(self.quiescent)
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use centeral_sdk::vpn::ExitDestinationPolicy;
    use centeral_vpn::client::AdmissionJournal;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
    };
    use tokio::sync::{Notify, oneshot};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let path = std::env::temp_dir().join(format!(
                "centeral-vpn-flow-{}-{}",
                std::process::id(),
                hex::encode(rand::random::<[u8; 16]>())
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
        fn journal(&self) -> Arc<OwnedAdmissionJournal> {
            Arc::new(OwnedAdmissionJournal::open(&self.0).unwrap())
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    async fn await_join(flow: &mut Flow) -> Result<bool, String> {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let result = flow.poll().await;
                if flow.run.is_none() {
                    return result;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owned injected runner must finish")
    }
    #[test]
    fn transport_loss_and_explicit_disable_remain_distinct_and_monotonic() {
        let (user_stop, user) = watch::channel(false);
        let (owner, cause) = watch::channel(None);
        let controls = Controls { user_stop, owner };
        controls.transport_lost();
        assert!(!*user.borrow());
        assert_eq!(*cause.borrow(), Some(DisconnectIntent::TransportLost));
        controls.clone().request_stop();
        assert!(*user.borrow());
        assert_eq!(*cause.borrow(), Some(DisconnectIntent::DisableRequested));
        controls.transport_lost();
        assert_eq!(*cause.borrow(), Some(DisconnectIntent::DisableRequested));
    }
    #[tokio::test]
    async fn unfinished_poll_and_disable_retain_and_join_the_original_runner() {
        let fixture = Fixture::new();
        let release = Arc::new(Notify::new());
        let worker_release = release.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = finished.clone();
        let (observed, received) = oneshot::channel();
        let mut flow = Flow::spawn(
            fixture.journal(),
            None,
            move |mut user, owner, _status| async move {
                while !*user.borrow() {
                    user.changed().await.unwrap();
                }
                assert_eq!(*owner.borrow(), Some(DisconnectIntent::DisableRequested));
                observed.send(()).unwrap();
                worker_release.notified().await;
                worker_finished.store(true, Ordering::SeqCst);
                Err(Failure::Cancelled)
            },
        );
        assert!(!flow.poll().await.unwrap());
        assert!(flow.run.is_some());
        assert!(flow.cleanup_retryable());
        assert!(!flow.cleanup(true).await.unwrap());
        received.await.unwrap();
        assert!(!finished.load(Ordering::SeqCst));
        assert!(!flow.is_quiescent());
        assert!(flow.run.is_some());
        release.notify_one();
        assert!(await_join(&mut flow).await.unwrap());
        assert!(finished.load(Ordering::SeqCst));
        assert!(flow.run.is_none());
        assert!(matches!(flow.status(), Status::Stopped));
    }
    #[tokio::test]
    async fn early_error_with_durable_pending_admission_keeps_debt_and_identity() {
        let fixture = Fixture::new();
        let journal = fixture.journal();
        let request = client::Request {
            own_account: "a".repeat(64),
            owner_epoch: 7,
            exit_account: "b".repeat(64),
            exit_device: "owned-exit-device".into(),
            access: ExitDestinationPolicy::InternetOnly,
            system_dns: None,
        };
        let pending = journal.allocate(&request).await.unwrap();
        let mut flow = Flow::spawn(journal.clone(), None, |_, _, _| async {
            Err(Failure::Journal)
        });
        assert!(await_join(&mut flow).await.is_err());
        assert!(!flow.is_quiescent());
        assert!(flow.run.is_none());
        assert!(matches!(flow.status(), Status::CleanupPending));
        assert!(!flow.cleanup_retryable());
        assert_eq!(flow.terminal_reason(), Some(Failure::Journal));
        assert!(flow.cleanup(true).await.is_err());
        assert!(!flow.is_quiescent());
        assert_eq!(
            journal.pending().await.unwrap().unwrap().operation,
            pending.operation
        );
        // The injected runner never opened a session or acquired a route. Its
        // synthetic durable debt remains on disk; this is not a backend cleanup pass.
    }
    #[tokio::test]
    async fn early_error_without_admission_joins_and_keeps_failure_visible() {
        let fixture = Fixture::new();
        let mut flow = Flow::spawn(fixture.journal(), None, |_, _, _| async {
            Err(Failure::Provider)
        });
        assert!(await_join(&mut flow).await.unwrap());
        assert!(flow.is_quiescent());
        assert!(matches!(flow.status(), Status::Failed(Failure::Provider)));
        assert!(!flow.cleanup_retryable());
        assert!(flow.cleanup(true).await.unwrap());
    }
    #[tokio::test]
    async fn panicked_runner_is_joined_but_never_inferred_clean_from_empty_journal() {
        let fixture = Fixture::new();
        let mut flow = Flow::spawn(fixture.journal(), None, |_, _, _| async {
            panic!("injected owned runner failure")
        });
        assert!(await_join(&mut flow).await.is_err());
        assert!(flow.run.is_none());
        assert!(flow.joined);
        assert!(!flow.is_quiescent());
        assert!(flow.cleanup(true).await.is_err());
        assert!(!flow.cleanup_retryable());
        assert!(matches!(flow.status(), Status::CleanupPending));
    }

    fn bound_request() -> (client::Request, client::ProviderBinding) {
        let request = client::Request {
            own_account: "a".repeat(64),
            owner_epoch: 7,
            exit_account: "b".repeat(64),
            exit_device: "owned-exit-device".into(),
            access: ExitDestinationPolicy::InternetOnly,
            system_dns: None,
        };
        let provider = client::ProviderBinding {
            identity: centeral_sdk::underlay::UnderlayProviderIdentity {
                provider_instance_id: "c".repeat(64),
                provider_generation: 1,
                account_id: request.own_account.clone(),
                provider_uid: 1000,
                provider_pid: 4321,
            },
            app_id: "com.smallthingz.centeral.network.qa".into(),
        };
        (request, provider)
    }
    #[tokio::test]
    async fn actual_recovery_facts_release_local_debt_without_inventing_historical_child_wait() {
        use centeral_vpn::journal::{RecoveryProgress, SessionRetirementEvidence};
        let fixture = Fixture::new();
        let journal = fixture.journal();
        let (request, provider) = bound_request();
        let intent = journal.allocate_bound(&request, &provider).await.unwrap();
        let mut flow = Flow::spawn(journal.clone(), None, |_, _, _| async {
            Err(Failure::Journal)
        });
        assert!(await_join(&mut flow).await.is_err());
        // Inject a qualified recovery result at the owner boundary. These are
        // synthetic facts; public recovery's real RPC order has separate tests.
        let evidence = RecoveryProgress {
            underlay_retired_through: Some(intent.operation.sequence),
            session_retired: Some(SessionRetirementEvidence::ObservedBarrier),
            ..RecoveryProgress::default()
        };
        journal
            .record_recovery(&intent.operation, evidence.clone())
            .await
            .unwrap();
        journal.retired(&intent.operation).await.unwrap();
        assert!(
            flow.refresh_closure().await.is_err(),
            "empty journal alone must not release retained debt"
        );
        flow.record_recovery_outcome(RecoveryOutcome {
            state: RecoveryState::Closed,
            operation: Some(intent.operation),
            provider: Some(provider),
            evidence: Some(evidence),
            local_network_and_admission_closed: true,
            original_child_join_observed: false,
        })
        .unwrap();
        assert!(flow.refresh_closure().await.unwrap());
        assert!(flow.is_quiescent());
        assert!(
            !flow
                .recovery_outcome()
                .unwrap()
                .original_child_join_observed
        );
    }
    #[tokio::test]
    async fn another_operations_recovery_receipt_cannot_release_this_flow() {
        let fixture = Fixture::new();
        let journal = fixture.journal();
        let (request, provider) = bound_request();
        let intent = journal.allocate_bound(&request, &provider).await.unwrap();
        let mut flow = Flow::spawn(journal.clone(), None, |_, _, _| async {
            Err(Failure::Journal)
        });
        assert!(await_join(&mut flow).await.is_err());
        let mut wrong = intent.operation.clone();
        wrong.sequence += 1;
        assert!(
            flow.record_recovery_outcome(RecoveryOutcome {
                state: RecoveryState::Closed,
                operation: Some(wrong),
                provider: Some(provider),
                evidence: None,
                local_network_and_admission_closed: true,
                original_child_join_observed: false,
            })
            .is_err()
        );
        assert!(!flow.is_quiescent());
        assert!(flow.recovery_outcome().is_none());
        assert_eq!(
            journal.pending().await.unwrap().unwrap().operation,
            intent.operation
        );
    }
}
