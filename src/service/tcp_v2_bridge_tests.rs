//! Private child module of tcp_v2_bridge; persistence/state regressions only.
//! No test here claims authenticated transport admission or cross-device success.
use super::*;
use centeral_sdk::protocol::AppRegistration;
use std::future::Future;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const APP: &str = "owned.tcp.persistence";
const SESSION: &str = "owned-persistent-socket";
const FORWARD: &str = "owned-persistent-child";

#[test]
fn persistent_route_projection_preserves_generation_and_aba_uncertainty() {
    let binding = Binding {
        peer: [7; 32],
        generation: 19,
    };
    let observed = |revision| crate::net::ConnectionObservation {
        peer: binding.peer,
        generation: binding.generation,
        route: crate::net::NetworkRoute::Direct,
        route_revision: revision,
        remote_addr: Some("192.0.2.7:4200".parse().unwrap()),
        selected_local_candidate: None,
        transport_socket: None,
        sent_frame_bytes: 0,
        received_frame_bytes: 0,
        sent_frames: 0,
        received_frames: 0,
        connected_elapsed_ms: 1,
    };
    // Synthetic projection inputs model a committed A->B->A revision change;
    // this is not a physical route migration or throughput test.
    let mut first = observed(Some(9));
    first.transport_socket = Some(crate::net::TestTransportSocketObservation {
        local_addr: "192.0.2.3:5100".parse().unwrap(),
        remote_addr: first.remote_addr.unwrap(),
        revision: 9,
    });
    let start = project_persistent_tcp_route(binding, Some(19), Some(first), Some(19), 100);
    let socket = start.transport_socket.as_ref().unwrap();
    assert_eq!(socket.local_endpoint, "192.0.2.3:5100");
    assert_eq!(socket.remote_endpoint, "192.0.2.7:4200");
    assert_eq!(socket.route_revision, 9);
    let end =
        project_persistent_tcp_route(binding, Some(19), Some(observed(Some(11))), Some(19), 90);
    assert_eq!(start.remote_endpoint, end.remote_endpoint);
    assert_ne!(start.route_revision, end.route_revision);
    assert_eq!(end.captured_at_ms, 90); // Wall clock may move backwards.
    for (before, after) in [(Some(20), Some(20)), (Some(19), Some(20))] {
        let replaced =
            project_persistent_tcp_route(binding, before, Some(observed(Some(9))), after, 101);
        assert_eq!(
            replaced.availability,
            PersistentTcpRouteAvailability::Replaced
        );
        assert_eq!(replaced.route, ConnectionRoute::Unknown);
        assert!(replaced.remote_endpoint.is_none() && replaced.route_revision.is_none());
    }
    let mut replacement = observed(Some(9));
    replacement.generation = 20;
    let unavailable =
        project_persistent_tcp_route(binding, Some(19), Some(replacement), Some(19), 101);
    assert_eq!(
        unavailable.availability,
        PersistentTcpRouteAvailability::Unavailable
    );
    let mut unknown = observed(None);
    unknown.route = crate::net::NetworkRoute::Unknown;
    unknown.remote_addr = None;
    let unknown = project_persistent_tcp_route(binding, Some(19), Some(unknown), Some(19), 102);
    assert_eq!(
        unknown.availability,
        PersistentTcpRouteAvailability::Unknown
    );
    assert_eq!(unknown.route_revision, None);
    let missing_revision =
        project_persistent_tcp_route(binding, Some(19), Some(observed(None)), Some(19), 103);
    assert_eq!(
        missing_revision.availability,
        PersistentTcpRouteAvailability::Observed
    );
    assert_eq!(missing_revision.route_revision, None);
    let absent = project_persistent_tcp_route(binding, None, None, None, 104);
    assert_eq!(
        absent.availability,
        PersistentTcpRouteAvailability::Unavailable
    );
}

struct Fixture {
    temporary: tempfile::TempDir,
    service: CenteralService,
    peer: [u8; 32],
    account: String,
}

