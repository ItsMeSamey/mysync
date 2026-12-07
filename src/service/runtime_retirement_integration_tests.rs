//! Exercises real ServiceRuntime IPC/backend ownership with an injected barrier.
//! These tests do not claim an OS VPN/helper integration pass.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct ReleaseOnDrop(Arc<Notify>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn await_status(runtime: &ServiceRuntime, expected: impl Fn(&RetirementStatus) -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !expected(&runtime.retirement_status()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retirement did not reach expected status");
}

#[tokio::test]
async fn cancelled_waiter_preserves_real_ipc_until_barrier_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = temp.path().join("endpoint.json");
    let service = CenteralService::open(temp.path().join("service")).unwrap();
    let state = Arc::downgrade(&service.state);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release_on_failure = ReleaseOnDrop(release.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let barrier: runtime_retirement::Cleanup = Arc::new({
        let entered = entered.clone();
        let release = release.clone();
        let calls = calls.clone();
        move || {
            let entered = entered.clone();
            let release = release.clone();
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        }
    });
    let runtime = bind_service_with_retirement_barrier(service, endpoint.clone(), Some(barrier))
        .await
        .unwrap();
    let id = runtime.retirement_id();
    let waiter = tokio::spawn(runtime.clone().shutdown());
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert!(endpoint.exists());
    assert!(!runtime.is_ipc_finished());
    assert!(!*runtime.tasks.stop_producers.borrow());
    let client = centeral_sdk::Client::connect_to("retirement.owned.fixture", &endpoint)
        .await
        .unwrap();
    client
        .register_app("Retirement owned fixture", vec![])
        .await
        .unwrap();
    drop(client);
    release.notify_one();
    let other = runtime.clone();
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(runtime.shutdown(), other.shutdown());
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!endpoint.exists());
    assert!(state.upgrade().is_none());
    assert!(!runtime_retirements().iter().any(|record| record.id == id));
}

#[tokio::test]
async fn barrier_debt_keeps_real_resources_and_never_reports_runtime_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = temp.path().join("endpoint.json");
    let service = CenteralService::open(temp.path().join("service")).unwrap();
    let state = Arc::downgrade(&service.state);
    let calls = Arc::new(AtomicUsize::new(0));
    let barrier: runtime_retirement::Cleanup = Arc::new({
        let calls = calls.clone();
        move || {
            let calls = calls.clone();
            Box::pin(async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err("injected route cleanup debt".into())
                } else {
                    Ok(())
                }
            })
        }
    });
    let runtime = bind_service_with_retirement_barrier(service, endpoint.clone(), Some(barrier))
        .await
        .unwrap();
    let id = runtime.retirement_id();
    let waiter = tokio::spawn(runtime.clone().shutdown());
    await_status(&runtime, |status| {
        matches!(status, RetirementStatus::Debt { .. })
    })
    .await;
    assert!(!waiter.is_finished());
    assert!(endpoint.exists());
    assert!(!*runtime.tasks.stop_producers.borrow());
    let client = centeral_sdk::Client::connect_to("retirement.debt.fixture", &endpoint)
        .await
        .unwrap();
    client.register_app("Debt fixture", vec![]).await.unwrap();
    drop(client);
    // Last external Drop does not erase debt or start a second cleanup attempt.
    waiter.abort();
    let _ = waiter.await;
    drop(runtime);
    assert!(state.upgrade().is_some());
    assert!(runtime_retirements().iter().any(|record| record.id == id && matches!(record.status, RetirementStatus::Debt { .. })));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if retry_runtime_retirement(id) {
                break;
            }
            tokio::task::yield_now().await;
        }
        loop {
            if !runtime_retirements().iter().any(|record| record.id == id) {
                break;
            }
            tokio::task::yield_now().await;
        }
        while state.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!endpoint.exists());
}

