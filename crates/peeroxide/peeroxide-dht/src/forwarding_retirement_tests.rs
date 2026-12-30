//! Retained-task ownership tests only. Completion receipts are constructed here;
//! actual actor reply classification is covered by the separate RPC tests.
//! No endpoint, remote cancellation, or successful fresh connection is implied.
//! The final destroy regression below is separately scoped: when executed it
//! starts one isolated loopback DHT and high-level server, with no public peers.

use super::*;
use crate::rpc::DhtError;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::oneshot;

// An assertion/timeout must not silently drop the last retained worker handle.
// These tests have no external resources; the leaked owner is failure evidence,
// never a successful cleanup receipt.
struct KeepUntilJoined(Option<Arc<ForwardingGroup>>);

impl KeepUntilJoined {
    fn new(group: &Arc<ForwardingGroup>) -> Self {
        Self(Some(Arc::clone(group)))
    }

    async fn release_after_join(&mut self) {
        let entries = self
            .0
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .requests
            .clone();
        for entry in entries {
            assert!(entry.state.lock().await.task.is_none(), "worker not joined");
        }
        self.0.take();
    }
}

impl Drop for KeepUntilJoined {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            std::mem::forget(group);
        }
    }
}

async fn is_pending<F: Future>(mut future: Pin<&mut F>) -> bool {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}

fn completed_error() -> HandshakeRequestCompletion {
    HandshakeRequestCompletion {
        response: Err(DhtError::RequestFailed("owned fixture response".into())),
        settled: true,
        followup_allowed: true,
    }
}

async fn joined(group: &ForwardingGroup) -> Result<(), HyperDhtError> {
    tokio::time::timeout(Duration::from_secs(5), group.join())
        .await
        .expect("retained worker did not join within the test budget")
}

fn assert_debt(result: Result<(), HyperDhtError>, expected: &str) {
    assert!(
        matches!(result, Err(HyperDhtError::StreamEstablishment(message)) if message.contains(expected))
    );
}

#[tokio::test]
async fn cancelled_response_and_join_waiters_keep_the_exact_request_worker() {
    let group = Arc::new(ForwardingGroup::default());
    let mut retained = KeepUntilJoined::new(&group);
    let guard = ForwardingGuard::new(Arc::clone(&group));
    let (release, released) = oneshot::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let worker_completed = Arc::clone(&completed);
    let entry = group
        .enroll(async move {
            let _ = released.await;
            worker_completed.store(true, Ordering::SeqCst);
            completed_error()
        })
        .unwrap();
    let task_id = entry.state.lock().await.task.as_ref().unwrap().id();

    let mut response = Box::pin(entry.response());
    assert!(is_pending(response.as_mut()).await);
    drop(response);
    assert_eq!(
        entry.state.lock().await.task.as_ref().unwrap().id(),
        task_id
    );
    assert!(!completed.load(Ordering::SeqCst));

    // Dropping the operation closes enrollment; it does not abort the queued RPC.
    drop(guard);
    assert!(group.is_closed());
    let mut closing = Box::pin(group.join());
    assert!(is_pending(closing.as_mut()).await);
    drop(closing);
    assert_eq!(
        entry.state.lock().await.task.as_ref().unwrap().id(),
        task_id
    );
    assert!(!completed.load(Ordering::SeqCst));

    release.send(()).unwrap();
    joined(&group).await.unwrap();
    assert!(completed.load(Ordering::SeqCst));
    assert!(matches!(entry.response().await,
        Err(HyperDhtError::Dht(DhtError::RequestFailed(message)))
            if message == "owned fixture response"));
    // Consuming the response does not erase the independently retained receipt.
    group.finish_for_retry().await.unwrap();
    assert!(matches!(entry.response().await,
        Err(HyperDhtError::StreamEstablishment(message))
            if message == "handshake response already consumed"));
    retained.release_after_join().await;
}

#[tokio::test]
async fn closed_group_rejects_enrollment_without_starting_the_request() {
    let group = Arc::new(ForwardingGroup::default());
    let mut retained = KeepUntilJoined::new(&group);
    let starts = Arc::new(AtomicUsize::new(0));
    let request_starts = Arc::clone(&starts);
    drop(ForwardingGuard::new(Arc::clone(&group)));
    let result = group.enroll(async move {
        request_starts.fetch_add(1, Ordering::SeqCst);
        completed_error()
    });
    assert!(matches!(result, Err(HyperDhtError::Destroyed)));
    tokio::task::yield_now().await;
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(group.state.lock().unwrap().requests.is_empty());
    joined(&group).await.unwrap();
    retained.release_after_join().await;
}

