//! Retained local worker ownership only; no synthetic transport success.
use super::*;
use std::net::Ipv4Addr;
fn lane() -> Lane {
    let (outgoing, _receiver) = mpsc::channel(QUEUE);
    Lane {
        machine: Mutex::new(
            Negotiation::new(
                Local {
                    account: [1; 32],
                    local: [2; 32],
                    remote: [3; 32],
                    local_address: Ipv4Addr::new(100, 64, 0, 2),
                    remote_address: Ipv4Addr::new(100, 64, 0, 3),
                    initiated_here: true,
                    mtu: 1280,
                },
                [4; 32],
                Instant::now(),
            )
            .unwrap(),
        ),
        outgoing,
        incoming: Mutex::new(VecDeque::new()),
        worker: AsyncMutex::new(Worker::default()),
        error: Mutex::new(None),
    }
}
#[tokio::test]
async fn cancelled_join_retains_actual_worker_then_caches_completion() {
    let lane = lane();
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    {
        let mut worker = lane.worker.lock().await;
        worker.join = Some(tokio::spawn(async move {
            let _ = wait.await;
            Ok(())
        }));
    }
    let cancelled = tokio::time::timeout(Duration::from_millis(5), lane.join())
        .await
        .is_err();
    let retained = !release.is_closed();
    let sent = release.send(()).is_ok();
    let joined = tokio::time::timeout(Duration::from_secs(1), lane.join()).await;
    assert!(cancelled && retained && sent);
    assert_eq!(joined.unwrap(), Ok(()));
    assert_eq!(lane.join().await, Ok(()));
    assert!(lane.worker.lock().await.join.is_none());
}
#[tokio::test]
async fn actual_worker_panic_is_sticky_unresolved_ownership_not_success() {
    let lane = lane();
    let gate = Arc::new(Gate::new());
    let close = CloseAdmission(gate.clone());
    lane.worker.lock().await.join = Some(tokio::spawn(async move {
        let _close = close;
        panic!("owned worker fixture panic")
    }));
    let first = lane.join().await.unwrap_err();
    assert!(first.contains("ownership unresolved"));
    assert_eq!(lane.join().await.unwrap_err(), first);
    assert!(gate.enter().is_err());
}

#[tokio::test]
async fn abort_before_first_poll_closes_fixed_admission_and_is_not_join_success() {
    let gate = Arc::new(Gate::new());
    let close = CloseAdmission(gate.clone());
    let worker = tokio::spawn(async move {
        let _close = close;
        std::future::pending::<()>().await;
    });
    worker.abort();
    let result = worker.await;
    assert!(result.unwrap_err().is_cancelled());
    assert!(gate.enter().is_err());
}
