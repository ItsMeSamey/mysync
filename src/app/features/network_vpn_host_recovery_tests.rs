//! Production Actor recovery-state tests with owned task gates and supplied inspector results.
//! Outcomes/inspection records below are synthetic fixtures, not native cleanup or Provider proof.
use super::*;
use centeral_vpn::helper_protocol::LeaseId;
use centeral_vpn::host_recovery_protocol::{
    KernelRecoveryOutcome, RecoveryReceipt, RecoveryRequest,
};
use std::sync::atomic::AtomicUsize;
use tokio::sync::{Notify, oneshot};

#[derive(Default)]
struct JoinCounts {
    worker: AtomicUsize,
    child: AtomicUsize,
}

/// Only replaces the external recovery worker/helper boundary. Actor admission,
/// polling, debt inspection and closure logic remain the actual product code.
pub(super) struct HostRecoveryFixture {
    worker: Option<JoinHandle<Result<HostRecoveryOutcome, String>>>,
    result: Option<Result<HostRecoveryOutcome, String>>,
    child: Option<JoinHandle<()>>,
    counts: Arc<JoinCounts>,
}
impl HostRecoveryFixture {
    pub(super) async fn wait(&mut self) -> Result<HostRecoveryOutcome, String> {
        if self.result.is_none() {
            let worker = self
                .worker
                .as_mut()
                .ok_or("fixture worker result unavailable")?;
            let result = worker
                .await
                .map_err(|error| format!("fixture worker failed: {error}"))?;
            self.worker = None;
            self.counts.worker.fetch_add(1, Ordering::SeqCst);
            self.result = Some(result);
        }
        let result = self.result.as_ref().unwrap().clone();
        if result
            .as_ref()
            .is_ok_and(|outcome| outcome.recovery_child_joined)
            && let Some(child) = self.child.as_mut()
        {
            child
                .await
                .map_err(|error| format!("fixture child failed: {error}"))?;
            self.child = None;
            self.counts.child.fetch_add(1, Ordering::SeqCst);
        }
        result
    }
    pub(super) async fn join_after_worker_failure(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<bool, String> {
        if self.worker.is_some() {
            return Err("observe the original fixture worker first".into());
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(true);
        };
        match tokio::time::timeout_at(deadline, child).await {
            Err(_) => Ok(false),
            Ok(result) => {
                result.map_err(|error| format!("fixture child failed: {error}"))?;
                self.child = None;
                self.counts.child.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
        }
    }
}
struct HostRecoveryGates {
    worker_release: Option<oneshot::Sender<()>>,
    child_release: Option<oneshot::Sender<()>>,
    worker_returned: Arc<Notify>,
    child_returned: Arc<Notify>,
    counts: Arc<JoinCounts>,
}
impl HostRecoveryGates {
    async fn release_worker(&mut self) {
        self.worker_release.take().unwrap().send(()).unwrap();
        bounded_host(self.worker_returned.notified()).await;
    }
    async fn release_child(&mut self) {
        self.child_release.take().unwrap().send(()).unwrap();
        bounded_host(self.child_returned.notified()).await;
    }
}
impl Drop for HostRecoveryGates {
    fn drop(&mut self) {
        // Assertion failure must not strand a fixture gate. No task is aborted.
        if let Some(sender) = self.worker_release.take() {
            let _ = sender.send(());
        }
        if let Some(sender) = self.child_release.take() {
            let _ = sender.send(());
        }
    }
}
async fn bounded_host<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("owned fixture deadline")
}
fn gated_host(
    result: Result<HostRecoveryOutcome, String>,
) -> (OwnedHostRecovery, HostRecoveryGates) {
    let (worker_release, worker_gate) = oneshot::channel();
    let (child_release, child_gate) = oneshot::channel();
    let worker_returned = Arc::new(Notify::new());
    let child_returned = Arc::new(Notify::new());
    let worker_done = worker_returned.clone();
    let child_done = child_returned.clone();
    let worker = tokio::spawn(async move {
        let _ = worker_gate.await;
        worker_done.notify_one();
        result
    });
    let child = tokio::spawn(async move {
        let _ = child_gate.await;
        child_done.notify_one();
    });
    let counts = Arc::new(JoinCounts::default());
    (
        OwnedHostRecovery::Fixture(HostRecoveryFixture {
            worker: Some(worker),
            result: None,
            child: Some(child),
            counts: counts.clone(),
        }),
        HostRecoveryGates {
            worker_release: Some(worker_release),
            child_release: Some(child_release),
            worker_returned,
            child_returned,
            counts,
        },
    )
}
fn recovery_task_ids(actor: &Actor) -> (Option<tokio::task::Id>, Option<tokio::task::Id>) {
    let Some(OwnedHostRecovery::Fixture(owner)) = actor.host_recovery_owner.as_ref() else {
        panic!("same retained fixture owner");
    };
    (
        owner.worker.as_ref().map(|task| task.id()),
        owner.child.as_ref().map(|task| task.id()),
    )
}
fn host_actor() -> (tempfile::TempDir, Actor, HostRecoveryDebt) {
    let profile = tempfile::tempdir().unwrap();
    let account = "a".repeat(64);
    let (root, lock) = prepare_profile(profile.path(), &account).unwrap();
    let journal = Arc::new(OwnedAdmissionJournal::open(&root.join("client")).unwrap());
    let debt = HostRecoveryDebt {
        approval_directory: root.join("host").join("owned-fixture-approval"),
        session_id: Some("owned-fixture-session".into()),
        owner_account: Some(account.clone()),
        reason: "synthetic inspection reports retained cleanup debt".into(),
    };
    let mut actor = Actor {
        _profile_lock: Arc::new(lock),
        context: Context {
            account_id: account,
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 0,
                token: "unused-no-network-fixture".into(),
            },
            config_dir: profile.path().into(),
        },
        root,
        client: None,
        device: None,
        journal: Some(journal),
        journal_error: None,
        client_flow: None,
        host: None,
        host_state: None,
        host_join: None,
        host_join_error: None,
        host_recovery: None,
        host_recovery_debts: vec![],
        host_recovery_owner: None,
        host_recovery_selected: None,
        host_recovery_wait_failed: false,
        host_recovery_evidence: None,
        host_recovery_test_inspection: None,
        host_dns_binding: None,
        next_dns_check: tokio::time::Instant::now(),
        observed_exit: None,
        next_availability_check: tokio::time::Instant::now(),
        disable_client: false,
        recovery_operation: None,
        recovery_retry_due: false,
        recovery_evidence: None,
        state: Snapshot::default(),
        controls: Arc::new(StdMutex::new(Controls::default())),
        closing: Arc::new(AtomicBool::new(false)),
        disconnect: Arc::new(AtomicBool::new(false)),
        host_stop: Arc::new(AtomicBool::new(false)),
        retry: Arc::new(AtomicBool::new(false)),
    };
    actor.apply_host_inspection(Ok(debt_inspection(&debt)));
    (profile, actor, debt)
}
fn debt_inspection(debt: &HostRecoveryDebt) -> HostRecoveryInspection {
    HostRecoveryInspection {
        approvals_checked: 1,
        debts: vec![debt.clone()],
        ..Default::default()
    }
}
fn clean_inspection() -> HostRecoveryInspection {
    HostRecoveryInspection {
        approvals_checked: 1,
        clean_approvals: 1,
        historical_failures: 1,
        debts: vec![],
    }
}
fn fixture_outcome(debt: &HostRecoveryDebt) -> HostRecoveryOutcome {
    HostRecoveryOutcome {
        version: 1,
        approval_digest: [8; 32],
        owner_account: debt.owner_account.clone().unwrap(),
        session_id: debt.session_id.clone().unwrap(),
        request: RecoveryRequest {
            request_id: [1; 16],
            open_nonce: [2; 16],
            expected_lease: Some(LeaseId([3; 16])),
        },
        local: Some(RecoveryReceipt {
            request_id: [1; 16],
            recorded_open_nonce: Some([2; 16]),
            lease_id: LeaseId([3; 16]),
            invoking_uid: 1000,
            original_owner_pid: 42,
            original_owner_start_ticks: 7,
            original_owner_boot_id: "synthetic-fixture-boot".into(),
            namespace_device: 1,
            namespace_inode: 2,
            cleanup: KernelRecoveryOutcome {
                original_owner_generation_gone_observed: true,
                owned_firewall_removed: true,
                original_link_and_route_absent: true,
                journal_finalized: true,
            },
            root_journal_closed: true,
        }),
        original_provider: OriginalProviderClosure::Confirmed,
        recovery_child_joined: true,
        recovery_child_exit_code: Some(0),
        historical_child_wait_not_inferred: true,
        audit_confirmed: true,
        errors: vec![],
    }
}
fn assert_host_debt(actor: &Actor, debt: &HostRecoveryDebt) {
    assert!(actor.host_recovery.is_some());
    assert_eq!(actor.host_recovery_debts.len(), 1);
    assert_eq!(
        actor.host_recovery_debts[0].approval_directory,
        debt.approval_directory
    );
    assert_eq!(
        actor.host_recovery_debts[0].owner_account,
        debt.owner_account
    );
    assert_eq!(actor.host_recovery_debts[0].session_id, debt.session_id);
    assert!(actor.client.is_none() && actor.host.is_none() && actor.host_join.is_none());
}

