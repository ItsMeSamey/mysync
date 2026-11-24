//! Registry/socket tests. The scripted Runner is not remote ACL or Provider evidence.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::{sync::Notify, time::timeout};

struct SessionFixture {
    input: Ingress,
    status: watch::Sender<SessionStatus>,
}
struct FakeRunner {
    sequence: AtomicU64,
    sessions: Mutex<HashMap<String, SessionFixture>>,
    opened: Notify,
    release: Notify,
    hold_admission: AtomicBool,
    fail_close: AtomicBool,
    revoked: AtomicBool,
    reject_admission: AtomicBool,
    wrong_close_id: AtomicBool,
    fail_joined: AtomicBool,
    joined_calls: AtomicU64,
    sends: AtomicU64,
    closes: AtomicU64,
}
impl Default for FakeRunner {
    fn default() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            sessions: Mutex::new(HashMap::new()),
            opened: Notify::new(),
            release: Notify::new(),
            hold_admission: AtomicBool::new(false),
            fail_close: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            reject_admission: AtomicBool::new(false),
            wrong_close_id: AtomicBool::new(false),
            fail_joined: AtomicBool::new(false),
            joined_calls: AtomicU64::new(0),
            sends: AtomicU64::new(0),
            closes: AtomicU64::new(0),
        }
    }
}
impl Runner for FakeRunner {
    fn admission_open(&self) -> bool {
        !self.revoked.load(Ordering::SeqCst)
    }
    fn reserve<'a>(
        &'a self,
        _association_id: &'a str,
    ) -> Work<'a, Result<SessionOperationId, String>> {
        Box::pin(async move {
            Ok(SessionOperationId {
                namespace: "1".repeat(32),
                sequence: self.sequence.fetch_add(1, Ordering::SeqCst) + 1,
            })
        })
    }
    fn admit<'a>(
        &'a self,
        operation: &'a SessionOperationId,
        input: Ingress,
    ) -> Work<'a, Result<AdmittedSession, String>> {
        Box::pin(async move {
            self.opened.notify_one();
            if self.hold_admission.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            let id = format!("session-{}", operation.sequence);
            let (status, receiver) =
                watch::channel(if self.reject_admission.load(Ordering::SeqCst) {
                    SessionStatus::Rejected
                } else {
                    SessionStatus::Open
                });
            self.sessions
                .lock()
                .unwrap()
                .insert(id.clone(), SessionFixture { input, status });
            Ok(AdmittedSession {
                id,
                status: receiver,
            })
        })
    }
    fn send<'a>(&'a self, session_id: &'a str, payload: &'a [u8]) -> Work<'a, Result<(), String>> {
        Box::pin(async move {
            self.sends.fetch_add(1, Ordering::SeqCst);
            let sessions = self.sessions.lock().unwrap();
            let session = sessions.get(session_id).ok_or("unknown scripted session")?;
            if *session.status.borrow() != SessionStatus::Open {
                return Err("scripted session closed".into());
            }
            match session.input.try_send(payload.to_vec()) {
                Delivery::Accepted => Ok(()),
                _ => Err("scripted response queue refused datagram".into()),
            }
        })
    }
    fn close<'a>(
        &'a self,
        operation: &'a SessionOperationId,
        session_id: Option<&'a str>,
        admission_attempted: bool,
    ) -> Work<'a, Result<LocalClose, String>> {
        Box::pin(async move {
            self.closes.fetch_add(1, Ordering::SeqCst);
            if self.fail_close.load(Ordering::SeqCst) {
                return Err("scripted local CloseSession failure".into());
            }
            if !admission_attempted {
                return Ok(LocalClose::Accepted { session_id: None });
            }
            let id = session_id
                .map(str::to_owned)
                .unwrap_or_else(|| format!("session-{}", operation.sequence));
            if self.wrong_close_id.load(Ordering::SeqCst) {
                return Ok(LocalClose::Accepted {
                    session_id: Some("wrong-session".into()),
                });
            }
            let session = self.sessions.lock().unwrap().remove(&id);
            if session.is_some_and(|session| *session.status.borrow() == SessionStatus::Rejected) {
                Ok(LocalClose::Rejected { session_id: id })
            } else {
                Ok(LocalClose::Accepted {
                    session_id: Some(id),
                })
            }
        })
    }
    fn joined<'a>(&'a self, _operation: &'a SessionOperationId) -> Work<'a, Result<(), String>> {
        Box::pin(async move {
            self.joined_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_joined.load(Ordering::SeqCst) {
                Err("scripted durable joined witness failure".into())
            } else {
                Ok(())
            }
        })
    }
}