impl Fixture {
    async fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temporary.path().to_path_buf()).unwrap();
        assert!(service.network.is_none());
        assert!(matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned TCP persistence fixture".into(),
                        protocols: vec![PROTOCOL.into()],
                    })
                )
                .await,
            Response::App(_)
        ));
        let peer = [0x42; 32];
        let account = "ab".repeat(32);
        {
            let mut state = service.state.lock().await;
            upsert_person(&mut state.people, &account, ConnectionStatus::Connected);
            service.persist(&state).unwrap();
        }
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, account.clone());
        Self {
            temporary,
            service,
            peer,
            account,
        }
    }

    fn record(&self) -> Stored {
        Stored {
            session: SessionRecord {
                id: SESSION.into(),
                owner_app: APP.into(),
                target: Target::Account {
                    public_key: self.account.clone(),
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata: BTreeMap::from([("tunnel_id".into(), "owned-tunnel".into())]),
                created_at: 1,
            },
            generation: "owned-socket-generation".into(),
            forward_id: Some(FORWARD.into()),
            account: self.account.clone(),
            device: hex::encode(self.peer),
            initiated_here: true,
            remote_may_own_socket: false,
            peer_received_local_join: false,
            listener_released: false,
            local: None,
            remote: None,
        }
    }

    fn binding(&self) -> Binding {
        Binding {
            peer: self.peer,
            generation: 7,
        }
    }

    async fn seed(&self, record: Stored, runtime_owner: bool) -> Arc<Owner> {
        assert!(valid_stored_records(&BTreeMap::from([(
            SESSION.into(),
            record.clone()
        )])));
        {
            let mut state = self.service.state.lock().await;
            state.tcp_v2_sessions.insert(SESSION.into(), record.clone());
            self.service.persist(&state).unwrap();
        }
        let (owner, _incoming) = Owner::new(record, self.binding(), None);
        if runtime_owner {
            self.service.tcp_v2.insert(owner.clone()).unwrap();
        }
        owner
    }

    fn disk(&self) -> ServiceState {
        load_state(self.temporary.path(), self.service.state_key.as_ref()).unwrap()
    }

    fn restore_bridge(&mut self) {
        // Exercise the production registry loader and Bridge::new without
        // claiming to restart a whole Provider or start a network fixture.
        let state = self.disk();
        self.service.tcp_v2 = Arc::new(Bridge::new(&state.tcp_v2_sessions));
        self.service.state = Arc::new(Mutex::new(state));
    }

    async fn shutdown(self) {
        assert!(self.service.tcp_v2.tasks.is_finished());
        self.service.backends.shutdown().await.unwrap();
    }
}

async fn bounded<F: Future>(work: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(15), work)
        .await
        .expect("owned TCP persistence scenario timed out")
}

/// Same isolated filesystem failure pattern as controlled publication tests.
struct PersistenceBlock {
    source: PathBuf,
    backup: PathBuf,
    restored: bool,
}
impl PersistenceBlock {
    fn new(base: &Path) -> Self {
        let source = base.join("service");
        let backup = base.join("service.tcp-v2-test-backup");
        std::fs::rename(&source, &backup).unwrap();
        if let Err(error) = std::fs::write(&source, b"not a directory") {
            std::fs::rename(&backup, &source).unwrap();
            panic!("could not obstruct isolated registry persistence: {error}");
        }
        Self {
            source,
            backup,
            restored: false,
        }
    }
    fn restore(&mut self) {
        if !self.restored {
            std::fs::remove_file(&self.source).unwrap();
            std::fs::rename(&self.backup, &self.source).unwrap();
            self.restored = true;
        }
    }
}
impl Drop for PersistenceBlock {
    fn drop(&mut self) {
        self.restore();
    }
}

