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
            keyboard_owner:None,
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

#[tokio::test]
async fn keyboard_historical_principal_cold_encrypted_registry_preserves_debt() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let key = derive_state_key(&[0x35; 32]);
        let service = CenteralService::open_with_state_key(dir.path().to_path_buf(), Some(key)).unwrap();
        let peer = [0x42; 32];
        let (account, local, provider_generation) = {
            let state = service.state.lock().await;
            (state.local_public_key.clone(), state.current_device_id.clone(),
             service.provider_write_generation.to_string())
        };
        let make = |id: &str, package: &str, signer: &str| -> serde_json::Value {
            serde_json::json!({
                "session":{"id":id,"owner_app":"dev.mykb",
                    "target":{"type":"device","device_id":hex::encode(peer)},
                    "protocol":PROTOCOL,"transport":"reliable_stream","status":"requested",
                    "metadata":{"tunnel_id":"mykb"},"created_at":1},
                "generation":"owned-old-socket-generation","forward_id":null,
                "account":account,"device":hex::encode(peer),"initiated_here":true,
                "keyboard_owner":{"account":account,"local_device":local,
                    "provider_generation":provider_generation,
                    "principal":{"package_name":package,"uid":12345,"signer_sha256":[signer]},
                    "revision":1,"selected_lease":1,"peer":peer,"peer_generation":7,"tunnel":"mykb"},
                "remote_may_own_socket":true,"peer_received_local_join":false,
                "listener_released":false,"local":null,"remote":null
            })
        };
        let old = make("old-keyboard", "dev.mykb", &"d".repeat(64));
        let current = make("current-keyboard", "app.itsmesamey.mykb",
            "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe");
        let mut old_record: Stored = serde_json::from_value(old.clone()).unwrap();
        old_record.local = Some(actual_local_join().await);
        let current_record: Stored = serde_json::from_value(current.clone()).unwrap();
        let old_owner = old_record.keyboard_owner.as_ref().unwrap();
        assert!(old_owner.matches_durable_record(&old_record.session, &account, &old_record.device));
        assert!(!old_owner.matches_record(&old_record.session, &account, &old_record.device));
        assert!(current_record.keyboard_owner.as_ref().unwrap().matches_record(
            &current_record.session, &account, &current_record.device));
        let records = BTreeMap::from([
            ("old-keyboard".into(), old_record), ("current-keyboard".into(), current_record)
        ]);
        assert!(valid_stored_records(&records));
        let expected = serde_json::to_value(&records).unwrap();
        {
            let mut state = service.state.lock().await;
            state.tcp_v2_sessions = records;
            service.persist(&state).unwrap();
        }
        assert_eq!(&std::fs::read(state_path(dir.path())).unwrap()[..6], b"CTRAL2");
        service.backends.shutdown().await.unwrap();
        drop(service);
        for _ in 0..2 {
            let reopened = CenteralService::open_with_state_key(dir.path().to_path_buf(), Some(key)).unwrap();
            assert_ne!(reopened.provider_write_generation.as_ref(), provider_generation.as_str());
            assert!(reopened.tcp_v2.owners().is_empty());
            assert_eq!(reopened.tcp_v2.restored_pending.lock().unwrap().len(), 2);
            {
                let state = reopened.state.lock().await;
                assert_eq!(state.local_public_key, account);
                assert_eq!(state.current_device_id, local);
                assert_eq!(serde_json::to_value(&state.tcp_v2_sessions).unwrap(), expected);
            }
            reopened.backends.shutdown().await.unwrap();
        }
        let mut state = load_state(dir.path(), Some(&key)).unwrap();
        for (path, value) in [
            ("/keyboard_owner/principal/package_name", serde_json::json!("")),
            ("/session/owner_app", serde_json::json!("unrelated.protocol")),
            ("/session/target/device_id", serde_json::json!("e".repeat(64))),
            ("/keyboard_owner/principal/signer_sha256", serde_json::json!(["malformed"])),
            ("/keyboard_owner/account", serde_json::json!("e".repeat(64))),
            ("/keyboard_owner/local_device", serde_json::json!(hex::encode(peer))),
            ("/keyboard_owner/tunnel", serde_json::json!("other")),
            ("/keyboard_owner/revision", serde_json::json!(0)),
            ("/keyboard_owner/selected_lease", serde_json::json!(0)),
            ("/keyboard_owner/peer_generation", serde_json::json!(0)),
            ("/initiated_here", serde_json::json!(false)),
            ("/forward_id", serde_json::json!("generic-child")),
            ("/session/metadata/tunnel_id", serde_json::json!("other")),
        ] {
            let mut malformed = old.clone();
            *malformed.pointer_mut(path).unwrap() = value;
            state.tcp_v2_sessions.insert("old-keyboard".into(), serde_json::from_value(malformed).unwrap());
            assert!(!valid_stored_records(&state.tcp_v2_sessions), "{path}");
            persist_state(dir.path(), &state, Some(&key)).unwrap();
            let error = match CenteralService::open_with_state_key(dir.path().to_path_buf(), Some(key)) {
                Ok(_) => panic!("accepted malformed durable record: {path}"),
                Err(error) => error,
            };
            assert_eq!(error, "persisted service registry is malformed or exceeds provider limits: tcp-v2-sessions");
        }
    }).await;
}