#[tokio::test]
async fn persisted_host_debt_never_auto_starts_and_explicit_retry_preserves_failed_inspection() {
    let (_profile, mut actor, debt) = host_actor();
    actor.host_recovery_test_inspection = Some(Err("owned inspection failed".into()));
    bounded_host(actor.observe()).await;
    assert!(actor.host_recovery_owner.is_none());
    assert!(
        actor.host_recovery_test_inspection.is_some(),
        "ordinary tick must not retry cleanup"
    );
    assert_host_debt(&actor, &debt);
    assert!(!bounded_host(actor.locally_closed()).await.unwrap());
    actor.retry.store(true, Ordering::SeqCst);
    bounded_host(actor.observe()).await;
    assert!(actor.host_recovery_test_inspection.is_none());
    assert!(
        actor
            .state
            .error
            .as_deref()
            .unwrap()
            .contains("owned inspection failed")
    );
    assert!(actor.host_recovery_owner.is_none());
    assert_host_debt(&actor, &debt);
    assert!(!bounded_host(actor.locally_closed()).await.unwrap());
}

#[tokio::test]
async fn cancelled_observation_retains_original_tasks_until_join_and_clean_reinspection() {
    let (_profile, mut actor, debt) = host_actor();
    let (owner, mut gates) = gated_host(Ok(fixture_outcome(&debt)));
    actor.retain_host_recovery(debt, owner);
    actor.host_recovery_test_inspection = Some(Ok(clean_inspection()));
    let ids = recovery_task_ids(&actor);
    bounded_host(actor.observe_host_recovery()).await; // 1ms pending observation cancels only wait.
    assert_eq!(recovery_task_ids(&actor), ids);
    assert_eq!(gates.counts.worker.load(Ordering::SeqCst), 0);
    assert_eq!(gates.counts.child.load(Ordering::SeqCst), 0);
    assert!(actor.host_recovery_test_inspection.is_some());
    assert!(!bounded_host(actor.locally_closed()).await.unwrap());
    gates.release_worker().await;
    // The worker has returned, but its claimed child join is not delivered until
    // the same retained child task actually returns and is awaited by fixture.wait.
    bounded_host(actor.observe_host_recovery()).await;
    assert_eq!(recovery_task_ids(&actor).1, ids.1);
    assert_eq!(gates.counts.worker.load(Ordering::SeqCst), 1);
    assert_eq!(gates.counts.child.load(Ordering::SeqCst), 0);
    assert!(actor.host_recovery_test_inspection.is_some());
    gates.release_child().await;
    bounded_host(actor.observe_host_recovery()).await;
    assert_eq!(gates.counts.child.load(Ordering::SeqCst), 1);
    assert!(actor.host_recovery_owner.is_none());
    assert!(actor.host_recovery_test_inspection.is_none());
    assert!(actor.host_recovery.is_none() && actor.host_recovery_debts.is_empty());
    assert!(bounded_host(actor.locally_closed()).await.unwrap());
    assert!(
        actor
            .host_recovery_evidence
            .as_ref()
            .unwrap()
            .historical_child_wait_not_inferred
    );
}