fn open(
    registry: &Registry,
    runner: Arc<FakeRunner>,
    permit: OwnedSemaphorePermit,
) -> PersistentForwardRecord {
    registry
        .open_identified(
            "test.udp".into(),
            Target::Device {
                device_id: "a".repeat(64),
            },
            "b".repeat(32),
            0,
            runner,
            "c".repeat(32),
            permit,
        )
        .unwrap()
}
async fn client() -> UdpSocket {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}
async fn roundtrip(client: &UdpSocket, port: u16, bytes: &[u8]) {
    client
        .send_to(bytes, (Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let mut received = vec![0; super::super::MAX_DATAGRAM + 1];
    let (length, source) = timeout(Duration::from_secs(2), client.recv_from(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.port(), port);
    assert_eq!(&received[..length], bytes);
}

#[tokio::test]
async fn two_local_sources_keep_distinct_sessions_and_zero_length_is_data() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    let permits = Arc::new(Semaphore::new(1));
    let record = open(
        &registry,
        runner.clone(),
        permits.clone().acquire_owned().await.unwrap(),
    );
    let first = client().await;
    let second = client().await;
    roundtrip(&first, record.port, b"first-source").await;
    roundtrip(&second, record.port, b"second-source").await;
    roundtrip(&first, record.port, b"").await;
    roundtrip(&second, record.port, &vec![7; super::super::MAX_DATAGRAM]).await;
    assert_eq!(runner.sequence.load(Ordering::SeqCst), 2);
    assert_eq!(
        registry
            .get("test.udp", &record.id)
            .unwrap()
            .active_connections,
        2
    );
    let saved_inputs: Vec<_> = runner
        .sessions
        .lock()
        .unwrap()
        .values()
        .map(|v| v.input.clone())
        .collect();
    let outcome = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&outcome));
    assert_eq!(outcome.remote_socket_join, UdpRemoteSocketJoin::NotObserved);
    assert_eq!(runner.closes.load(Ordering::SeqCst), 2);
    for input in saved_inputs {
        assert_eq!(
            input.try_send(b"late old response".to_vec()),
            Delivery::Closed
        );
    }
    let rebound = UdpSocket::bind((Ipv4Addr::LOCALHOST, record.port))
        .await
        .unwrap();
    drop(rebound);
    assert_eq!(
        permits.available_permits(),
        0,
        "durable outcome still owns listener slot"
    );
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
    assert_eq!(permits.available_permits(), 1);
}

#[tokio::test]
async fn ingress_byte_permit_survives_dequeue_and_oversize_never_truncates() {
    let budget = Arc::new(Semaphore::new(7));
    let (input, mut received) = Ingress::channel(budget.clone());
    assert_eq!(input.try_send(vec![1; 6]), Delivery::Accepted);
    assert_eq!(input.try_send(vec![2; 2]), Delivery::Dropped);
    let packet = received.recv().await.unwrap();
    assert_eq!(packet.bytes, vec![1; 6]);
    assert_eq!(budget.available_permits(), 1);
    assert_eq!(
        input.try_send(vec![3; 2]),
        Delivery::Dropped,
        "dequeue cannot release in-flight bytes"
    );
    drop(packet);
    assert_eq!(input.try_send(vec![4; 2]), Delivery::Accepted);
    assert_eq!(
        input.try_send(vec![5; super::super::MAX_DATAGRAM + 1]),
        Delivery::Oversized
    );
    assert_eq!(received.recv().await.unwrap().bytes, vec![4; 2]);
    assert!(
        received.try_recv().is_err(),
        "oversized input produced no truncated packet"
    );
    for _ in 0..QUEUE_DATAGRAMS {
        assert_eq!(input.try_send(Vec::new()), Delivery::Accepted);
    }
    assert_eq!(
        input.try_send(Vec::new()),
        Delivery::Dropped,
        "empty datagrams still consume queue slots"
    );
    drop(received);
    assert_eq!(budget.available_permits(), 7);
}