#[tokio::test]
async fn last_external_handle_requests_owned_retirement_without_an_explicit_waiter() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = temp.path().join("endpoint.json");
    let service = CenteralService::open(temp.path().join("service")).unwrap();
    let state = Arc::downgrade(&service.state);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release_on_failure = ReleaseOnDrop(release.clone());
    let barrier: runtime_retirement::Cleanup = Arc::new({
        let entered = entered.clone();
        let release = release.clone();
        move || {
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        }
    });
    let runtime = bind_service_with_retirement_barrier(service, endpoint.clone(), Some(barrier))
        .await
        .unwrap();
    let id = runtime.retirement_id();
    let other = runtime.clone();
    drop(runtime);
    assert_eq!(other.retirement_status(), RetirementStatus::Active);
    drop(other);
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert!(endpoint.exists());
    assert!(state.upgrade().is_some());
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!endpoint.exists());
    assert!(!runtime_retirements().iter().any(|record| record.id == id));
}

#[tokio::test]
async fn failed_real_ipc_bind_retains_backend_until_startup_barrier_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = temp.path().join("endpoint-is-an-owned-directory");
    std::fs::create_dir(&endpoint).unwrap();
    let service = CenteralService::open(temp.path().join("service")).unwrap();
    let backend = service.backends.clone();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release_on_failure = ReleaseOnDrop(release.clone());
    let barrier: runtime_retirement::Cleanup = Arc::new({
        let entered = entered.clone();
        let release = release.clone();
        move || {
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        }
    });
    let startup = runtime_retirement::StartupGuard::new(barrier.clone()).unwrap();
    let id = startup.id();
    let failed = bind_service_with_startup_retirement(
        service,
        endpoint.clone(),
        Some(barrier),
        Some(startup),
    )
    .await;
    assert!(
        failed.is_err(),
        "a directory cannot become an IPC endpoint file"
    );
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert!(runtime_retirements().iter().any(|record| record.id == id));
    // This calls the real retained storage worker. Failed bind must not have
    // started backend destruction ahead of the underlay/monitor barrier.
    backend
        .create(
            temp.path().join("before-cleanup"),
            ResourceKind::AppendOnlyLog,
        )
        .await
        .unwrap();
    assert!(
        endpoint.is_dir(),
        "failed IPC bind removed an unrelated directory"
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while runtime_retirements().iter().any(|record| record.id == id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        backend
            .create(
                temp.path().join("after-cleanup"),
                ResourceKind::AppendOnlyLog
            )
            .await
            .is_err()
    );
    assert!(endpoint.is_dir());
}

#[tokio::test]
async fn cancelled_bind_waiter_joins_and_drops_the_real_published_server() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = temp.path().join("endpoint.json");
    let service = CenteralService::open(temp.path().join("service")).unwrap();
    let backend = service.backends.clone();
    let binding = Arc::new(retained_bind::OwnedBind::default());
    let published = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release_on_failure = ReleaseOnDrop(release.clone());
    binding
        .start({
            let endpoint = endpoint.clone();
            let published = published.clone();
            let release = release.clone();
            async move {
                let server = Server::bind(endpoint, service)
                    .await
                    .map_err(|error| error.to_string())?;
                published.notify_one();
                // Model an unobserved completed bind while retaining the actual SDK
                // Server. The real bind future is shielded for its entire execution,
                // including the earlier endpoint-rename await.
                release.notified().await;
                Ok(server)
            }
        })
        .unwrap();
    let mut exercise = tokio::spawn({
        let binding = binding.clone();
        let endpoint = endpoint.clone();
        async move {
            published.notified().await;
            assert!(endpoint.is_file());
            assert!(
                tokio::time::timeout(Duration::from_millis(10), binding.take())
                    .await
                    .is_err()
            );
            assert!(
                endpoint.is_file(),
                "cancelling a waiter must not erase unjoined ownership"
            );
        }
    });
    let observed = tokio::time::timeout(Duration::from_secs(2), &mut exercise).await;
    if observed.is_err() {
        exercise.abort();
        let _ = exercise.await;
    }
    release.notify_one();
    let closed = tokio::time::timeout(Duration::from_secs(2), binding.close()).await;
    let backend_closed = tokio::time::timeout(Duration::from_secs(2), backend.shutdown()).await;
    observed
        .expect("owned bind observation timed out")
        .expect("owned bind observation failed");
    closed
        .expect("retained SDK bind did not join")
        .expect("retained bind failed");
    backend_closed
        .expect("owned backend did not close")
        .expect("owned backend failed");
    assert!(!endpoint.exists());
    binding.close().await.unwrap();
}
