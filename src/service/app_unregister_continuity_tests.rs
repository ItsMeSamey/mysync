// Authored Unix continuity regressions; root alone compiles and runs these.
// Positive tokens come only from real ServiceRuntime::shutdown_for_app_unregister.
// Ordinary owned loopback IPC, no Swarm or external network, no user profiles.
use super::*;
use centeral_sdk::app_unregister::{
    AppRegistrationBinding, AppUnregisterClosureBasis, AppUnregisterOperationRecord,
    AppUnregisterOutcome,
};
use centeral_sdk::protocol::{AppRegistration, SessionOperationId};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const APP: &str = "unregister-continuity.fixture";
const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_ACCOUNT: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const NAMESPACE: &str = "ab000000000000000000000000000001";
const WAIT: Duration = Duration::from_secs(15);

fn operation() -> SessionOperationId {
    SessionOperationId {
        namespace: NAMESPACE.into(),
        sequence: 1,
    }
}

#[derive(Default)]
struct HeldCleanup {
    entered: Notify,
    changed: Notify,
    released: AtomicBool,
}
impl HeldCleanup {
    fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }
    fn barrier(self: &Arc<Self>) -> runtime_retirement::Cleanup {
        let held = self.clone();
        Arc::new(move || {
            let held = held.clone();
            Box::pin(async move {
                held.entered.notify_one();
                loop {
                    let changed = held.changed.notified();
                    if held.released.load(Ordering::Acquire) {
                        break;
                    }
                    changed.await;
                }
                Ok(())
            })
        })
    }
}