#[tokio::test]
async fn cancelled_close_retains_original_admission_worker_and_sends_no_data_after_stop() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    runner.hold_admission.store(true, Ordering::SeqCst);
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    socket
        .send_to(b"queued-before-stop", (Ipv4Addr::LOCALHOST, record.port))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), runner.opened.notified())
        .await
        .unwrap();
    assert!(
        timeout(
            Duration::from_millis(10),
            registry.close_retained("test.udp", &record.id)
        )
        .await
        .is_err()
    );
    assert!(!registry.is_admitting("test.udp", &record.id));
    assert!(registry.get("test.udp", &record.id).is_some());
    runner.release.notify_one();
    let outcome = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&outcome));
    assert_eq!(runner.sends.load(Ordering::SeqCst), 0);
    assert_eq!(
        runner.sequence.load(Ordering::SeqCst),
        1,
        "retry Close never creates another admission"
    );
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}

#[tokio::test]
async fn failed_local_close_retains_exact_association_until_same_id_retry() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    roundtrip(&client().await, record.port, b"before-close").await;
    runner.fail_close.store(true, Ordering::SeqCst);
    let pending = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(pending.local_listener_joined && pending.local_workers_joined);
    assert!(!pending.local_session_closes_accepted);
    assert_eq!(pending.pending_associations.len(), 1);
    assert_eq!(
        pending.pending_associations[0].session_id.as_deref(),
        Some("session-1")
    );
    assert!(!terminal(&pending));
    assert!(
        registry
            .release_confirmed("test.udp", &record.id, &pending)
            .is_err()
    );
    let rebound = UdpSocket::bind((Ipv4Addr::LOCALHOST, record.port))
        .await
        .unwrap();
    drop(rebound);
    runner.fail_close.store(false, Ordering::SeqCst);
    let finished = registry
        .close_retained("test.udp", &record.id)
        .await
        .unwrap();
    assert!(terminal(&finished));
    assert_eq!(runner.sequence.load(Ordering::SeqCst), 1);
    registry
        .release_confirmed("test.udp", &record.id, &finished)
        .unwrap();
}

#[tokio::test]
async fn close_cannot_resolve_another_app_and_account_target_never_binds() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    let permits = Arc::new(Semaphore::new(1));
    let rejected = registry.open_identified(
        "test.udp".into(),
        Target::Account {
            public_key: "a".repeat(64),
        },
        "b".repeat(32),
        0,
        runner.clone(),
        "c".repeat(32),
        permits.clone().acquire_owned().await.unwrap(),
    );
    assert!(rejected.is_err());
    assert_eq!(permits.available_permits(), 1);
    let record = open(
        &registry,
        runner,
        permits.clone().acquire_owned().await.unwrap(),
    );
    assert!(
        registry
            .close_retained("wrong.app", &record.id)
            .await
            .is_err()
    );
    assert!(registry.is_admitting("test.udp", &record.id));
    registry.stop_app("test.udp");
    let outcome = registry
        .close_retained("test.udp", &record.id)
        .await
        .unwrap();
    assert!(terminal(&outcome));
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}

#[tokio::test]
async fn a_finished_association_reclaims_its_slot_without_reusing_old_reply_input() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    roundtrip(&socket, record.port, b"old association").await;
    let old_input = {
        let sessions = runner.sessions.lock().unwrap();
        let old = sessions.get("session-1").unwrap();
        old.status.send_replace(SessionStatus::Closed);
        old.input.clone()
    };
    timeout(Duration::from_secs(2), async {
        while registry
            .get("test.udp", &record.id)
            .unwrap()
            .active_connections
            != 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        old_input.try_send(b"late old reply".to_vec()),
        Delivery::Closed
    );
    roundtrip(&socket, record.port, b"fresh association same local tuple").await;
    assert_eq!(runner.sequence.load(Ordering::SeqCst), 2);
    assert_eq!(old_input.try_send(b"still old".to_vec()), Delivery::Closed);
    let outcome = registry
        .close_retained("test.udp", &record.id)
        .await
        .unwrap();
    assert!(terminal(&outcome));
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}

