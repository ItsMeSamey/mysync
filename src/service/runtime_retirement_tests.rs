use super::*;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio::sync::Notify;

async fn settled(owner: &Arc<Retirement>) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let complete = lock(&owner.supervisor).as_ref().is_some_and(|task| {
                task.join
                    .try_lock()
                    .is_ok_and(|slot| slot.as_ref().is_none_or(JoinHandle::is_finished))
            });
            if complete {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retirement supervisor did not settle");
}

#[tokio::test]
async fn cancelled_waiter_and_last_external_drop_keep_actual_worker_owned() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let resource = Arc::new(());
    let weak_resource = Arc::downgrade(&resource);
    let owner = Retirement::new(Arc::new({
        let entered = entered.clone();
        let release = release.clone();
        let calls = calls.clone();
        move || {
            let entered = entered.clone();
            let release = release.clone();
            let calls = calls.clone();
            let owned = resource.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                release.notified().await;
                drop(owned);
                Ok(())
            })
        }
    }))
    .unwrap();
    let id = owner.id();
    owner.request();
    entered.notified().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), owner.wait_closed())
            .await
            .is_err()
    );
    owner.drop_external();
    drop(owner);
    assert!(weak_resource.upgrade().is_some());
    let retained = lock(registry()).get(&id).unwrap().clone();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), retained.wait_closed())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!records().iter().any(|record| record.id == id));
    drop(retained);
    assert!(weak_resource.upgrade().is_none());
}

#[tokio::test]
async fn cancelled_supervisor_retry_joins_original_worker_without_duplicate_cleanup() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let owner = Retirement::new(Arc::new({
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
    }))
    .unwrap();
    owner.request();
    entered.notified().await;
    let task = lock(&owner.supervisor).as_ref().unwrap().clone();
    task.join.lock().await.as_ref().unwrap().abort();
    settled(&owner).await;
    assert!(matches!(owner.status(), RetirementStatus::Debt { .. }));
    assert!(retry(owner.id()));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), owner.wait_closed())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(owner.status(), RetirementStatus::Closed);
    owner.drop_external();
}

#[tokio::test]
async fn worker_error_and_panic_remain_owned_until_explicit_same_owner_retry() {
    for panic_first in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let resource = Arc::new(());
        let weak = Arc::downgrade(&resource);
        let owner = Retirement::new(Arc::new({
            let calls = calls.clone();
            move || {
                let calls = calls.clone();
                let owned = resource.clone();
                Box::pin(async move {
                    let _owned = owned;
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        assert!(!panic_first, "injected retirement worker panic");
                        return Err("injected retained cleanup debt".into());
                    }
                    Ok(())
                })
            }
        }))
        .unwrap();
        let id = owner.id();
        owner.request();
        settled(&owner).await;
        assert!(matches!(owner.status(), RetirementStatus::Debt { .. }));
        owner.drop_external();
        drop(owner);
        assert!(weak.upgrade().is_some());
        let retained = lock(registry()).get(&id).unwrap().clone();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), retained.wait_closed())
                .await
                .is_err()
        );
        assert!(retry(id));
        tokio::time::timeout(Duration::from_secs(2), retained.wait_closed())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(retained);
        assert!(weak.upgrade().is_none());
    }
}

#[tokio::test]
async fn concurrent_waiters_all_join_the_single_supervisor() {
    let calls = Arc::new(AtomicUsize::new(0));
    let owner = Retirement::new(Arc::new({
        let calls = calls.clone();
        move || {
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }))
    .unwrap();
    owner.request();
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            owner.wait_closed(),
            owner.wait_closed(),
            owner.wait_closed()
        );
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!retry(owner.id()));
    owner.drop_external();
}

#[tokio::test]
async fn cancelled_constructor_retains_startup_resources_until_actual_cleanup() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let resource = Arc::new(());
    let weak = Arc::downgrade(&resource);
    let (created, ready) = tokio::sync::oneshot::channel();
    let constructor = tokio::spawn({
        let entered = entered.clone();
        let release = release.clone();
        async move {
            let guard = StartupGuard::new(Arc::new(move || {
                let entered = entered.clone();
                let release = release.clone();
                let resource = resource.clone();
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    drop(resource);
                    Ok(())
                })
            }))
            .unwrap();
            created.send(guard.id()).unwrap();
            std::future::pending::<()>().await;
            drop(guard);
        }
    });
    let id = ready.await.unwrap();
    assert!(
        !retry(id),
        "registry retry must not start an Active constructor"
    );
    constructor.abort();
    assert!(constructor.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert!(weak.upgrade().is_some());
    let retained = lock(registry()).get(&id).unwrap().clone();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), retained.wait_closed())
        .await
        .unwrap();
    drop(retained);
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn startup_handoff_preserves_registry_identity_and_one_external_handle() {
    let initial_calls = Arc::new(AtomicUsize::new(0));
    let final_calls = Arc::new(AtomicUsize::new(0));
    let resource = Arc::new(());
    let weak = Arc::downgrade(&resource);
    let mut startup = StartupGuard::new(Arc::new({
        let initial_calls = initial_calls.clone();
        let resource = resource.clone();
        move || {
            let initial_calls = initial_calls.clone();
            let resource = resource.clone();
            Box::pin(async move {
                initial_calls.fetch_add(1, Ordering::SeqCst);
                drop(resource);
                Ok(())
            })
        }
    }))
    .unwrap();
    let id = startup.id();
    startup
        .replace_cleanup(Arc::new({
            let final_calls = final_calls.clone();
            move || {
                let final_calls = final_calls.clone();
                let resource = resource.clone();
                Box::pin(async move {
                    final_calls.fetch_add(1, Ordering::SeqCst);
                    drop(resource);
                    Ok(())
                })
            }
        }))
        .unwrap();
    let folders = Arc::new(crate::service::folder_read::Registry::default());
    let abandoned = folders.reserve_runtime_binding().unwrap();
    assert!(folders.reserve_runtime_binding().is_err());
    drop(abandoned); // A cancelled reservation changes no actual runtime owner.
    let binding = folders.reserve_runtime_binding().unwrap();
    let runtime_owner = startup.into_runtime();
    binding.bind(&runtime_owner);
    assert!(folders.reserve_runtime_binding().is_err());
    assert_eq!(final_calls.load(Ordering::SeqCst), 0);
    let admissions = AtomicUsize::new(0);
    runtime_owner
        .with_active_admission(|| {
            admissions.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
    assert_eq!(runtime_owner.id(), id);
    assert_eq!(runtime_owner.status(), RetirementStatus::Active);
    assert_eq!(runtime_owner.external.load(Ordering::SeqCst), 1);
    let mut retiring = Box::pin(runtime_owner.wait_retiring());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::future::Future::poll(retiring.as_mut(), cx).is_pending()
        ))
        .await
    );
    runtime_owner.drop_external();
    assert!(
        runtime_owner
            .with_active_admission(|| {
                admissions.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .is_err()
    );
    assert_eq!(admissions.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(2), async {
        retiring.as_mut().await;
        runtime_owner.wait_closed().await;
    })
    .await
    .unwrap();
    drop(retiring);
    assert_eq!(initial_calls.load(Ordering::SeqCst), 0);
    assert_eq!(final_calls.load(Ordering::SeqCst), 1);
    assert!(!records().iter().any(|record| record.id == id));
    drop(runtime_owner);
    assert!(weak.upgrade().is_none());
}