struct TrackedRuntime {
    runtime: ServiceRuntime,
    endpoint: PathBuf,
    instance: String,
}
struct Running {
    service: CenteralService,
    runtime: ServiceRuntime,
    expected: AppRegistrationBinding,
    store: PathBuf,
    endpoint: PathBuf,
}
struct Fixture {
    temp: Option<tempfile::TempDir>,
    root: PathBuf,
    failed: AtomicBool,
    next_endpoint: AtomicUsize,
    services: StdMutex<Vec<CenteralService>>,
    runtimes: StdMutex<Vec<TrackedRuntime>>,
    hooks: StdMutex<Vec<Arc<HeldCleanup>>>,
}
impl Fixture {
    fn new() -> Arc<Self> {
        let temp = tempfile::tempdir().expect("owned continuity directory");
        Arc::new(Self {
            root: temp.path().to_path_buf(),
            temp: Some(temp),
            failed: AtomicBool::new(false),
            next_endpoint: AtomicUsize::new(0),
            services: StdMutex::new(Vec::new()),
            runtimes: StdMutex::new(Vec::new()),
            hooks: StdMutex::new(Vec::new()),
        })
    }
    fn fail(&self, reason: &str) {
        self.failed.store(true, Ordering::Release);
        eprintln!("continuity fixture retained at {:?}: {reason}", self.root);
    }
    fn hold(&self) -> Arc<HeldCleanup> {
        let hook = Arc::new(HeldCleanup::default());
        self.hooks.lock().unwrap().push(hook.clone());
        hook
    }
    fn open(&self, store: &Path) -> CenteralService {
        std::fs::create_dir_all(store).unwrap();
        let service = CenteralService::open(store.to_path_buf()).unwrap();
        self.services.lock().unwrap().push(service.clone());
        assert!(service.network.is_none());
        service
    }
    async fn bind(
        &self,
        service: CenteralService,
        hook: Option<&Arc<HeldCleanup>>,
    ) -> (ServiceRuntime, PathBuf) {
        let ordinal = self.next_endpoint.fetch_add(1, Ordering::Relaxed);
        // Endpoint stays outside the store being deliberately renamed in one case.
        let endpoint = self.root.join(format!("runtime-{ordinal}.endpoint"));
        let runtime = bind_service_with_retirement_barrier(
            service.clone(),
            endpoint.clone(),
            hook.map(|held| held.barrier()),
        )
        .await
        .expect("owned ordinary Provider bind");
        self.runtimes.lock().unwrap().push(TrackedRuntime {
            runtime: runtime.clone(),
            endpoint: endpoint.clone(),
            instance: service.persistent_forward_instance.clone(),
        });
        (runtime, endpoint)
    }
    async fn start(&self, name: &str, account: &str, hook: Option<&Arc<HeldCleanup>>) -> Running {
        let store = self.root.join(name);
        let service = self.open(&store);
        let (runtime, endpoint) = self.bind(service.clone(), hook).await;
        // The runtime is tracked before any assertion or fixture mutation below.
        {
            let mut state = service.state.lock().await;
            state.local_public_key = account.into();
            service.persist(&state).unwrap();
        }
        assert!(matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned continuity fixture".into(),
                        protocols: vec!["fixture.v1".into()],
                    })
                )
                .await,
            Response::App(_)
        ));
        let expected = binding(&service).await;
        Running {
            service,
            runtime,
            expected,
            store,
            endpoint,
        }
    }
    async fn joined(&self, runtime: ServiceRuntime) -> JoinedAppUnregisterProvider {
        let mut task = tokio::spawn(runtime.shutdown_for_app_unregister());
        self.join_owned(&mut task)
            .await
            .expect("owned shutdown task panicked")
            .expect("real joined Provider proof unavailable")
    }
    async fn normal_close(&self, runtime: ServiceRuntime) -> bool {
        let mut task = tokio::spawn(runtime.shutdown());
        if self.join_owned(&mut task).await.is_err() {
            self.fail("normal shutdown task panicked");
            false
        } else {
            true
        }
    }
    async fn join_owned<T: Send + 'static>(
        &self,
        task: &mut JoinHandle<T>,
    ) -> Result<T, tokio::task::JoinError> {
        match tokio::time::timeout(WAIT, &mut *task).await {
            Ok(result) => result,
            Err(_) => {
                // Keep the original task and evidence, never detach/abort it or
                // equate a bounded observation deadline with actual closure.
                self.fail(
                    "owned task exceeded observation deadline; retaining handle until actual join",
                );
                task.await
            }
        }
    }
    async fn cleanup(&self) {
        for hook in self.hooks.lock().unwrap().iter() {
            hook.release();
        }
        let runtimes: Vec<_> = self
            .runtimes
            .lock()
            .unwrap()
            .iter()
            .map(|slot| {
                (
                    slot.runtime.clone(),
                    slot.endpoint.clone(),
                    slot.instance.clone(),
                )
            })
            .collect();
        for (runtime, endpoint, _) in &runtimes {
            let _ = self.normal_close(runtime.clone()).await;
            if runtime.retirement_status() != RetirementStatus::Closed || endpoint.exists() {
                self.fail("tracked runtime or endpoint was not normally closed");
            }
        }
        // A deliberately preloaded service may not have reached bind if its
        // assertion body failed. It has no listener/main producer; join the exact
        // opened backend and empty task owners normally rather than abandon it.
        let unbound: Vec<_> = self
            .services
            .lock()
            .unwrap()
            .iter()
            .filter(|service| {
                !runtimes
                    .iter()
                    .any(|(_, _, instance)| instance == &service.persistent_forward_instance)
            })
            .cloned()
            .collect();
        for service in unbound {
            let mut task = tokio::spawn(async move {
                service.controlled.stop();
                service.relay_tasks.close();
                service.pairing_invite_tasks.close();
                service.controlled.join().await;
                service.relay_tasks.shutdown().await;
                service.pairing_invite_tasks.shutdown().await;
                service.backends.shutdown().await
            });
            if !matches!(self.join_owned(&mut task).await, Ok(Ok(()))) {
                self.fail("preloaded unbound service cleanup failed");
            }
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if (self.failed.load(Ordering::Acquire) || std::thread::panicking())
            && let Some(temp) = self.temp.take()
        {
            eprintln!("retained unregister continuity evidence: {:?}", temp.keep());
        }
    }
}

