//! Controller join/feedback tests only; no Provider, filesystem IO or remote ACK.
use super::*;
use tokio::sync::Notify;

fn owner() -> Arc<Controller> {
    let view = ui::Projection {
        scope: ui::Scope {
            controller: OpaqueId::new(),
            account_id: "a".repeat(64),
            generation: 7,
        },
        revision: 1,
        catalog: ui::CatalogState::Ready,
        own: Vec::new(),
        available: Vec::new(),
        addition_recovery: Vec::new(),
        pending_notifications: 0,
        choose_available: false,
        refresh_available: false,
        screen: ui::Screen::Overview,
    };
    super::tests::controller(view).0
}

#[tokio::test]
async fn live_original_join_keeps_cleanup_error_visible_and_remains_pollable() {
    let owner = owner();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let original = tokio::spawn({
        let entered = entered.clone();
        let release = release.clone();
        async move {
            entered.notify_one();
            release.notified().await;
            // This controlled task owns no IO/session. The assertion below is
            // about observing its original JoinHandle, not simulated IO success.
            Closure {
                tasks_joined: true,
                local_io_joined: true,
                sessions_settled: true,
                ..Closure::default()
            }
        }
    });
    let original_id = original.id();
    *owner
        .actor
        .get()
        .expect("initialized test actor slot")
        .lock()
        .await = Some(original);
    entered.notified().await;
    owner.set_cleanup_failure(CleanupStage::Host, ui::Issue::Io);
    let pending = owner.join().await;
    let still_owned = owner
        .actor
        .get()
        .expect("initialized test actor slot")
        .lock()
        .await
        .as_ref()
        .map(|task| task.id())
        == Some(original_id);
    // Release before assertions so an assertion failure cannot strand this task.
    release.notify_one();
    let joined = owner.join().await;
    assert!(
        still_owned && pending.actor_running && pending.cleanup_pending,
        "a timed-out wait must retain and identify the actual live original actor"
    );
    assert!(
        !pending.errors.is_empty(),
        "real cleanup failure must not become an empty waiting spinner"
    );
    assert!(
        !pending.can_release_current_owner() && !pending.fully_closed(),
        "an error projection must not release a running owner"
    );
    assert_eq!(
        pending.errors,
        vec![
            "Shared-folder host cleanup is still pending: local storage could not complete the operation. Keep Centeral open."
        ],
        "the bridge must receive fixed stage feedback rather than raw IO details or an empty wait"
    );
    assert!(
        !joined.actor_running
            && joined.fully_closed()
            && owner
                .actor
                .get()
                .expect("initialized test actor slot")
                .lock()
                .await
                .is_none(),
        "only the original actual join may stop polling and release this controlled owner"
    );
    let misleading = Closure {
        actor_running: true,
        tasks_joined: true,
        local_io_joined: true,
        sessions_settled: true,
        cleanup_pending: false,
        ..Closure::default()
    };
    assert!(
        !misleading.fully_closed() && !misleading.can_release_current_owner(),
        "live actor evidence must dominate otherwise joined-looking closure fields"
    );
    for (io_joined, sessions_settled) in [(false, true), (true, false)] {
        let unsettled = Closure {
            tasks_joined: true,
            local_io_joined: io_joined,
            sessions_settled,
            cleanup_pending: true,
            retained_recovery: Some(PathBuf::from("owned-test-recovery")),
            ..Closure::default()
        };
        assert!(
            !unsettled.fully_closed() && !unsettled.can_release_current_owner(),
            "a recovery locator cannot replace real local copy/outbound IO or session joins"
        );
    }
    owner.clear_cleanup_failure();
    let cached = owner.join().await;
    assert!(
        !cached.actor_running && cached.fully_closed(),
        "cached original closure was replaced by live-wait metadata"
    );
}

#[tokio::test]
async fn missing_or_panicked_actor_never_looks_like_retryable_live_cleanup() {
    let missing = owner();
    missing.set_cleanup_failure(CleanupStage::Ownership, ui::Issue::Unavailable);
    let absent = missing.join().await;
    assert!(
        !absent.actor_running
            && absent.cleanup_pending
            && !absent.can_release_current_owner()
            && !absent.errors.is_empty(),
        "missing original owner cannot authorize polling or cleanup success"
    );
    let panicked = owner();
    *panicked
        .actor
        .get()
        .expect("initialized test actor slot")
        .lock()
        .await = Some(tokio::spawn(async {
        panic!("owned test actor panic before any IO");
        #[allow(unreachable_code)]
        Closure::default()
    }));
    let failed = panicked.join().await;
    let cached = panicked.join().await;
    assert!(
        !failed.actor_running
            && failed.cleanup_pending
            && !failed.can_release_current_owner()
            && !failed.errors.is_empty(),
        "actual panic must retain terminal ownership debt, not masquerade as a live retry"
    );
    assert!(
        !cached.actor_running
            && cached.errors == failed.errors
            && !cached.can_release_current_owner(),
        "cached panic evidence was discarded or made retryable"
    );
}