#[tokio::test]
async fn failed_worker_or_unjoined_child_keeps_owner_until_explicit_original_child_join() {
    for worker_error in [true, false] {
        let (_profile, mut actor, debt) = host_actor();
        let result = if worker_error {
            Err("owned worker result failed".into())
        } else {
            let mut outcome = fixture_outcome(&debt);
            outcome.recovery_child_joined = false;
            outcome.errors.push("owned helper has not joined".into());
            Ok(outcome)
        };
        let (owner, mut gates) = gated_host(result);
        actor.retain_host_recovery(debt.clone(), owner);
        let child_id = recovery_task_ids(&actor).1;
        actor.host_recovery_test_inspection = Some(Ok(clean_inspection()));
        gates.release_worker().await;
        bounded_host(actor.observe_host_recovery()).await;
        assert!(actor.host_recovery_wait_failed);
        assert_eq!(recovery_task_ids(&actor).1, child_id);
        assert!(actor.host_recovery_test_inspection.is_some());
        assert!(!bounded_host(actor.locally_closed()).await.unwrap());
        assert!(bounded_host(actor.retry_persisted_host()).await.is_err());
        assert_eq!(recovery_task_ids(&actor).1, child_id);
        assert_eq!(gates.counts.child.load(Ordering::SeqCst), 0);
        gates.release_child().await;
        assert!(bounded_host(actor.retry_persisted_host()).await.is_err());
        assert!(actor.host_recovery_owner.is_none());
        assert_eq!(gates.counts.worker.load(Ordering::SeqCst), 1);
        assert_eq!(gates.counts.child.load(Ordering::SeqCst), 1);
        assert_host_debt(&actor, &debt);
        assert!(!bounded_host(actor.locally_closed()).await.unwrap());
        assert!(
            actor.host_recovery_test_inspection.is_some(),
            "join alone must not consume cleanup proof"
        );
    }
}