#[tokio::test]
async fn keyboard_local_record_is_not_a_wire_or_generic_admission() {
    let fixture=Fixture::new().await;
    let legacy=serde_json::to_value(fixture.record()).unwrap();
    assert!(legacy.get("keyboard_owner").is_none());
    let restored:Stored=serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(),legacy);

    // Synthetic durable shape only; this is not actual selected-owner proof.
    let mut typed=legacy;
    let peer=hex::encode(fixture.peer);
    typed["session"]["owner_app"]=serde_json::json!("dev.mykb");
    typed["session"]["target"]=serde_json::json!({"type":"device","device_id":peer});
    typed["session"]["metadata"]=serde_json::json!({"tunnel_id":"mykb"});
    typed["forward_id"]=serde_json::Value::Null;
    typed["keyboard_owner"]=serde_json::json!({
        "account":fixture.account.clone(),"local_device":"c".repeat(64),
        "provider_generation":"owned-provider","principal":{
            "package_name":"app.itsmesamey.mykb","uid":12345,
            "signer_sha256":["3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"]
        },"revision":1,"selected_lease":1,"peer":fixture.peer,
        "peer_generation":fixture.binding().generation,"tunnel":"mykb"
    });
    let record:Stored=serde_json::from_value(typed.clone()).unwrap();
    assert!(valid_stored_records(&BTreeMap::from([(SESSION.into(),record.clone())])));
    let mut invalid=typed.clone();invalid["forward_id"]=serde_json::json!("generic-child");
    let invalid:Stored=serde_json::from_value(invalid).unwrap();
    assert!(!valid_stored_records(&BTreeMap::from([(SESSION.into(),invalid)])));
    let mut invalid=typed;invalid["keyboard_owner"]["tunnel"]=serde_json::json!("other");
    let invalid:Stored=serde_json::from_value(invalid).unwrap();
    assert!(!valid_stored_records(&BTreeMap::from([(SESSION.into(),invalid)])));

    // Real wire serializer sees only SessionRecord, never local owner identity.
    let wire=super::super::tcp_payload_wire::encode_frame(
        &record.session.owner_app,&record.session.id,&record.generation,
        WireEvent::Request{session:record.session.clone()},false).unwrap();
    let encoded=std::str::from_utf8(&wire).unwrap();
    assert!(!encoded.contains("keyboard_owner")&&!encoded.contains("selected_lease")
        &&!encoded.contains("signer_sha256")&&!encoded.contains("owned-provider"));
    let (owner,incoming)=Owner::new(record,fixture.binding(),None);
    assert!(fixture.service.tcp_v2_store_new(&owner,false).await.is_err());
    assert!(fixture.service.tcp_v2_mark_attempted(&owner).await.is_err());
    assert!(fixture.service.tcp_v2_send(&owner,owner.binding,
        WireEvent::Request{session:owner.stored.session.clone()}).await.is_err());
    // No real selected owner/network so typed storage also rejects.
    assert!(fixture.service.tcp_v2_store_keyboard(&owner).await.is_err());
    assert!(*owner.stop.borrow());
    assert!(fixture.service.state.lock().await.tcp_v2_sessions.is_empty());
    drop(incoming);
    fixture.shutdown().await;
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

// Exact paired transport test for the initial reservation/commit boundary.
// This initial-boundary test deliberately does not invoke the one-shot local
// listener or typed data driver; local resource is solely the original queue.
// Remote TCP socket
// really opens once and must really join; no fake remote proof or device.
#[cfg(all(feature="mesh-core",any(target_os="linux",target_os="android")))]
mod owned_keyboard_boundary_pair {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use crate::service::local_integration::{KeyboardForwardOwner,test_select_keyboard_forward};

