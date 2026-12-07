//! Owner lifecycle tests with an injected runner: no SDK connection, host, or route.
//! The runner models cleanup progress and retains the same profile-lock Arc as Actor.
//! These tests qualify Engine/Owner ownership only, not a VPN backend or OS cleanup.
use super::*;
use std::{future::Future, sync::atomic::AtomicU64};
use tokio::sync::Notify;

const CLEANUP_ERROR: &str = "owned fixture cleanup is waiting for its original worker";
const TEST_DEADLINE: Duration = Duration::from_secs(10);

struct TempProfile(PathBuf);
impl TempProfile {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "centeral-vpn-owner-test-{}-{nonce}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("create exclusively owned test directory");
        Self(std::fs::canonicalize(path).unwrap())
    }
}
impl Drop for TempProfile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct RunnerFixture {
    release: Arc<Notify>,
    pending: Arc<Notify>,
    returned: Arc<AtomicBool>,
    requests: mpsc::Receiver<Request>,
    lock_path: PathBuf,
}
impl Drop for RunnerFixture {
    fn drop(&mut self) {
        // Assertions must not strand the injected runner waiting for test input.
        // Owner::drop sends stop; this permit allows its normal return thereafter.
        self.release.notify_one();
    }
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(TEST_DEADLINE, future)
        .await
        .expect("owned test operation exceeded its deadline")
}

fn injected_engine(profile: &TempProfile) -> (Engine, RunnerFixture) {
    let (root, lock) = prepare_profile(&profile.0, &"a".repeat(64)).unwrap();
    let lock = Arc::new(lock);
    let runner_lock = lock.clone();
    let controls = Arc::new(StdMutex::new(Controls::default()));
    let closing = Arc::new(AtomicBool::new(false));
    let (stop, mut stopped) = watch::channel(false);
    let (commands, requests) = mpsc::channel(8);
    let (published, snapshot) = watch::channel(Snapshot::default());
    let release = Arc::new(Notify::new());
    let pending = Arc::new(Notify::new());
    let returned = Arc::new(AtomicBool::new(false));
    let runner_release = release.clone();
    let runner_pending = pending.clone();
    let runner_returned = returned.clone();
    let join = tokio::spawn(async move {
        // Actor owns this same Arc until run returns. No Owner Arc is captured.
        let _profile_lock = runner_lock;
        while !*stopped.borrow_and_update() {
            stopped
                .changed()
                .await
                .map_err(|_| "stop owner vanished before cleanup".to_owned())?;
        }
        published.send_replace(Snapshot {
            client: ClientPhase::CleanupPending,
            cleanup_pending: true,
            cleanup_retryable: true,
            error: Some(CLEANUP_ERROR.into()),
            ..Snapshot::default()
        });
        runner_pending.notify_one();
        runner_release.notified().await;
        published.send_replace(Snapshot::default());
        runner_returned.store(true, Ordering::SeqCst);
        Ok(())
    });
    let engine = Engine(Arc::new(Owner {
        _profile_lock: lock,
        commands,
        closing,
        disconnect: Arc::new(AtomicBool::new(false)),
        host_stop: Arc::new(AtomicBool::new(false)),
        retry: Arc::new(AtomicBool::new(false)),
        stop,
        controls,
        snapshot,
        join: Mutex::new(Some(join)),
        joined: Mutex::new(None),
    }));
    (
        engine,
        RunnerFixture {
            release,
            pending,
            returned,
            requests,
            lock_path: root.join("owner.lock"),
        },
    )
}

fn lock_probe(path: &Path) -> File {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}
fn assert_lock_held(path: &Path) {
    let probe = lock_probe(path);
    assert!(
        matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "profile must remain exclusively owned"
    );
}
fn assert_lock_released(path: &Path) {
    let probe = lock_probe(path);
    probe
        .try_lock()
        .expect("ordinary closure and final owner drop must release the lock");
    drop(probe);
}

async fn resume_and_join(engine: &Engine, fixture: &RunnerFixture) {
    let mut state = engine.subscribe();
    fixture.release.notify_one();
    bounded(async {
        loop {
            let pending = state.borrow().cleanup_pending;
            if !pending {
                break;
            }
            if state.changed().await.is_err() {
                break;
            }
        }
        engine.shutdown().await
    })
    .await
    .expect("the original runner must close normally after release");
    assert!(fixture.returned.load(Ordering::SeqCst));
    assert!(engine.0.join.lock().await.is_none());
    assert_eq!(*engine.0.joined.lock().await, Some(Ok(())));
}