#[tokio::test]
async fn joined_result_cannot_clear_debt_when_final_inspection_fails() {
    let (_profile, mut actor, debt) = host_actor();
    let (owner, mut gates) = gated_host(Ok(fixture_outcome(&debt)));
    actor.retain_host_recovery(debt.clone(), owner);
    actor.host_recovery_test_inspection = Some(Err("final audit unreadable".into()));
    gates.release_worker().await;
    gates.release_child().await;
    bounded_host(actor.observe_host_recovery()).await;
    assert!(actor.host_recovery_owner.is_none());
    assert_eq!(gates.counts.child.load(Ordering::SeqCst), 1);
    assert_host_debt(&actor, &debt);
    assert!(
        actor
            .state
            .error
            .as_deref()
            .unwrap()
            .contains("final audit unreadable")
    );
    assert!(!bounded_host(actor.locally_closed()).await.unwrap());
    actor.host_recovery_test_inspection = Some(Ok(clean_inspection()));
    bounded_host(actor.retry_persisted_host()).await.unwrap();
    assert!(actor.host_recovery.is_none() && actor.host_recovery_debts.is_empty());
    assert!(actor.host_recovery_owner.is_none() && actor.host.is_none());
    assert!(bounded_host(actor.locally_closed()).await.unwrap());
}

#[tokio::test]
async fn joined_wrong_scope_or_unconfirmed_provider_does_not_consume_clean_inspection() {
    for invalid in 0..3 {
        let (_profile, mut actor, debt) = host_actor();
        let mut outcome = fixture_outcome(&debt);
        match invalid {
            0 => outcome.owner_account = "f".repeat(64),
            1 => outcome.session_id = "different-fixture-session".into(),
            _ => outcome.original_provider = OriginalProviderClosure::Pending,
        }
        let (owner, mut gates) = gated_host(Ok(outcome));
        actor.retain_host_recovery(debt.clone(), owner);
        actor.host_recovery_test_inspection = Some(Ok(clean_inspection()));
        gates.release_worker().await;
        gates.release_child().await;
        bounded_host(actor.observe_host_recovery()).await;
        assert!(
            actor.host_recovery_owner.is_none(),
            "actually joined task can be released"
        );
        assert_eq!(gates.counts.child.load(Ordering::SeqCst), 1);
        assert_host_debt(&actor, &debt);
        assert!(actor.host_recovery_test_inspection.is_some());
        assert!(!bounded_host(actor.locally_closed()).await.unwrap());
    }
}