#[tokio::test]
async fn lost_actor_receipt_is_sticky_and_does_not_skip_other_request_joins() {
    let group = Arc::new(ForwardingGroup::default());
    let mut retained = KeepUntilJoined::new(&group);
    let lost = group
        .enroll(async {
            HandshakeRequestCompletion {
                response: Err(DhtError::ChannelClosed),
                settled: false,
                followup_allowed: false,
            }
        })
        .unwrap();
    let (release, released) = oneshot::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let worker_completed = Arc::clone(&completed);
    let other = group
        .enroll(async move {
            let _ = released.await;
            worker_completed.store(true, Ordering::SeqCst);
            completed_error()
        })
        .unwrap();
    group.close();
    release.send(()).unwrap();
    assert_debt(joined(&group).await, "lost its actor completion receipt");
    assert!(group.followup_allowed().await.is_err());
    assert!(completed.load(Ordering::SeqCst));
    assert!(other.state.lock().await.task.is_none());
    assert!(lost.state.lock().await.task.is_none());
    assert_debt(
        group.finish_for_retry().await,
        "lost its actor completion receipt",
    );
    assert!(matches!(lost.response().await,
        Err(HyperDhtError::StreamEstablishment(message))
            if message.contains("lost its actor completion receipt")));
    retained.release_after_join().await;
}

#[tokio::test]
async fn panicked_request_is_joined_but_never_becomes_a_retry_receipt() {
    let group = Arc::new(ForwardingGroup::default());
    let mut retained = KeepUntilJoined::new(&group);
    let entry = group
        .enroll(async {
            panic!("owned handshake task panic fixture");
            #[allow(unreachable_code)]
            completed_error()
        })
        .unwrap();
    group.close();
    assert_debt(joined(&group).await, "worker did not complete normally");
    assert!(entry.state.lock().await.task.is_none());
    assert_debt(
        group.finish_for_retry().await,
        "worker did not complete normally",
    );
    assert_debt(joined(&group).await, "worker did not complete normally");
    retained.release_after_join().await;
}

#[tokio::test]
async fn terminal_actor_receipts_settle_ownership_but_forbid_followup() {
    for response in [
        DhtError::Suspended,
        DhtError::Destroyed,
        DhtError::ChannelClosed,
    ] {
        let group = Arc::new(ForwardingGroup::default());
        let mut retained = KeepUntilJoined::new(&group);
        let entry = group
            .enroll(async move {
                HandshakeRequestCompletion {
                    response: Err(response),
                    settled: true,
                    followup_allowed: false,
                }
            })
            .unwrap();
        group.close();
        joined(&group).await.unwrap();
        assert!(!group.followup_allowed().await.unwrap());
        assert!(matches!(
            entry.response().await,
            Err(HyperDhtError::Dht(
                DhtError::Suspended | DhtError::Destroyed | DhtError::ChannelClosed
            ))
        ));
        assert_debt(
            group.finish_for_retry().await,
            "actor rejected further connection work",
        );
        // Consumed terminal response is still a joined worker, not retry permission.
        joined(&group).await.unwrap();
        retained.release_after_join().await;
    }
}

struct ShutdownObjects {
    _runtime: libudx::UdxRuntime,
    dht: crate::hyperdht::HyperDhtHandle,
    server: crate::hyperdht::HyperDhtServer,
    actor: Option<tokio::task::JoinHandle<Result<(), HyperDhtError>>>,
    server_task: Option<tokio::task::JoinHandle<()>>,
    _events: tokio::sync::mpsc::UnboundedReceiver<crate::hyperdht::ServerEvent>,
}

// No assertion or timeout may detach these exact owned jobs. Uncertain cleanup
// keeps the whole fixture, including runtime/socket owners, available as debt.
struct KeepShutdownUntilJoined(Option<ShutdownObjects>);

impl Drop for KeepShutdownUntilJoined {
    fn drop(&mut self) {
        if let Some(owned) = self.0.take() {
            std::mem::forget(owned);
        }
    }
}

