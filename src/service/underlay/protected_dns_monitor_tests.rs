//! Watch-only regressions for the exact future used by both production DNS monitors.
use super::*;
use std::{future::poll_fn, pin::pin, task::Poll};

const LIMIT: Duration = Duration::from_secs(5);

async fn poll_pending(future: Pin<&mut (impl Future<Output = ()> + ?Sized)>) {
    let mut future = future;
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn normal_monitor_start_keeps_coverage_and_ordinary_stop_disarms_loss() {
    let (_source, source) = watch::channel(false);
    let (stop, stopped) = watch::channel(false);
    let (revoked, observed) = watch::channel(false);
    let future = revocation_monitor(source, stopped, revoked);
    assert!(
        !*observed.borrow(),
        "creating an owned monitor must not drop its armed guard"
    );
    let mut future = pin!(future);
    poll_pending(future.as_mut()).await;
    assert!(
        !*observed.borrow(),
        "a pending healthy monitor must retain coverage"
    );
    stop.send_replace(true);
    tokio::time::timeout(LIMIT, future).await.unwrap();
    assert!(
        !*observed.borrow(),
        "an observed ordinary stop disarms loss before destruction"
    );
}

#[test]
fn cancellation_before_first_poll_revokes_only_when_the_owned_future_drops() {
    let (_source, source) = watch::channel(false);
    let (_stop, stopped) = watch::channel(false);
    let (revoked, observed) = watch::channel(false);
    let future = revocation_monitor(source, stopped, revoked);
    assert!(
        !*observed.borrow(),
        "future construction is not cancellation"
    );
    drop(future);
    assert!(
        *observed.borrow(),
        "an unpolled abandoned monitor must close admission"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn abort_before_first_task_poll_retains_loss_until_actual_join() {
    let (_source, source) = watch::channel(false);
    let (_stop, stopped) = watch::channel(false);
    let (revoked, observed) = watch::channel(false);
    let task = tokio::spawn(revocation_monitor(source, stopped, revoked));
    // This current-thread task has not yielded since spawn. The monitor has not
    // polled, but its capture must already own the armed cancellation guard.
    assert!(!*observed.borrow());
    task.abort();
    let joined = tokio::time::timeout(LIMIT, task).await.unwrap();
    assert!(joined.unwrap_err().is_cancelled());
    assert!(
        *observed.borrow(),
        "joined cancellation must retain the loss signal"
    );
}

#[tokio::test]
async fn cancelling_a_pending_monitor_revokes_instead_of_claiming_normal_stop() {
    let (_source, source) = watch::channel(false);
    let (_stop, stopped) = watch::channel(false);
    let (revoked, observed) = watch::channel(false);
    {
        let mut future = pin!(revocation_monitor(source, stopped, revoked));
        poll_pending(future.as_mut()).await;
        assert!(!*observed.borrow());
    }
    assert!(*observed.borrow());
}

#[tokio::test]
async fn source_revocation_or_closure_wins_even_when_stop_is_also_ready() {
    for source_closed in [false, true] {
        let (source, source_events) = watch::channel(false);
        let (stop, stopped) = watch::channel(false);
        let (revoked, observed) = watch::channel(false);
        let future = revocation_monitor(source_events, stopped, revoked);
        assert!(!*observed.borrow());
        let mut future = pin!(future);
        poll_pending(future.as_mut()).await;
        if source_closed {
            drop(source);
        } else {
            source.send_replace(true);
        }
        stop.send_replace(true);
        tokio::time::timeout(LIMIT, future).await.unwrap();
        assert!(
            *observed.borrow(),
            "real loss must not be hidden by a simultaneous stop"
        );
    }
}