#[tokio::test]
async fn cleanup_pending_preserves_original_join_and_lock_until_retry_really_joins() {
    let profile = TempProfile::new();
    let (engine, fixture) = injected_engine(&profile);
    let original_task = engine.0.join.lock().await.as_ref().unwrap().id();
    let first = bounded(engine.shutdown()).await;
    assert_eq!(first, Err(CLEANUP_ERROR.into()));
    assert_eq!(engine.snapshot().client, ClientPhase::CleanupPending);
    assert!(engine.snapshot().cleanup_pending);
    assert!(engine.0.closing.load(Ordering::SeqCst));
    assert!(!fixture.returned.load(Ordering::SeqCst));
    {
        let retained = engine.0.join.lock().await;
        let handle = retained
            .as_ref()
            .expect("cleanup error must retain the original join");
        assert_eq!(handle.id(), original_task);
        assert!(!handle.is_finished());
    }
    assert!(engine.0.joined.lock().await.is_none());
    assert_lock_held(&fixture.lock_path);

    resume_and_join(&engine, &fixture).await;
    assert!(!engine.snapshot().cleanup_pending);
    assert_eq!(
        bounded(engine.shutdown()).await,
        Ok(()),
        "later callers observe the actual saved join result"
    );
    assert_lock_held(&fixture.lock_path);
    drop(engine);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn engine_clone_retains_profile_after_join_until_final_clone_drops() {
    let profile = TempProfile::new();
    let (engine, fixture) = injected_engine(&profile);
    let clone = engine.clone();
    assert_eq!(bounded(engine.shutdown()).await, Err(CLEANUP_ERROR.into()));
    resume_and_join(&clone, &fixture).await;
    drop(engine);
    assert_lock_held(&fixture.lock_path);
    assert_eq!(bounded(clone.shutdown()).await, Ok(()));
    drop(clone);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn request_stop_rejects_start_and_connect_before_either_enters_command_queue() {
    let profile = TempProfile::new();
    let (engine, mut fixture) = injected_engine(&profile);
    engine.request_stop();
    assert!(*engine.0.stop.borrow());
    assert!(engine.0.closing.load(Ordering::SeqCst));
    let exit = ExitIdentity {
        name: "Owned synthetic exit".into(),
        account_id: "b".repeat(64),
        device_id: "c".repeat(64),
    };
    for command in [
        Command::StartHosting { enable_ipv6: false },
        Command::Connect {
            exit,
            require_ipv6: false,
            system_dns: None,
            access: Access::InternetOnly,
            expires_at_unix_seconds: u64::MAX,
        },
    ] {
        let error = bounded(engine.command(command)).await.unwrap_err();
        assert!(error.contains("controls are closing"));
        assert!(
            matches!(
                fixture.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "stopped controls must not queue a later side effect"
        );
    }
    bounded(fixture.pending.notified()).await;
    assert_lock_held(&fixture.lock_path);
    resume_and_join(&engine, &fixture).await;
    drop(engine);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn last_engine_drop_signals_stop_but_runner_keeps_lock_until_normal_return() {
    let profile = TempProfile::new();
    let (engine, fixture) = injected_engine(&profile);
    let mut stopped = engine.0.stop.subscribe();
    // Retain this exact runner's join outside Owner solely to observe final-drop cleanup.
    // No replacement task or abort is used to make the lock appear released.
    let original_join = engine.0.join.lock().await.take().unwrap();
    let original_task = original_join.id();
    drop(engine);
    assert!(
        *stopped.borrow_and_update(),
        "Owner::drop must signal its existing runner"
    );
    bounded(fixture.pending.notified()).await;
    assert_eq!(original_join.id(), original_task);
    assert!(!original_join.is_finished());
    assert!(!fixture.returned.load(Ordering::SeqCst));
    assert_lock_held(&fixture.lock_path);
    fixture.release.notify_one();
    bounded(original_join)
        .await
        .expect("runner must not be aborted or panic")
        .expect("normal runner closure");
    assert!(fixture.returned.load(Ordering::SeqCst));
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn cleanup_signals_bypass_a_full_command_queue_without_replacing_requests() {
    let profile = TempProfile::new();
    let (engine, mut fixture) = injected_engine(&profile);
    let mut replies = Vec::new();
    for _ in 0..8 {
        let (reply, response) = oneshot::channel();
        engine
            .0
            .commands
            .try_send(Request {
                command: Command::Refresh,
                reply,
            })
            .unwrap_or_else(|_| panic!("fixture command queue unexpectedly full"));
        replies.push(response);
    }
    assert_eq!(engine.0.commands.capacity(), 0);
    for command in [
        Command::Disconnect,
        Command::StopHosting,
        Command::RetryCleanup,
    ] {
        assert_eq!(bounded(engine.command(command)).await, Ok(()));
    }
    assert!(engine.0.disconnect.load(Ordering::SeqCst));
    assert!(engine.0.host_stop.load(Ordering::SeqCst));
    assert!(engine.0.retry.load(Ordering::SeqCst));
    assert!(!engine.0.closing.load(Ordering::SeqCst));
    assert!(
        !*engine.0.stop.borrow(),
        "scoped cleanup is not a new start or global shutdown"
    );
    assert_eq!(engine.0.commands.capacity(), 0);
    for _ in 0..8 {
        let request = fixture
            .requests
            .try_recv()
            .expect("original queued request retained");
        assert!(matches!(request.command, Command::Refresh));
        request
            .reply
            .send(Ok(()))
            .expect("original reply channel retained");
    }
    assert!(matches!(
        fixture.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    for reply in replies {
        assert_eq!(bounded(reply).await.unwrap(), Ok(()));
    }
    assert_eq!(bounded(engine.shutdown()).await, Err(CLEANUP_ERROR.into()));
    resume_and_join(&engine, &fixture).await;
    drop(engine);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn disconnect_after_connect_future_creation_cancels_before_queueing() {
    let profile = TempProfile::new();
    let (engine, mut fixture) = injected_engine(&profile);
    engine.request_disconnect();
    let work = engine.command(Command::Connect {
        exit: ExitIdentity {
            name: "Owned synthetic exit".into(),
            account_id: "b".repeat(64),
            device_id: "c".repeat(64),
        },
        require_ipv6: true,
        system_dns: None,
        access: Access::InternetOnly,
        expires_at_unix_seconds: u64::MAX,
    });
    assert!(
        !engine.0.disconnect.load(Ordering::SeqCst),
        "new intent reset occurs at future construction"
    );
    engine.request_disconnect();
    let error = bounded(work).await.unwrap_err();
    assert!(error.contains("cancelled before it started"));
    assert!(
        engine.0.disconnect.load(Ordering::SeqCst),
        "polling must not erase a later stop"
    );
    assert!(matches!(
        fixture.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(bounded(engine.shutdown()).await, Err(CLEANUP_ERROR.into()));
    resume_and_join(&engine, &fixture).await;
    drop(engine);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn host_routing_choice_reaches_owned_actor() {
    let profile = TempProfile::new();
    let (engine, mut fixture) = injected_engine(&profile);
    for (enable_ipv6, result) in [
        (false, Ok(())),
        (true, Err("Owned start failure".to_owned())),
        (true, Ok(())),
    ] {
        let work = tokio::spawn(engine.command(Command::StartHosting { enable_ipv6 }));
        let request = bounded(fixture.requests.recv()).await.unwrap();
        assert!(
            matches!(request.command, Command::StartHosting { enable_ipv6: actual } if actual == enable_ipv6)
        );
        request.reply.send(result.clone()).unwrap();
        assert_eq!(bounded(work).await.unwrap(), result);
    }
    assert_eq!(bounded(engine.shutdown()).await, Err(CLEANUP_ERROR.into()));
    resume_and_join(&engine, &fixture).await;
    drop(engine);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn stop_host_after_start_future_creation_cancels_before_queueing() {
    let profile = TempProfile::new();
    let (engine, mut fixture) = injected_engine(&profile);
    engine.request_stop_host();
    let work = engine.command(Command::StartHosting { enable_ipv6: true });
    assert!(
        !engine.0.host_stop.load(Ordering::SeqCst),
        "new intent reset occurs at future construction"
    );
    engine.request_stop_host();
    let error = bounded(work).await.unwrap_err();
    assert!(error.contains("cancelled before it started"));
    assert!(
        engine.0.host_stop.load(Ordering::SeqCst),
        "polling must not erase a later stop"
    );
    assert!(matches!(
        fixture.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(bounded(engine.shutdown()).await, Err(CLEANUP_ERROR.into()));
    resume_and_join(&engine, &fixture).await;
    drop(engine);
    assert_lock_released(&fixture.lock_path);
}

#[tokio::test]
async fn empty_journal_does_not_close_a_cached_unconfirmed_recovery_operation() {
    let profile = TempProfile::new();
    let account = "a".repeat(64);
    let (root, lock) = prepare_profile(&profile.0, &account).unwrap();
    let lock_path = root.join("owner.lock");
    let journal = Arc::new(OwnedAdmissionJournal::open(&root.join("client")).unwrap());
    let cached = centeral_sdk::protocol::SessionOperationId {
        namespace: "1".repeat(32),
        sequence: 7,
    };
    let mut actor = Actor {
        _profile_lock: Arc::new(lock),
        context: Context {
            account_id: account,
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 0,
                token: "unused-owned-no-network-fixture".into(),
            },
            config_dir: profile.0.clone(),
        },
        root,
        client: None,
        device: None,
        journal: Some(journal.clone()),
        journal_error: None,
        client_flow: None,
        host: None,
        host_state: None,
        host_join: None,
        host_join_error: None,
        host_recovery: None,
        host_recovery_debts: Vec::new(),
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
        recovery_operation: Some(cached.clone()),
        recovery_retry_due: false,
        recovery_evidence: None,
        state: Snapshot::default(),
        controls: Arc::new(StdMutex::new(Controls::default())),
        closing: Arc::new(AtomicBool::new(false)),
        disconnect: Arc::new(AtomicBool::new(false)),
        host_stop: Arc::new(AtomicBool::new(false)),
        retry: Arc::new(AtomicBool::new(false)),
    };
    assert!(journal.pending().await.unwrap().is_none());
    assert!(!bounded(actor.locally_closed()).await.unwrap());
    assert_eq!(actor.recovery_operation, Some(cached));
    assert!(
        actor
            .state
            .error
            .as_deref()
            .unwrap()
            .contains("shutdown still needs confirmation")
    );
    assert!(actor.recovery_evidence.is_none());
    assert!(
        actor.client.is_none(),
        "local closure check must not establish a Provider connection"
    );
    assert_lock_held(&lock_path);

    // Separate initial-state control: this same untouched journal has no cached debt.
    // Clearing the fixture field is not a production recovery or closure action.
    actor.recovery_operation = None;
    assert!(bounded(actor.locally_closed()).await.unwrap());
    assert!(journal.pending().await.unwrap().is_none());
    assert!(actor.client.is_none());
    drop(actor);
    drop(journal);
    assert_lock_released(&lock_path);
}

#[test]
fn host_status_is_advisory_exact_device_and_expires_even_without_actor_progress() {
    use centeral_sdk::vpn::{HostAvailability as A, HostAvailabilityObservation};
    let start = std::time::Instant::now();
    let exit = ExitIdentity {
        name: "Gateway".into(),
        account_id: "a".repeat(64),
        device_id: "b".repeat(64),
    };
    let mut snapshot = Snapshot {
        exits: vec![exit.clone()],
        can_connect: true,
        ..Snapshot::default()
    };
    assert_eq!(
        snapshot.availability(&exit, start),
        A::Unknown,
        "connected legacy/unobserved peers are unknown"
    );
    snapshot.host_availability = Some((
        exit.clone(),
        HostAvailabilityObservation {
            generation: 7,
            availability: A::Accepting,
            valid_for_millis: 2_000,
            system_dns: None,
        },
        start + Duration::from_secs(2),
    ));
    assert_eq!(
        snapshot.availability(&exit, start + Duration::from_millis(1_999)),
        A::Accepting
    );
    assert_eq!(
        snapshot.availability(&exit, start + Duration::from_secs(2)),
        A::Unknown
    );
    let other = ExitIdentity {
        device_id: "c".repeat(64),
        ..exit.clone()
    };
    assert_eq!(snapshot.availability(&other, start), A::Unknown);
    snapshot.host_availability.as_mut().unwrap().1.availability = A::NotAccepting;
    assert!(
        snapshot.can_connect,
        "status is not a session admission gate"
    );
}

fn discovery_fixture() -> (Vec<DiscoveryTarget>, AvailabilityWave) {
    let targets = (1..=6)
        .map(|generation| DiscoveryTarget {
            exit: ExitIdentity {
                name: format!("Device {generation}"),
                account_id: "own".into(),
                device_id: format!("device-{generation}"),
            },
            generation,
        })
        .collect();
    (
        targets,
        AvailabilityWave {
            id: 1,
            start: 0,
            total: 6,
            rows: Vec::new(),
        },
    )
}

#[tokio::test]
async fn own_discovery_rechecks_unknown_and_continues_through_the_original_scope() {
    let (targets, mut wave) = discovery_fixture();
    let cancel = AtomicBool::new(false);
    let mut reads = Vec::new();
    discover_wave(&mut wave, &targets, &cancel, |target| {
        let generation = target.generation;
        let previously_read = reads.contains(&generation);
        reads.push(generation);
        let (generation, availability) = match (generation, previously_read) {
            (1, _) => (1, HostAvailability::NotAccepting),
            (2, true) => (2, HostAvailability::Accepting),
            (3, _) => (99, HostAvailability::Accepting),
            (4, _) => (4, HostAvailability::Accepting),
            _ => (generation, HostAvailability::Unknown),
        };
        std::future::ready(Some(HostAvailabilityObservation {
            generation,
            availability,
            valid_for_millis: 2_000,
            system_dns: None,
        }))
    })
    .await;
    assert_eq!(reads, [1, 2, 3, 4, 2, 3]);
    assert_eq!(wave.checked(), 4);
    assert_eq!(wave.next(), 4);
    let now = std::time::Instant::now();
    assert_eq!(
        wave.known(&targets[0].exit, now),
        Some(HostAvailability::NotAccepting)
    );
    assert_eq!(
        wave.known(&targets[2].exit, now),
        None,
        "a replaced generation is unknown"
    );
    assert_eq!(wave.first_accepting(now), Some(&targets[1].exit));
    assert_eq!(wave.first_accepting(now + Duration::from_secs(2)), None);
    let mut next = AvailabilityWave {
        id: 2,
        start: wave.next(),
        total: wave.total,
        rows: Vec::new(),
    };
    let mut reads = Vec::new();
    discover_wave(&mut next, &targets, &cancel, |target| {
        reads.push(target.generation);
        std::future::ready(Some(HostAvailabilityObservation {
            generation: target.generation,
            availability: HostAvailability::NotAccepting,
            valid_for_millis: 2_000,
            system_dns: None,
        }))
    })
    .await;
    assert_eq!(reads, [5, 6]);
    assert_eq!(next.checked(), 2);
    assert_eq!(next.next(), 0);
}

#[tokio::test]
async fn hidden_discovery_drains_the_admitted_read_and_drops_its_result() {
    let (targets, mut wave) = discovery_fixture();
    let cancel = AtomicBool::new(false);
    let mut reads = Vec::new();
    discover_wave(&mut wave, &targets, &cancel, |target| {
        reads.push(target.generation);
        let cancel = &cancel;
        async move {
            tokio::task::yield_now().await;
            cancel.store(true, Ordering::SeqCst);
            Some(HostAvailabilityObservation {
                generation: target.generation,
                availability: HostAvailability::Accepting,
                valid_for_millis: 2_000,
                system_dns: None,
            })
        }
    })
    .await;
    assert_eq!(reads, [1]);
    assert_eq!(wave.checked(), 0);
    assert_eq!(wave.first_accepting(std::time::Instant::now()), None);
}

#[test]
fn own_discovery_scope_changes_on_connected_generation_replacement() {
    use centeral_sdk::protocol::ConnectionRoute;
    let linked = |id: &str, current, revoked| DeviceRecord {
        id: id.to_owned(),
        name: id.to_owned(),
        platform: "fixture".into(),
        added_at: 0,
        last_seen_at: 0,
        current,
        revoked,
    };
    let metric = |account: &str, device: &str, generation| ConnectionMetricRecord {
        account_public_key: account.into(),
        device_id: device.into(),
        generation,
        route: ConnectionRoute::Unknown,
        remote_endpoint: None,
        selected_local_candidate: None,
        transport_socket: None,
        sent_frame_bytes: 0,
        received_frame_bytes: 0,
        sent_frames: 0,
        received_frames: 0,
        connected_elapsed_ms: 0,
    };
    let devices = [
        linked("local", true, false),
        linked("remote", false, false),
        linked("revoked", false, true),
        linked("ambiguous", false, false),
    ];
    let mut metrics = [
        metric("own", "local", 1),
        metric("own", "remote", 7),
        metric("own", "revoked", 3),
        metric("own", "ambiguous", 5),
        metric("own", "ambiguous", 6),
        metric("other", "person", 4),
    ];
    let exits = metrics
        .iter()
        .map(|route| ExitIdentity {
            name: route.device_id.clone(),
            device_id: route.device_id.clone(),
            account_id: route.account_public_key.clone(),
        })
        .collect::<Vec<_>>();
    let previous = own_discovery_targets(&exits, &metrics, &devices, "own", "local");
    assert_eq!(previous.len(), 1);
    assert_eq!(previous[0].exit.device_id, "remote");
    assert_eq!(previous[0].generation, 7);
    metrics[1].generation = 8;
    let replacement = own_discovery_targets(&exits, &metrics, &devices, "own", "local");
    assert_eq!(previous[0].exit, replacement[0].exit);
    assert_eq!(replacement[0].generation, 8);
    assert_ne!(
        previous, replacement,
        "replacement invalidates the original scope even with the same label and ID"
    );
    assert!(own_discovery_targets(&exits, &metrics, &devices, "own", "prior-local").is_empty());
}