impl ShutdownObjects {
    async fn exercise_destroy(&mut self) -> Result<(), String> {
        let listen = tokio::time::timeout(Duration::from_secs(5), self.server.listen()).await;
        // Retain the actual server job before any later close can take its handle
        // into a by-value wait. This is owned test state, not a production hook.
        self.server_task = self
            .server
            .task
            .lock()
            .map_err(|_| "server task ownership lock poisoned".to_owned())?
            .take();
        match listen {
            Ok(Ok(())) => {}
            other => return Err(format!("isolated server listen did not succeed: {other:?}")),
        }
        if !self.server.listening() || self.server_task.is_none() {
            return Err("isolated server never became a live owned listener".into());
        }
        let forwarding = self
            .dht
            .setup_registry
            .begin_forwarding()
            .map_err(|error| format!("forwarding admission failed: {error}"))?;
        let group = forwarding.group();
        group
            .enroll(async {
                HandshakeRequestCompletion {
                    response: Err(DhtError::ChannelClosed),
                    settled: false,
                    followup_allowed: false,
                }
            })
            .map_err(|error| format!("lost-reply fixture enrollment failed: {error}"))?;
        drop(forwarding);

        let destroyed = tokio::time::timeout(Duration::from_secs(5), self.dht.destroy()).await;
        let original_debt = matches!(&destroyed,
            Ok(Err(HyperDhtError::StreamEstablishment(message)))
                if message == "handshake request lost its actor completion receipt");
        // Snapshot this before fallback cleanup; explicit server.close later must
        // never repair the assertion about what dht.destroy actually did.
        let server_closed_by_destroy = self.server.closed() && !self.server.listening();
        let actor_result = self.join_actor().await;
        if !original_debt || !server_closed_by_destroy || actor_result.is_err() {
            return Err(format!(
                "destroy must preserve debt after real shutdown: result={destroyed:?}, server_closed_before_cleanup={server_closed_by_destroy}, actor_join={actor_result:?}"
            ));
        }
        // The original missing receipt remains missing even after DHT teardown.
        match group.finish_for_retry().await {
            Err(HyperDhtError::StreamEstablishment(message))
                if message == "handshake request lost its actor completion receipt" =>
            {
                Ok(())
            }
            other => Err(format!(
                "shutdown erased the original forwarding debt: {other:?}"
            )),
        }
    }

    async fn join_actor(&mut self) -> Result<(), String> {
        let Some(task) = self.actor.as_mut() else {
            return Ok(());
        };
        match tokio::time::timeout(Duration::from_secs(5), task).await {
            Ok(outcome) => {
                self.actor.take();
                match outcome {
                    Ok(Ok(())) => Ok(()),
                    other => Err(format!("owned DHT actor did not exit normally: {other:?}")),
                }
            }
            Err(_) => Err("owned DHT actor join timed out; exact handle retained".into()),
        }
    }

    async fn cleanup(&mut self) -> Result<(), String> {
        let mut failures = Vec::new();
        // This also handles setup errors before the task was transferred.
        if self.server_task.is_none() {
            match self.server.task.lock() {
                Ok(mut slot) => self.server_task = slot.take(),
                Err(_) => failures.push("server task ownership lock poisoned".to_owned()),
            }
        }
        match tokio::time::timeout(Duration::from_secs(5), self.server.close()).await {
            Ok(Ok(())) => {}
            other => failures.push(format!("ordinary server cleanup unresolved: {other:?}")),
        }
        if self.actor.is_some() {
            // Fallback cleanup calls the ordinary owned actor API directly. It
            // does not turn an early-return high-level destroy into a test pass.
            let stop = tokio::time::timeout(Duration::from_secs(5), self.dht.dht.destroy()).await;
            match stop {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failures.push(format!("ordinary DHT actor shutdown reply failed: {error}"))
                }
                Err(_) => failures.push("ordinary DHT actor shutdown request timed out".into()),
            }
            if let Err(error) = self.join_actor().await {
                failures.push(error);
            }
        }
        if let Some(task) = self.server_task.as_mut() {
            match tokio::time::timeout(Duration::from_secs(5), task).await {
                Ok(outcome) => {
                    self.server_task.take();
                    if let Err(error) = outcome {
                        failures.push(format!("owned server task did not exit normally: {error}"));
                    }
                }
                Err(_) => {
                    failures.push("owned server task join timed out; exact handle retained".into())
                }
            }
        }
        if !self.server.closed() || self.actor.is_some() || self.server_task.is_some() {
            failures.push("owned shutdown is not fully observed".into());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}

#[tokio::test]
async fn forwarding_debt_does_not_skip_real_server_and_dht_shutdown() {
    use crate::hyperdht::{HyperDhtConfig, HyperDhtServerOptions, spawn};
    let runtime = libudx::UdxRuntime::new().expect("owned runtime creation");
    let mut config = HyperDhtConfig::isolated();
    config.dht.host = "127.0.0.1".into();
    config.dht.ephemeral = Some(true);
    config.network_watch_interval = None;
    let (actor, dht, events) = spawn(&runtime, config)
        .await
        .expect("isolated owned DHT startup");
    let server = dht.create_server(HyperDhtServerOptions::default());
    let mut owner = KeepShutdownUntilJoined(Some(ShutdownObjects {
        _runtime: runtime,
        dht,
        server,
        actor: Some(actor),
        server_task: None,
        _events: events,
    }));
    let exercise = owner.0.as_mut().unwrap().exercise_destroy().await;
    let cleanup = owner.0.as_mut().unwrap().cleanup().await;
    if cleanup.is_ok() {
        drop(owner.0.take());
    }
    assert!(
        cleanup.is_ok(),
        "fixture cleanup unresolved (owners retained): {cleanup:?}; exercise={exercise:?}"
    );
    assert!(exercise.is_ok(), "destroy regression: {exercise:?}");
}