async fn exercise<F, Fut>(body: F)
where
    F: FnOnce(Arc<Fixture>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let fixture = Fixture::new();
    let mut body = tokio::spawn(body(fixture.clone()));
    let result = match tokio::time::timeout(Duration::from_secs(45), &mut body).await {
        Ok(result) => result,
        Err(_) => {
            fixture.fail("assertion body deadline exceeded");
            for hook in fixture.hooks.lock().unwrap().iter() {
                hook.release();
            }
            fixture.join_owned(&mut body).await
        }
    };
    if result.is_err() {
        fixture.fail("assertion body failed before cleanup");
    }
    fixture.cleanup().await;
    // Rethrow only after all hooks are released and retained owners actually join.
    if let Err(error) = result {
        if error.is_panic() {
            std::panic::resume_unwind(error.into_panic());
        }
        panic!("owned continuity assertion task was cancelled");
    }
    assert!(
        !fixture.failed.load(Ordering::Acquire),
        "continuity deadline/cleanup failure; evidence retained"
    );
}

async fn binding(service: &CenteralService) -> AppRegistrationBinding {
    match service
        .handle(APP, Request::GetAppRegistrationBinding)
        .await
    {
        Response::AppRegistrationBinding(Some(value)) => value,
        _ => panic!("missing exact registration binding"),
    }
}
fn receipt(response: Response) -> AppUnregisterOperationRecord {
    match response {
        Response::AppUnregisterOperation(Some(value)) => value,
        _ => panic!("expected unregister operation receipt"),
    }
}
async fn query(service: &CenteralService) -> Response {
    service
        .handle(
            APP,
            Request::GetAppUnregisterOperation {
                operation_id: operation(),
                expected_account: ACCOUNT.into(),
            },
        )
        .await
}
async fn snapshot(service: &CenteralService) -> (serde_json::Value, Vec<u8>) {
    let state = serde_json::to_value(&*service.state.lock().await).unwrap();
    (
        state,
        std::fs::read(state_path(&service.base_path)).unwrap(),
    )
}
async fn rejects_unchanged(
    runtime: &ServiceRuntime,
    service: &CenteralService,
    joined: &JoinedAppUnregisterProvider,
    expected: AppRegistrationBinding,
) {
    let before = snapshot(service).await;
    let response = runtime
        .cancel_app_unregister_after_join(joined, APP, operation(), expected)
        .await;
    let after = snapshot(service).await;
    assert!(matches!(response, Response::Error { code, .. } if code == "unregister_continuity"));
    assert_eq!(after, before);
}

// Preserve both the original and replacement nodes, including on a failed
// assertion. No fixture failure deletes an unexpected replacement's contents.
struct Replacement {
    fixture: Arc<Fixture>,
    path: PathBuf,
    retained: PathBuf,
    replacement_evidence: PathBuf,
    restored: bool,
}
impl Replacement {
    fn directory(fixture: Arc<Fixture>, path: PathBuf, label: &str) -> Self {
        let retained = fixture.root.join(format!("{label}-original"));
        let replacement_evidence = fixture.root.join(format!("{label}-replacement"));
        std::fs::rename(&path, &retained).unwrap();
        let value = Self {
            fixture,
            path,
            retained,
            replacement_evidence,
            restored: false,
        };
        std::fs::create_dir(&value.path).unwrap();
        value
    }
    fn restore(&mut self) -> std::io::Result<()> {
        if self.restored {
            return Ok(());
        }
        if self.path.exists() {
            std::fs::rename(&self.path, &self.replacement_evidence)?;
        }
        std::fs::rename(&self.retained, &self.path)?;
        self.restored = true;
        Ok(())
    }
}
impl Drop for Replacement {
    fn drop(&mut self) {
        if self.restore().is_err() {
            self.fixture.fail("owned registry/store restoration failed");
        }
    }
}

#[tokio::test]
async fn joined_token_is_unavailable_until_actual_retirement_barrier_closes() {
    exercise(|fixture| async move {
        let held = fixture.hold();
        let old = fixture.start("store", ACCOUNT, Some(&held)).await;
        let identity = old
            .runtime
            .app_unregister_provider_identity()
            .await
            .unwrap();
        let mut task = tokio::spawn(old.runtime.clone().shutdown_for_app_unregister());
        let entered = tokio::time::timeout(WAIT, held.entered.notified())
            .await
            .is_ok();
        let early = tokio::time::timeout(Duration::from_millis(50), &mut task).await;
        let returned_early = early.is_ok();
        let endpoint_before_release = old.endpoint.exists();
        held.release();
        let result = match early {
            Ok(result) => result,
            Err(_) => fixture.join_owned(&mut task).await,
        };
        let joined = result.unwrap().unwrap();
        assert!(entered && !returned_early && endpoint_before_release);
        assert_eq!(joined.identity(), &identity);
        assert_ne!(joined.identity().retirement_id(), 0);
        assert_eq!(old.runtime.retirement_status(), RetirementStatus::Closed);
        assert!(!old.endpoint.exists());
    })
    .await;
}