    fn check(ok:bool)->Result<(),String>{
        if ok {Ok(())}else{Err("owned keyboard boundary assertion failed".into())}
    }
    fn no_detail(_:impl std::fmt::Debug)->String{"owned keyboard boundary operation failed".into()}
    fn typed_owner(snapshot:KeyboardForwardOwner,account:&str,peer:[u8;32],binding:Binding)
        ->(Arc<Owner>,mpsc::Receiver<WireData>){
        let device=hex::encode(peer);
        Owner::new(Stored{
            session:SessionRecord{id:new_id(),owner_app:"dev.mykb".into(),target:Target::Device{device_id:device.clone()},
                protocol:PROTOCOL.into(),transport:SessionTransport::ReliableStream,status:SessionStatus::Requested,
                created_at:unix_millis(),metadata:BTreeMap::from([("tunnel_id".into(),"mykb-wake".into())])},
            generation:new_id(),forward_id:None,account:account.into(),device,initiated_here:true,
            keyboard_owner:Some(snapshot),remote_may_own_socket:false,peer_received_local_join:false,listener_released:false,
            local:None,remote:None,
        },binding,None)
    }
    async fn close_no_local_socket(service:&CenteralService,owner:&Arc<Owner>,incoming:mpsc::Receiver<WireData>,stage:&std::cell::Cell<&'static str>,phases:[&'static str;3])->Result<(),String>{
        owner.stop();drop(incoming);
        // This boundary-only fixture never bound/accepted a local socket or
        // created a local pump task. The actual original queue is now gone.
        stage.set(phases[0]);
        service.tcp_v2_finish(owner,closed(true,None)).await;
        if owner.request_attempted.load(Ordering::Acquire) {
            stage.set(phases[1]);
            service.tcp_v2_abort_and_wait(owner).await?;
        }
        stage.set(phases[2]);
        service.tcp_v2_release_listener_proof(owner).await
    }

    async fn exercise(pair:&mut OwnedMeshPair,stage:&std::cell::Cell<&'static str>)->Result<(),String>{
        stage.set("pair setup");
        pair.setup().await?;
        stage.set("current peer generation");
        let source=pair.service(0)?;let dest=pair.service(1)?;
        let left=pair.pair().side(0)?;let right=pair.pair().side(1)?;
        let peer=decode_public_key(&right.device_id)?;
        let binding=loop{
            if let Some((generation,true))=source.tcp_v2.observed_capability(&peer)
                && source.network.as_ref().is_some_and(|n|n.is_current_generation(&peer,generation)){
                break Binding{peer,generation};
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        stage.set("registered app and tunnel");
        let client=pair.pair().client(1,"dev.mykb").await?;
        pair.pair().client(0,"dev.mykb").await?.register_app("owned keyboard boundary",vec!["mykb.sync".into()]).await.map_err(no_detail)?;
        client.register_app("owned keyboard boundary",vec!["mykb.sync".into()]).await.map_err(no_detail)?;
        let listener=TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,0)).await.map_err(no_detail)?;
        let port=listener.local_addr().map_err(no_detail)?.port();
        client.register_tunnel("mykb-wake","owned wake",TunnelTransport::Tcp,"127.0.0.1",port).await.map_err(no_detail)?;

        stage.set("initial selected owner");
        let snapshot=test_select_keyboard_forward(&source,peer,binding.generation,"mykb-wake").await?;
        let (old,incoming)=typed_owner(snapshot,&left.account_id,peer,binding);
        stage.set("initial store");
        source.tcp_v2_store_keyboard(&old).await?;
        stage.set("replacement selected owner");
        let fresh=test_select_keyboard_forward(&source,peer,binding.generation,"mykb-wake").await?;
        stage.set("stale commit denial");
        check(source.tcp_v2_commit_keyboard_request(&old).await.is_err())?;
        check(!old.request_attempted.load(Ordering::Acquire))?;
        check(!source.state.lock().await.tcp_v2_sessions[&old.stored.session.id].remote_may_own_socket)?;
        check(!dest.state.lock().await.tcp_v2_sessions.contains_key(&old.stored.session.id))?;
        stage.set("stale queue cleanup");
        close_no_local_socket(&source,&old,incoming,stage,["stale queue finish","stale queue abort","stale queue release"]).await?;

        stage.set("fresh owner");
        let (owner,incoming)=typed_owner(fresh,&left.account_id,peer,binding);
        stage.set("fresh store");
        source.tcp_v2_store_keyboard(&owner).await?;
        stage.set("fresh commit");
        source.tcp_v2_commit_keyboard_request(&owner).await?;
        stage.set("remote accept");
        let (mut remote_socket,_)=listener.accept().await.map_err(no_detail)?;
        // Actual remote endpoint has connected; original local attempted
        // record was already durably written before the exact queue commit.
        stage.set("durable remote debt");
        let disk=load_state(&source.base_path,source.state_key.as_ref())?;
        check(disk.tcp_v2_sessions[&owner.stored.session.id].remote_may_own_socket)?;
        check(disk.tcp_v2_sessions[&owner.stored.session.id].keyboard_owner.is_some())?;
        stage.set("duplicate denial");
        check(source.tcp_v2_commit_keyboard_request(&owner).await.is_err())?;
        check(source.tcp_v2_mark_attempted(&owner).await.is_err())?;
        check(dest.state.lock().await.tcp_v2_sessions.values().filter(|r|r.session.id==owner.stored.session.id).count()==1)?;
        // No second endpoint accept after replay/duplicate attempt.
        check(tokio::time::timeout(Duration::from_millis(100),listener.accept()).await.is_err())?;
        drop(listener);
        stage.set("fresh queue cleanup");
        close_no_local_socket(&source,&owner,incoming,stage,["fresh queue finish","fresh queue abort","fresh queue release"]).await?;
        stage.set("remote EOF");
        check(remote_socket.read(&mut [0;1]).await.map_err(no_detail)?==0)?;
        drop(remote_socket);
        let disk=load_state(&source.base_path,source.state_key.as_ref())?;
        stage.set("durable settlement");
        check(disk.tcp_v2_sessions[&owner.stored.session.id].confirmed())?;
        check(disk.tcp_v2_sessions[&owner.stored.session.id].listener_released)?;
        stage.set("completed");
        Ok(())
    }

    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    #[ignore="owned actual paired TCP-v2 initial commit boundary, no external endpoints"]
    async fn exact_selected_store_then_commit_once_remote_socket_and_cleanup(){
        let mut pair=OwnedMeshPair::new().expect("owned paired fixture");
        let stage=std::cell::Cell::new("initial");
        let result={
            let future=exercise(&mut pair,&stage);tokio::pin!(future);
            let guarded=std::future::poll_fn(|cx| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||future.as_mut().poll(cx))){
                Ok(result)=>result,Err(_)=>std::task::Poll::Ready(Err("owned boundary fixture panic".into()))
            });
            tokio::time::timeout(Duration::from_secs(90),guarded).await
        };
        let cleanup=tokio::time::timeout(Duration::from_secs(60),pair.cleanup()).await;
        let owners=pair.owned_remaining();
        // Only fixed phase and owner-kind counters; never print a peer ID,
        // account, proof, path, port, error text or retained record bytes.
        let tcp_pending=matches!(&cleanup,Ok(Err(error)) if error.contains("TCP cleanup pending"));
        let runtime_unconfirmed=owners.iter().filter(|owner|owner.contains("runtime-or-backend-closure-unconfirmed")).count();
        let service_owners=owners.iter().filter(|owner|owner.starts_with("service-owner:")).count();
        let swarm_owners=owners.iter().filter(|owner|owner.starts_with("swarm-owner:")||owner.starts_with("closing-swarm-owner:")).count();
        eprintln!("owned_boundary_phase={} exercise_ok={} exercise_timeout={} cleanup_ok={} cleanup_timeout={} tcp_pending={} owners={} runtime_unconfirmed={} service_owners={} swarm_owners={}",
            stage.get(),matches!(&result,Ok(Ok(()))),result.is_err(),matches!(&cleanup,Ok(Ok(()))),cleanup.is_err(),tcp_pending,
            owners.len(),runtime_unconfirmed,service_owners,swarm_owners);
        assert!(matches!(cleanup,Ok(Ok(())))&&owners.is_empty(),"owned paired cleanup incomplete");
        assert!(matches!(result,Ok(Ok(()))),"owned keyboard TCP-v2 boundary failed at {}",stage.get());
    }
}