async fn actual_local_join() -> SocketJoin {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (connected, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
    let mut client = connected.unwrap();
    let socket = accepted.unwrap().0;
    drop(listener);
    let (input, incoming) = mpsc::channel(super::super::tcp_v2::WIRE_QUEUE_CAPACITY);
    let (outgoing, _observed) = mpsc::channel(super::super::tcp_v2::WIRE_QUEUE_CAPACITY);
    let (_stop, stopped) = watch::channel(false);
    drop(input);
    let joined = super::super::tcp_v2::run(socket, incoming, outgoing, stopped).await;
    assert!(joined.local_joined);
    assert!(
        joined.io_error.is_some(),
        "route failure remains a transfer failure"
    );
    assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
    joined
}

#[tokio::test]
async fn tcp_v2_failed_local_settlement_retries_actual_closed_socket_proof() {
    bounded(async {
        let fixture = Fixture::new().await;
        let owner = fixture.seed(fixture.record(), true).await;
        let joined = actual_local_join().await;
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        fixture.service.tcp_v2_finish(&owner, joined.clone()).await;
        assert_eq!(*owner.local.borrow(), Some(joined.clone()));
        assert!(!owner.local_persisted.load(Ordering::Acquire));
        assert!(!owner.confirmed());
        assert!(
            fixture.service.state.lock().await.tcp_v2_sessions[SESSION]
                .local
                .is_none()
        );
        assert!(
            fixture
                .service
                .tcp_v2_release_listener_proof(&owner)
                .await
                .is_err()
        );
        blocked.restore();
        assert!(fixture.disk().tcp_v2_sessions[SESSION].local.is_none());
        fixture.service.tcp_v2_abort_and_wait(&owner).await.unwrap();
        assert!(owner.confirmed());
        assert!(owner.local_persisted.load(Ordering::Acquire));
        let restored = fixture.disk();
        assert_eq!(restored.tcp_v2_sessions[SESSION].local, Some(joined));
        assert!(!restored.tcp_v2_sessions[SESSION].remote_may_own_socket);
        assert!(restored.tcp_v2_sessions[SESSION].remote.is_none());
        fixture
            .service
            .settle_persistent_tcp_stream(APP, FORWARD)
            .await
            .unwrap();
        assert!(fixture.disk().tcp_v2_sessions[SESSION].listener_released);
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_failed_attempt_write_does_not_turn_never_contacted_into_remote_debt() {
    bounded(async {
        let fixture = Fixture::new().await;
        let owner = fixture.seed(fixture.record(), true).await;
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        assert!(fixture.service.tcp_v2_mark_attempted(&owner).await.is_err());
        assert!(!owner.request_attempted.load(Ordering::Acquire));
        assert!(!fixture.service.state.lock().await.tcp_v2_sessions[SESSION].remote_may_own_socket);
        blocked.restore();
        assert!(!fixture.disk().tcp_v2_sessions[SESSION].remote_may_own_socket);
        fixture.service.tcp_v2_mark_attempted(&owner).await.unwrap();
        assert!(owner.request_attempted.load(Ordering::Acquire));
        assert!(fixture.disk().tcp_v2_sessions[SESSION].remote_may_own_socket);
        assert!(
            fixture.service.network.is_none(),
            "test did not contact a peer"
        );
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_restored_local_proof_accepts_only_exact_peer_settlement() {
    bounded(async {
        let mut fixture = Fixture::new().await;
        let mut record = fixture.record();
        record.remote_may_own_socket = true;
        record.local = Some(actual_local_join().await);
        let generation = record.generation.clone();
        fixture.seed(record, false).await;
        fixture.restore_bridge();
        assert!(fixture.service.tcp_v2.owner(SESSION).is_none());
        assert!(
            fixture
                .service
                .tcp_v2
                .restored_pending
                .lock()
                .unwrap()
                .contains(SESSION)
        );
        let peer_report = closed(false, None);
        let before = serde_json::to_value(&fixture.disk().tcp_v2_sessions).unwrap();
        for (binding, app, stream_generation) in [
            (fixture.binding(), "another.app", generation.as_str()),
            (fixture.binding(), APP, "wrong-generation"),
            (
                Binding {
                    peer: [0x43; 32],
                    generation: 7,
                },
                APP,
                generation.as_str(),
            ),
        ] {
            assert!(
                fixture
                    .service
                    .tcp_v2_replay_stored(
                        binding,
                        app,
                        SESSION,
                        stream_generation,
                        &WireEvent::Joined {
                            outcome: peer_report.clone()
                        }
                    )
                    .await
            );
            assert_eq!(
                serde_json::to_value(&fixture.disk().tcp_v2_sessions).unwrap(),
                before
            );
        }
        assert!(
            fixture
                .service
                .tcp_v2_replay_stored(
                    fixture.binding(),
                    APP,
                    SESSION,
                    &generation,
                    &WireEvent::Joined {
                        outcome: peer_report
                    }
                )
                .await
        );
        assert!(fixture.disk().tcp_v2_sessions[SESSION].confirmed());
        assert!(
            !fixture
                .service
                .tcp_v2
                .restored_pending
                .lock()
                .unwrap()
                .contains(SESSION)
        );
        assert!(
            fixture.service.tcp_v2.owner(SESSION).is_none(),
            "replay must not recreate a socket"
        );
        fixture
            .service
            .settle_persistent_tcp_stream(APP, FORWARD)
            .await
            .unwrap();
        assert!(fixture.disk().tcp_v2_sessions[SESSION].listener_released);
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_restored_unknown_local_closure_stays_unknown_after_peer_join() {
    bounded(async {
        let mut fixture = Fixture::new().await;
        let mut record = fixture.record();
        record.remote_may_own_socket = true;
        let generation = record.generation.clone();
        fixture.seed(record, false).await;
        fixture.restore_bridge();
        assert!(
            fixture
                .service
                .tcp_v2_replay_stored(
                    fixture.binding(),
                    APP,
                    SESSION,
                    &generation,
                    &WireEvent::Joined {
                        outcome: closed(false, None)
                    }
                )
                .await
        );
        let restored = fixture.disk();
        assert!(restored.tcp_v2_sessions[SESSION].local.is_none());
        assert!(restored.tcp_v2_sessions[SESSION].remote.is_some());
        assert!(!restored.tcp_v2_sessions[SESSION].confirmed());
        assert!(
            fixture
                .service
                .tcp_v2
                .restored_pending
                .lock()
                .unwrap()
                .contains(SESSION)
        );
        assert!(
            fixture
                .service
                .settle_persistent_tcp_stream(APP, FORWARD)
                .await
                .is_err()
        );
        assert!(fixture.service.tcp_v2.owner(SESSION).is_none());
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_restored_cancel_tombstone_blocks_late_request_without_reopening() {
    bounded(async {
        let mut fixture = Fixture::new().await;
        let mut record = fixture.record();
        let late_session = record.session.clone();
        record.session.status = SessionStatus::Closed;
        record.session.metadata =
            BTreeMap::from([("tunnel_id".into(), "cancelled-before-request".into())]);
        record.initiated_here = false;
        record.forward_id = None;
        record.remote_may_own_socket = true;
        record.local = Some(closed(true, None));
        let generation = record.generation.clone();
        fixture.seed(record, false).await;
        fixture.restore_bridge();
        let before = serde_json::to_value(&fixture.disk().tcp_v2_sessions).unwrap();
        assert!(
            fixture
                .service
                .tcp_v2_replay_stored(
                    fixture.binding(),
                    APP,
                    SESSION,
                    &generation,
                    &WireEvent::Request {
                        session: late_session
                    }
                )
                .await
        );
        assert_eq!(
            serde_json::to_value(&fixture.disk().tcp_v2_sessions).unwrap(),
            before
        );
        assert!(fixture.service.tcp_v2.owner(SESSION).is_none());
        assert!(fixture.service.network.is_none());
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_reclamation_waits_for_peer_ack_and_listener_proof_release() {
    bounded(async {
        let fixture = Fixture::new().await;
        let mut record = fixture.record();
        record.remote_may_own_socket = true;
        record.local = Some(actual_local_join().await);
        record.remote = Some(closed(false, None)); // Explicit simulated peer report.
        let owner = fixture.seed(record, true).await;
        assert!(owner.confirmed());
        assert!(!owner.reclaimable());
        assert!(!fixture.disk().tcp_v2_sessions[SESSION].reclaimable());
        fixture.service.tcp_v2_record_ack(&owner).await.unwrap();
        assert!(!owner.reclaimable());
        assert!(!fixture.disk().tcp_v2_sessions[SESSION].reclaimable());
        fixture
            .service
            .tcp_v2_release_listener_proof(&owner)
            .await
            .unwrap();
        assert!(owner.reclaimable());
        assert!(fixture.disk().tcp_v2_sessions[SESSION].reclaimable());
        let mut never_contacted = fixture.record();
        never_contacted.local = Some(closed(true, None));
        never_contacted.listener_released = true;
        assert!(never_contacted.reclaimable());
        assert!(!never_contacted.peer_received_local_join);
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_persistence_keeps_valid_idle_listener_and_stops_removed_app() {
    bounded(async {
        let fixture = Fixture::new().await;
        let record = fixture
            .service
            .open_persistent_tcp_forward(
                APP,
                Target::Account {
                    public_key: fixture.account.clone(),
                },
                "owned-tunnel".into(),
                0,
            )
            .await
            .unwrap();
        {
            let state = fixture.service.state.lock().await;
            fixture.service.persist(&state).unwrap();
        }
        let current = fixture.service.tcp_v2.listeners.list(APP);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, record.id);
        assert_eq!(
            current[0].state,
            centeral_sdk::protocol::PersistentForwardState::Listening
        );
        assert_eq!(current[0].accepted_connections, 0);
        {
            let mut state = fixture.service.state.lock().await;
            state.apps.retain(|app| app.id != APP);
            fixture.service.persist(&state).unwrap();
        }
        let current = fixture.service.tcp_v2.listeners.list(APP);
        assert_eq!(current.len(), 1);
        assert_ne!(
            current[0].state,
            centeral_sdk::protocol::PersistentForwardState::Listening
        );
        let closed = fixture
            .service
            .tcp_v2
            .listeners
            .close(APP, &record.id)
            .await
            .unwrap();
        assert!(closed.local_closed && closed.remote_confirmed);
        assert!(closed.pending_connections.is_empty());
        assert_eq!(closed.untracked_cleanup_connections, 0);
        let rebound = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, record.port))
            .await
            .unwrap();
        drop(rebound);
        fixture.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tcp_v2_duplicate_request_retries_missing_durable_join_on_same_owner() {
    bounded(async {
        let fixture = Fixture::new().await;
        let mut record = fixture.record();
        record.initiated_here = false;
        record.forward_id = None;
        record.remote_may_own_socket = true;
        record.session.target = Target::Account {
            public_key: fixture.service.state.lock().await.local_public_key.clone(),
        };
        let session = record.session.clone();
        let generation = record.generation.clone();
        let owner = fixture.seed(record, true).await;
        let joined = actual_local_join().await;
        // Retain physical closure separately from its failed durable write.
        // Calling the private duplicate path below qualifies state/retry only;
        // this fixture has no transport and cannot establish receipt delivery.
        owner.local.send_replace(Some(joined.clone()));
        let before =
            serde_json::to_value(&fixture.service.state.lock().await.tcp_v2_sessions).unwrap();
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        fixture
            .service
            .tcp_v2_incoming(
                fixture.peer,
                fixture.binding().generation,
                APP,
                SESSION,
                &generation,
                session.clone(),
            )
            .await;
        assert!(!owner.local_persisted.load(Ordering::Acquire));
        assert!(
            fixture.service.state.lock().await.tcp_v2_sessions[SESSION]
                .local
                .is_none()
        );
        assert_eq!(
            serde_json::to_value(&fixture.service.state.lock().await.tcp_v2_sessions,).unwrap(),
            before
        );
        assert!(Arc::ptr_eq(
            &owner,
            &fixture.service.tcp_v2.owner(SESSION).unwrap()
        ));
        assert_eq!(fixture.service.tcp_v2.owners().len(), 1);
        assert!(fixture.service.tcp_v2.tasks.is_finished());
        blocked.restore();
        assert!(fixture.disk().tcp_v2_sessions[SESSION].local.is_none());
        fixture
            .service
            .tcp_v2_incoming(
                fixture.peer,
                fixture.binding().generation,
                APP,
                SESSION,
                &generation,
                session,
            )
            .await;
        assert!(owner.local_persisted.load(Ordering::Acquire));
        assert_eq!(fixture.disk().tcp_v2_sessions[SESSION].local, Some(joined));
        assert!(Arc::ptr_eq(
            &owner,
            &fixture.service.tcp_v2.owner(SESSION).unwrap()
        ));
        assert_eq!(fixture.service.tcp_v2.owners().len(), 1);
        assert_eq!(fixture.disk().tcp_v2_sessions.len(), 1);
        assert!(
            fixture.service.tcp_v2.tasks.is_finished(),
            "duplicate request must not spawn admission"
        );
        assert!(fixture.service.network.is_none());
        fixture.shutdown().await;
    })
    .await;
}

#[path = "tcp_v2_retirement_tests.rs"]
mod retirement_tests;

async fn window_contract_scenarios(fixture: &Fixture) {
    let legacy = serde_json::to_value(WireEvent::Ready { window: None }).unwrap();
    assert_eq!(legacy, serde_json::json!({"kind":"ready"}));
    assert!(matches!(
        serde_json::from_value::<WireEvent>(legacy).unwrap(),
        WireEvent::Ready { window: None }
    ));
    let bridge = Bridge::default();
    let binding = fixture.binding();
    bridge.hello(binding.peer, binding.generation, true);
    assert!(!bridge.window_supported(binding));
    bridge.hello_window(binding.peer, binding.generation, true);
    assert!(bridge.window_supported(binding));
    assert!(!bridge.window_supported(Binding {
        generation: binding.generation + 1,
        ..binding
    }));
    bridge.disconnect(binding.peer, binding.generation);
    assert!(!bridge.window_supported(binding));
    bridge.hello(binding.peer, binding.generation + 1, true);
    assert!(!bridge.window_supported(Binding {
        generation: binding.generation + 1,
        ..binding
    }));

    let mut record = fixture.record();
    for invalid in ["0", "5", "04", "-1", "not-a-window"] {
        record
            .session
            .metadata
            .insert(WINDOW_KEY.into(), invalid.into());
        assert!(offered_window(&record.session).is_err());
    }
    record
        .session
        .metadata
        .insert(WINDOW_KEY.into(), "4".into());
    let mut reservations: Vec<_> = (0..WINDOW_OWNERS)
        .map(|_| bridge.reserve_window().unwrap())
        .collect();
    assert!(bridge.reserve_window().is_none());
    let reservation = reservations.pop().unwrap();
    let (owner, incoming) = Owner::with_window(record.clone(), binding, None, Some(reservation));
    assert_eq!(
        incoming.max_capacity(),
        super::super::tcp_v2::WINDOW_WIRE_QUEUE_CAPACITY
    );
    assert!(owner.accept_ready(Some(5), true).is_err());
    assert!(owner.accept_ready(Some(4), false).is_err());
    assert!(owner.ready.borrow().is_none());
    owner.accept_ready(Some(4), true).unwrap();
    owner.accept_ready(Some(4), true).unwrap();
    assert!(owner.accept_ready(Some(1), true).is_err());
    assert_eq!(owner.window.load(Ordering::Acquire), 4);
    assert!(bridge.reserve_window().is_none());
    drop(incoming);
    drop(owner);
    assert_eq!(bridge.window_budget.0.available_permits(), 1);
    let (downgraded, incoming) =
        Owner::with_window(record.clone(), binding, None, bridge.reserve_window());
    downgraded.accept_ready(Some(1), true).unwrap();
    assert_eq!(downgraded.window.load(Ordering::Acquire), 1);
    assert!(
        bridge.reserve_window().is_none(),
        "downgrade retains expanded-queue reservation"
    );
    drop(incoming);
    drop(downgraded);
    let (missing_field, incoming) =
        Owner::with_window(record.clone(), binding, None, bridge.reserve_window());
    missing_field.accept_ready(None, true).unwrap();
    assert_eq!(missing_field.window.load(Ordering::Acquire), 1);
    drop(incoming);
    drop(missing_field);
    let (no_reservation, _incoming) = Owner::new(record, binding, None);
    assert!(no_reservation.accept_ready(Some(4), true).is_err());
    no_reservation.accept_ready(Some(1), true).unwrap();
    let (legacy_owner, _incoming) = Owner::new(fixture.record(), binding, None);
    assert!(legacy_owner.accept_ready(Some(1), true).is_err());
    legacy_owner.accept_ready(None, false).unwrap();
    drop(reservations);
    assert_eq!(bridge.window_budget.0.available_permits(), WINDOW_OWNERS);

    // Exercise the production socket closure while the replay owner remains in
    // its actual Bridge cache. No owner eviction may be needed to return credit.
    let mut cached_record = fixture.record();
    cached_record
        .session
        .metadata
        .insert(WINDOW_KEY.into(), "4".into());
    let cached_bridge = &fixture.service.tcp_v2;
    let (cached, incoming) =
        Owner::with_window(cached_record, binding, None, cached_bridge.reserve_window());
    cached.accept_ready(Some(4), true).unwrap();
    cached_bridge.insert(cached.clone()).unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (client, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
    let mut client = client.unwrap();
    cached.stop();
    let joined = fixture
        .service
        .tcp_v2_socket(cached.clone(), accepted.unwrap().0, incoming)
        .await;
    assert!(joined.local_joined && joined.cancelled);
    assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
    assert!(Arc::ptr_eq(&cached_bridge.owner(SESSION).unwrap(), &cached));
    assert!(!cached.has_window_reservation());
    assert_eq!(
        cached.incoming.max_capacity(),
        super::super::tcp_v2::WINDOW_WIRE_QUEUE_CAPACITY
    );
    assert_eq!(
        cached_bridge.window_budget.0.available_permits(),
        WINDOW_OWNERS
    );
    assert!(cached.incoming.is_closed());
}

#[tokio::test]
async fn binary_payload_decode_preserves_original_owner_matching() {
    bounded(async {
        let fixture = Fixture::new().await;
        window_contract_scenarios(&fixture).await;
        let record = fixture.record();
        let generation = record.generation.clone();
        let (owner, _incoming) = Owner::new(record, fixture.binding(), None);
        let wire = super::super::tcp_payload_wire::encode_payload(APP, SESSION, &generation, 1, &[0, 255]).unwrap();
        let PeerFrame::TcpSocketV2 { app_id, session_id, generation: decoded_generation, event } =
            super::super::tcp_payload_wire::decode(&wire).unwrap() else { panic!("wrong frame") };
        assert!(owner.matches(&app_id, &session_id, &decoded_generation, fixture.peer));
        assert!(!owner.matches("another.app", &session_id, &decoded_generation, fixture.peer));
        assert!(!owner.matches(&app_id, "another-session", &decoded_generation, fixture.peer));
        assert!(!owner.matches(&app_id, &session_id, "another-generation", fixture.peer));
        assert!(!owner.matches(&app_id, &session_id, &decoded_generation, [3; 32]));
        assert!(matches!(event, WireEvent::Data { data: WireData::Payload { sequence: 1, bytes } } if bytes == [0, 255]));
        assert!(!owner.confirmed(), "decoded payload never creates a joined outcome");
        assert!(owner.local.borrow().is_none());
        assert!(owner.remote.borrow().is_none());
        assert!(fixture.service.state.lock().await.tcp_v2_sessions.is_empty());
        fixture.shutdown().await;
    }).await;
}