#[tokio::test]
async fn replacing_startup_store_same_path_rejects_proof_but_still_joins_shutdown() {
    exercise(|fixture| async move {
        let held = fixture.hold();
        let old = fixture.start("store", ACCOUNT, Some(&held)).await;
        let bytes = std::fs::read(state_path(&old.store)).unwrap();
        let mut replacement = Replacement::directory(fixture.clone(), old.store.clone(), "store-swap");
        let mut task = tokio::spawn(old.runtime.clone().shutdown_for_app_unregister());
        let entered = tokio::time::timeout(WAIT, held.entered.notified()).await.is_ok();
        let early = tokio::time::timeout(Duration::from_millis(50), &mut task).await;
        let returned_early = early.is_ok();
        held.release();
        let result = match early { Ok(result) => result, Err(_) => fixture.join_owned(&mut task).await };
        replacement.restore().unwrap();
        let proof = result.unwrap();
        assert!(entered && !returned_early);
        assert!(matches!(proof, Err(message) if message.contains("shutdown joined") && message.contains("proof unavailable")));
        assert_eq!(old.runtime.retirement_status(), RetirementStatus::Closed);
        assert!(!old.endpoint.exists());
        assert_eq!(std::fs::read(state_path(&old.store)).unwrap(), bytes);
    }).await;
}

#[tokio::test]
async fn actual_join_then_fresh_load_persists_basis_and_replays_after_reopen() {
    exercise(|fixture| async move {
        let old = fixture.start("store", ACCOUNT, None).await;
        let joined = fixture.joined(old.runtime.clone()).await;
        // Open only after the actual wrapper returned its retained proof.
        let current = fixture.start("store", ACCOUNT, None).await;
        let first = receipt(
            current
                .runtime
                .cancel_app_unregister_after_join(&joined, APP, operation(), old.expected.clone())
                .await,
        );
        assert_eq!(first.outcome, AppUnregisterOutcome::Cancelled);
        assert_eq!(first.expected, old.expected);
        assert_eq!(
            first.decision_provider_instance,
            current.expected.provider_instance
        );
        assert_eq!(
            first.closure_basis,
            Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
                provider_instance: joined.identity().provider_instance().into(),
                retirement_id: joined.identity().retirement_id(),
            })
        );
        assert_eq!(receipt(query(&current.service).await), first);
        let before = snapshot(&current.service).await;
        assert_eq!(
            receipt(
                current
                    .runtime
                    .cancel_app_unregister_after_join(
                        &joined,
                        APP,
                        operation(),
                        old.expected.clone()
                    )
                    .await
            ),
            first
        );
        assert_eq!(snapshot(&current.service).await, before);
        assert!(fixture.normal_close(current.runtime.clone()).await);
        let reopened = fixture.start("store", ACCOUNT, None).await;
        assert_eq!(receipt(query(&reopened.service).await), first);
        let before = snapshot(&reopened.service).await;
        assert_eq!(
            receipt(
                reopened
                    .runtime
                    .cancel_app_unregister_after_join(
                        &joined,
                        APP,
                        operation(),
                        old.expected.clone()
                    )
                    .await
            ),
            first
        );
        assert_eq!(snapshot(&reopened.service).await, before);
    })
    .await;
}