#[tokio::test]
async fn explicit_retry_cannot_select_foreign_account_or_outside_approval_directory() {
    for foreign_account in [true, false] {
        let (_profile, mut actor, mut debt) = host_actor();
        if foreign_account {
            debt.owner_account = Some("f".repeat(64));
        } else {
            debt.approval_directory = actor.root.join("unrelated").join("approval");
        }
        actor.host_recovery_test_inspection = Some(Ok(debt_inspection(&debt)));
        assert!(
            bounded_host(actor.retry_persisted_host())
                .await
                .unwrap_err()
                .contains("cannot be bound")
        );
        assert!(actor.host_recovery_owner.is_none());
        assert!(actor.client.is_none() && actor.host.is_none());
        assert!(!bounded_host(actor.locally_closed()).await.unwrap());
    }
}

/// Actual Engine/Owner signal fixture for the outer supported-controller test.
/// Its runner has no Client, helpers, routes, listeners, or product actor logic.
pub(crate) struct SignalFixture {
    _profile: tempfile::TempDir,
    release: StdMutex<Option<oneshot::Sender<()>>>,
    retry: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
}
impl SignalFixture {
    pub(crate) fn retry_requested(&self) -> bool {
        self.retry.load(Ordering::SeqCst)
    }
    pub(crate) fn stop_requested(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }
    pub(crate) async fn finish(&self, engine: &Engine) {
        if let Some(release) = self.release.lock().unwrap().take() {
            let _ = release.send(());
        }
        bounded_host(engine.shutdown())
            .await
            .expect("same owned signal runner joins normally");
        assert!(engine.0.join.lock().await.is_none());
        assert_eq!(*engine.0.joined.lock().await, Some(Ok(())));
    }
}
impl Drop for SignalFixture {
    fn drop(&mut self) {
        if let Ok(release) = self.release.get_mut()
            && let Some(release) = release.take()
        {
            let _ = release.send(());
        }
    }
}
pub(crate) fn signal_fixture() -> (Engine, SignalFixture) {
    let profile = tempfile::tempdir().unwrap();
    let (_root, profile_lock) = prepare_profile(profile.path(), &"a".repeat(64)).unwrap();
    let profile_lock = Arc::new(profile_lock);
    let runner_lock = profile_lock.clone();
    let retry = Arc::new(AtomicBool::new(false));
    let closing = Arc::new(AtomicBool::new(false));
    let (stop, mut stopped) = watch::channel(false);
    let (commands, requests) = mpsc::channel(8);
    let (published, snapshot) = watch::channel(Snapshot::default());
    let (release, released) = oneshot::channel();
    let join = tokio::spawn(async move {
        let _retained_lock = runner_lock;
        let _requests = requests;
        let _published = published;
        while !*stopped.borrow_and_update() {
            if stopped.changed().await.is_err() {
                break;
            }
        }
        let _ = released.await;
        Ok(())
    });
    let engine = Engine(Arc::new(Owner {
        _profile_lock: profile_lock,
        commands,
        closing: closing.clone(),
        disconnect: Arc::new(AtomicBool::new(false)),
        host_stop: Arc::new(AtomicBool::new(false)),
        retry: retry.clone(),
        stop,
        controls: Arc::new(StdMutex::new(Controls::default())),
        snapshot,
        join: Mutex::new(Some(join)),
        joined: Mutex::new(None),
    }));
    (
        engine,
        SignalFixture {
            _profile: profile,
            release: StdMutex::new(Some(release)),
            retry,
            closing,
        },
    )
}