#[tokio::test]
async fn incomplete_admissions_consume_the_same_finite_association_budget() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    runner.hold_admission.store(true, Ordering::SeqCst);
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let mut clients = Vec::new();
    for _ in 0..MAX_ASSOCIATIONS {
        let socket = client().await;
        socket
            .send_to(b"pending", (Ipv4Addr::LOCALHOST, record.port))
            .await
            .unwrap();
        timeout(Duration::from_secs(2), runner.opened.notified())
            .await
            .unwrap();
        clients.push(socket);
    }
    let refused = client().await;
    refused
        .send_to(b"must not open another", (Ipv4Addr::LOCALHOST, record.port))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let dropped = registry
                .state
                .lock()
                .unwrap()
                .entries
                .get(&record.id)
                .unwrap()
                .state
                .lock()
                .unwrap()
                .dropped;
            if dropped > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        runner.sequence.load(Ordering::SeqCst),
        MAX_ASSOCIATIONS as u64
    );
    registry.stop_all();
    runner.release.notify_waiters();
    let outcome = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&outcome));
    assert_eq!(runner.sends.load(Ordering::SeqCst), 0);
    assert_eq!(
        runner.closes.load(Ordering::SeqCst),
        MAX_ASSOCIATIONS as u64
    );
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}

#[tokio::test]
async fn idle_expiry_closes_the_original_session_and_allows_a_fresh_association() {
    // The driver uses its real deadline path with a short private test policy.
    // Production Default remains twenty-second admission/sixty-second idle.
    let registry = Registry {
        timing: Timing {
            admission: ADMISSION,
            idle: Duration::from_millis(100),
        },
        ..Registry::default()
    };
    let runner = Arc::new(FakeRunner::default());
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    roundtrip(&socket, record.port, b"first association").await;
    timeout(Duration::from_secs(2), async {
        while registry
            .get("test.udp", &record.id)
            .unwrap()
            .active_connections
            != 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runner.closes.load(Ordering::SeqCst), 1);
    assert!(runner.sessions.lock().unwrap().is_empty());
    assert!(registry.is_admitting("test.udp", &record.id));
    roundtrip(&socket, record.port, b"new association after idle").await;
    assert_eq!(runner.sequence.load(Ordering::SeqCst), 2);
    let outcome = registry
        .close_retained("test.udp", &record.id)
        .await
        .unwrap();
    assert!(terminal(&outcome));
    assert_eq!(runner.closes.load(Ordering::SeqCst), 2);
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}

#[tokio::test]
async fn rejected_admission_is_distinct_from_accepted_session_close() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    runner.reject_admission.store(true, Ordering::SeqCst);
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    socket
        .send_to(b"denied", (Ipv4Addr::LOCALHOST, record.port))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), runner.opened.notified())
        .await
        .unwrap();
    let outcome = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&outcome));
    assert_eq!(outcome.rejected_admissions, 1);
    assert_eq!(runner.sends.load(Ordering::SeqCst), 0);
    assert_eq!(runner.joined_calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.remote_socket_join, UdpRemoteSocketJoin::NotObserved);
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}

#[tokio::test]
async fn failed_join_witness_retains_positive_close_without_repeating_it() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    runner.fail_joined.store(true, Ordering::SeqCst);
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    roundtrip(&socket, record.port, b"joined-debt").await;
    let first = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(first.local_listener_joined && first.local_workers_joined);
    assert!(!first.local_session_closes_accepted);
    assert!(!terminal(&first));
    assert_eq!(first.pending_associations.len(), 1);
    assert_eq!(
        first.pending_associations[0].session_id.as_deref(),
        Some("session-1")
    );
    assert_eq!(runner.closes.load(Ordering::SeqCst), 1);
    assert!(
        registry
            .release_confirmed("test.udp", &record.id, &first)
            .is_err()
    );
    runner.fail_joined.store(false, Ordering::SeqCst);
    let second = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&second));
    assert_eq!(
        runner.closes.load(Ordering::SeqCst),
        1,
        "positive close is retained across join-witness retry"
    );
    registry
        .release_confirmed("test.udp", &record.id, &second)
        .unwrap();
}