#[tokio::test]
async fn same_account_other_store_wrong_account_and_wrong_expected_instance_cannot_use_proof() {
    exercise(|fixture| async move {
        let old = fixture.start("store", ACCOUNT, None).await;
        let joined = fixture.joined(old.runtime.clone()).await;
        let other_store = fixture.start("different-store", ACCOUNT, None).await;
        rejects_unchanged(
            &other_store.runtime,
            &other_store.service,
            &joined,
            old.expected.clone(),
        )
        .await;
        assert!(fixture.normal_close(other_store.runtime.clone()).await);
        let wrong_account = fixture.start("store", OTHER_ACCOUNT, None).await;
        rejects_unchanged(
            &wrong_account.runtime,
            &wrong_account.service,
            &joined,
            old.expected.clone(),
        )
        .await;
        assert!(fixture.normal_close(wrong_account.runtime.clone()).await);
        let current = fixture.start("store", ACCOUNT, None).await;
        let mut wrong = old.expected.clone();
        wrong.provider_instance = "ef".repeat(16);
        rejects_unchanged(&current.runtime, &current.service, &joined, wrong).await;
        let mut wrong = old.expected.clone();
        wrong.account_public_key = OTHER_ACCOUNT.into();
        rejects_unchanged(&current.runtime, &current.service, &joined, wrong).await;
    })
    .await;
}

#[tokio::test]
async fn existing_new_generation_cancel_enrichment_rolls_back_on_persist_failure() {
    exercise(|fixture| async move {
        let old = fixture.start("store", ACCOUNT, None).await;
        let joined = fixture.joined(old.runtime.clone()).await;
        let current = fixture.start("store", ACCOUNT, None).await;
        let original = receipt(
            current
                .service
                .handle(
                    APP,
                    Request::CancelAppUnregisterOperation {
                        operation_id: operation(),
                        expected: old.expected.clone(),
                    },
                )
                .await,
        );
        assert_eq!(original.outcome, AppUnregisterOutcome::Cancelled);
        assert!(original.closure_basis.is_none());
        assert_ne!(
            original.decision_provider_instance,
            old.expected.provider_instance
        );
        let before = snapshot(&current.service).await;
        let mut blocked = Replacement::directory(
            fixture.clone(),
            state_path(&current.store),
            "registry-block",
        );
        let response = current
            .runtime
            .cancel_app_unregister_after_join(&joined, APP, operation(), old.expected.clone())
            .await;
        let during = serde_json::to_value(&*current.service.state.lock().await).unwrap();
        let retained_bytes = std::fs::read(&blocked.retained).unwrap();
        blocked.restore().unwrap();
        assert!(matches!(response, Response::Error { code, .. } if code == "storage"));
        assert_eq!(during, before.0);
        assert_eq!(retained_bytes, before.1);
        assert_eq!(snapshot(&current.service).await, before);
        assert_eq!(receipt(query(&current.service).await), original);
        let enriched = receipt(
            current
                .runtime
                .cancel_app_unregister_after_join(&joined, APP, operation(), old.expected.clone())
                .await,
        );
        assert_eq!(enriched.operation_id, original.operation_id);
        assert_eq!(enriched.expected, original.expected);
        assert_eq!(
            enriched.decision_provider_instance,
            original.decision_provider_instance
        );
        assert_eq!(enriched.outcome, original.outcome);
        assert!(enriched.closure_basis.is_some());
        let before = snapshot(&current.service).await;
        assert_eq!(
            receipt(
                current
                    .runtime
                    .cancel_app_unregister_after_join(
                        &joined,
                        APP,
                        operation(),
                        old.expected.clone()
                    )
                    .await
            ),
            enriched
        );
        assert_eq!(snapshot(&current.service).await, before);
    })
    .await;
}

#[tokio::test]
async fn state_preloaded_before_old_join_cannot_gain_authority_by_late_bind() {
    exercise(|fixture| async move {
        let old = fixture.start("store", ACCOUNT, None).await;
        let preloaded = fixture.open(&old.store);
        // This service's State exists before actual old shutdown, even though
        // its ordinary IPC runtime is deliberately bound only afterward.
        let joined = fixture.joined(old.runtime.clone()).await;
        let (late_runtime, _) = fixture.bind(preloaded.clone(), None).await;
        rejects_unchanged(&late_runtime, &preloaded, &joined, old.expected.clone()).await;
        assert!(fixture.normal_close(late_runtime).await);
        // Reopening after join is the positive control for the same directory.
        let fresh = fixture.start("store", ACCOUNT, None).await;
        let result = receipt(
            fresh
                .runtime
                .cancel_app_unregister_after_join(&joined, APP, operation(), old.expected.clone())
                .await,
        );
        assert!(result.closure_basis.is_some());
    })
    .await;
}