#[tokio::test]
async fn wrong_session_close_identity_stays_pending_and_is_not_retired() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    runner.wrong_close_id.store(true, Ordering::SeqCst);
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    roundtrip(&socket, record.port, b"exact-identity").await;
    let first = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!first.local_session_closes_accepted);
    assert!(!terminal(&first));
    assert_eq!(
        first.pending_associations[0].session_id.as_deref(),
        Some("session-1")
    );
    assert_eq!(runner.joined_calls.load(Ordering::SeqCst), 0);
    assert_eq!(first.rejected_admissions, 0);
    runner.wrong_close_id.store(false, Ordering::SeqCst);
    let second = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&second));
    assert_eq!(runner.sequence.load(Ordering::SeqCst), 1);
    registry
        .release_confirmed("test.udp", &record.id, &second)
        .unwrap();
}

#[tokio::test]
async fn continuously_ready_ingress_does_not_starve_pending_outbound_datagrams() {
    let budget = Arc::new(Semaphore::new(128));
    let (remote, mut incoming) = Ingress::channel(budget.clone());
    let (local, mut outgoing) = Ingress::channel(budget.clone());
    let mut prefer_outgoing = false;
    for _ in 0..QUEUE_DATAGRAMS {
        assert_eq!(remote.try_send(vec![9]), Delivery::Accepted);
    }
    for request in 0..16u8 {
        assert_eq!(local.try_send(vec![request]), Delivery::Accepted);
        let mut delivered = false;
        for _ in 0..2 {
            let (from_remote, packet) = timeout(
                Duration::from_secs(1),
                next_data(&mut incoming, &mut outgoing, prefer_outgoing),
            )
            .await
            .unwrap();
            let packet = packet.unwrap();
            prefer_outgoing = from_remote;
            if from_remote {
                assert_eq!(packet.bytes, vec![9]);
                // Keep inbound ready, rather than relying on a scheduler gap.
                assert_eq!(remote.try_send(vec![9]), Delivery::Accepted);
            } else {
                assert_eq!(packet.bytes, vec![request]);
                delivered = true;
                break;
            }
        }
        assert!(
            delivered,
            "pending client datagram starved behind continuous replies"
        );
    }
    drop(incoming);
    drop(outgoing);
    assert_eq!(budget.available_permits(), 128);
}

#[tokio::test]
async fn revoked_original_runner_blocks_queued_reply_and_new_admission() {
    let registry = Registry::default();
    let runner = Arc::new(FakeRunner::default());
    let record = open(
        &registry,
        runner.clone(),
        Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap(),
    );
    let socket = client().await;
    roundtrip(&socket, record.port, b"authorized").await;
    let input = runner
        .sessions
        .lock()
        .unwrap()
        .get("session-1")
        .unwrap()
        .input
        .clone();
    runner.revoked.store(true, Ordering::SeqCst);
    assert!(!registry.is_admitting("test.udp", &record.id));
    // The payload was already authenticated, but its retained permission owner
    // has been revoked before the worker can deliver it to the local client.
    assert_eq!(
        input.try_send(b"must-not-deliver".to_vec()),
        Delivery::Accepted
    );
    let second = client().await;
    second
        .send_to(b"must-not-admit", (Ipv4Addr::LOCALHOST, record.port))
        .await
        .unwrap();
    let mut bytes = [0; 64];
    assert!(
        timeout(Duration::from_millis(50), socket.recv_from(&mut bytes))
            .await
            .is_err()
    );
    let outcome = timeout(
        Duration::from_secs(2),
        registry.close_retained("test.udp", &record.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(terminal(&outcome));
    assert_eq!(runner.sequence.load(Ordering::SeqCst), 1);
    assert_eq!(runner.sends.load(Ordering::SeqCst), 1);
    assert_eq!(input.try_send(b"late".to_vec()), Delivery::Closed);
    registry
        .release_confirmed("test.udp", &record.id, &outcome)
        .unwrap();
}
