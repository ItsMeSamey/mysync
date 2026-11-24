//! Isolated storage and actual owned loopback listeners; no peer or IPC server.
//! Lost replies are discarded completed Handler responses. Restart cases load
//! actual saved registries but do not claim a killed-process cleanup receipt.
use super::*;
use centeral_sdk::protocol::{AppRegistration, PersistentForwardState};
use std::future::Future;
use std::path::{Path, PathBuf};

const APP: &str = "owned.persistent.operations";
const OTHER_APP: &str = "owned.persistent.operations.other";

struct Fixture {
    temporary: tempfile::TempDir,
    service: CenteralService,
    account: String,
    target: Target,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_protocols(vec!["owned.persistent.operations".into()]).await
    }

    async fn new_udp() -> Self {
        Self::with_protocols(vec![
            "owned.persistent.operations".into(),
            "centeral.tunnel.udp".into(),
        ])
        .await
    }

    async fn with_protocols(protocols: Vec<String>) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temporary.path().to_path_buf()).unwrap();
        let account = "cd".repeat(32);
        let peer_account = "ab".repeat(32);
        {
            let mut state = service.state.lock().await;
            state.local_public_key = account.clone();
            upsert_person(
                &mut state.people,
                &peer_account,
                ConnectionStatus::Connected,
            );
            service.persist(&state).unwrap();
        }
        for app in [APP, OTHER_APP] {
            assert!(matches!(
                service
                    .handle(
                        app,
                        Request::RegisterApp(AppRegistration {
                            display_name: "Owned operation fixture".into(),
                            protocols: protocols.clone(),
                        })
                    )
                    .await,
                Response::App(_)
            ));
        }
        Self {
            temporary,
            service,
            account,
            target: Target::Account {
                public_key: peer_account,
            },
        }
    }

    fn open_request(&self, operation_id: SessionOperationId) -> Request {
        Request::OpenPersistentTcpForwardOperation {
            operation_id,
            expected_account: self.account.clone(),
            target: self.target.clone(),
            tunnel_id: "owned-tcp-endpoint".into(),
            local_port: 0,
        }
    }

    async fn open(&self, id: SessionOperationId) -> PersistentForwardOperationRecord {
        receipt(self.service.handle(APP, self.open_request(id)).await)
    }

    async fn close(&self, id: SessionOperationId) -> Response {
        self.service
            .handle(
                APP,
                Request::ClosePersistentTcpForwardOperation {
                    operation_id: id,
                    expected_account: self.account.clone(),
                },
            )
            .await
    }

    async fn get(&self, id: SessionOperationId) -> Response {
        self.service
            .handle(
                APP,
                Request::GetPersistentTcpForwardOperation {
                    operation_id: id,
                    expected_account: self.account.clone(),
                },
            )
            .await
    }

    fn disk(&self) -> ServiceState {
        load_state(self.temporary.path(), self.service.state_key.as_ref()).unwrap()
    }

    async fn stop(&self) {
        let report = self
            .service
            .tcp_v2
            .join_all_for_service(&self.service)
            .await;
        assert!(!report.has_local_debt());
        self.service.controlled.stop();
        self.service.controlled.join().await;
        self.service.relay_tasks.shutdown().await;
        self.service.pairing_invite_tasks.shutdown().await;
        self.service.backends.shutdown().await.unwrap();
    }
}

fn id(sequence: u64) -> SessionOperationId {
    SessionOperationId {
        namespace: "91".repeat(16),
        sequence,
    }
}

fn receipt(response: Response) -> PersistentForwardOperationRecord {
    match response {
        Response::PersistentForwardOperation(Some(record)) => record,
        Response::Error { code, .. } => panic!("operation rejected with code {code}"),
        _ => panic!("unexpected operation response variant"),
    }
}

fn error_is(response: Response, expected: &str) {
    match response {
        Response::Error { code, .. } => assert_eq!(code, expected),
        _ => panic!("expected operation rejection"),
    }
}

async fn bounded<F: Future>(work: F) -> F::Output {
    tokio::time::timeout(std::time::Duration::from_secs(15), work)
        .await
        .expect("owned persistent operation scenario timed out")
}

struct PersistenceBlock {
    path: PathBuf,
    backup: PathBuf,
    restored: bool,
}

impl PersistenceBlock {
    fn new(base: &Path) -> Self {
        let path = base.join("service");
        let backup = base.join("service.operation-test-backup");
        std::fs::rename(&path, &backup).unwrap();
        if let Err(error) = std::fs::write(&path, b"not a directory") {
            std::fs::rename(&backup, &path).unwrap();
            panic!("could not prepare isolated persistence failure: {error}");
        }
        Self {
            path,
            backup,
            restored: false,
        }
    }
    fn restore(&mut self) {
        if !self.restored {
            std::fs::remove_file(&self.path).unwrap();
            std::fs::rename(&self.backup, &self.path).unwrap();
            self.restored = true;
        }
    }
}
impl Drop for PersistenceBlock {
    fn drop(&mut self) {
        self.restore();
    }
}

#[tokio::test]
async fn lost_open_reply_replays_one_listener_and_checks_arguments_owner_and_account() {
    bounded(async {
        let fixture = Fixture::new().await;
        let request = fixture.open_request(id(1));
        let first = receipt(fixture.service.handle(APP, request.clone()).await);
        // The caller lost this completed reply. The same operation must not bind again.
        let second = receipt(fixture.service.handle(APP, request).await);
        assert_eq!(
            first.forward.as_ref().unwrap().id,
            second.forward.as_ref().unwrap().id
        );
        assert_eq!(
            first.forward.as_ref().unwrap().port,
            second.forward.as_ref().unwrap().port
        );
        assert_eq!(fixture.service.tcp_v2.listeners.list(APP).len(), 1);
        assert_eq!(second.phase, Phase::Open);
        assert!(second.provider_current);
        let mut changed = fixture.open_request(id(1));
        if let Request::OpenPersistentTcpForwardOperation { tunnel_id, .. } = &mut changed {
            *tunnel_id = "different-tunnel".into();
        }
        error_is(
            fixture.service.handle(APP, changed).await,
            "operation_mismatch",
        );
        assert!(matches!(
            fixture
                .service
                .handle(
                    OTHER_APP,
                    Request::GetPersistentTcpForwardOperation {
                        operation_id: id(1),
                        expected_account: fixture.account.clone(),
                    }
                )
                .await,
            Response::PersistentForwardOperation(None)
        ));
        error_is(
            fixture
                .service
                .handle(
                    APP,
                    Request::ClosePersistentTcpForwardOperation {
                        operation_id: id(1),
                        expected_account: "ef".repeat(32),
                    },
                )
                .await,
            "account_changed",
        );
        assert_eq!(fixture.service.tcp_v2.listeners.list(APP).len(), 1);
        assert_eq!(receipt(fixture.close(id(1)).await).phase, Phase::Closed);
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn pending_durable_intent_reconciles_actual_listener_without_a_second_bind() {
    bounded(async {
        let fixture = Fixture::new().await;
        let opened = fixture.open(id(2)).await;
        let original = opened.forward.clone().unwrap();
        // Reconstruct the durable cut after bind but before its result write.
        // The actual listener remains in Registry; no fictional socket is inserted.
        {
            let mut state = fixture.service.state.lock().await;
            let operation = state
                .persistent_forward_operations
                .get_mut(APP)
                .unwrap()
                .get_mut(&id(2).namespace)
                .unwrap()
                .operations
                .get_mut(&2)
                .unwrap();
            operation.phase = Phase::Pending;
            operation.forward = None;
            fixture.service.persist(&state).unwrap();
        }
        let recovered = fixture.open(id(2)).await;
        assert_eq!(recovered.forward.as_ref().unwrap().id, original.id);
        assert_eq!(recovered.forward.as_ref().unwrap().port, original.port);
        assert_eq!(fixture.service.tcp_v2.listeners.list(APP).len(), 1);
        assert_eq!(receipt(fixture.close(id(2)).await).phase, Phase::Closed);
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn failed_pre_admission_persistence_creates_no_listener_or_receipt() {
    bounded(async {
        let fixture = Fixture::new().await;
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        let failed = fixture
            .service
            .handle(APP, fixture.open_request(id(3)))
            .await;
        blocked.restore();
        error_is(failed, "storage");
        assert!(fixture.service.tcp_v2.listeners.list(APP).is_empty());
        assert!(matches!(
            fixture.get(id(3)).await,
            Response::PersistentForwardOperation(None)
        ));
        assert!(fixture.disk().persistent_forward_operations.is_empty());
        assert_eq!(fixture.open(id(3)).await.phase, Phase::Open);
        assert_eq!(receipt(fixture.close(id(3)).await).phase, Phase::Closed);
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn close_before_open_and_retired_highwater_fence_delayed_admission() {
    bounded(async {
        let fixture = Fixture::new().await;
        let cancelled = receipt(fixture.close(id(4)).await);
        assert_eq!(cancelled.phase, Phase::Cancelled);
        assert!(
            cancelled.request.is_none() && cancelled.forward.is_none() && cancelled.close.is_none()
        );
        error_is(
            fixture
                .service
                .handle(APP, fixture.open_request(id(4)))
                .await,
            "operation_cancelled",
        );
        assert!(fixture.service.tcp_v2.listeners.list(APP).is_empty());
        assert!(matches!(
            fixture
                .service
                .handle(
                    APP,
                    Request::RetirePersistentTcpForwardOperationsThrough {
                        namespace: id(4).namespace,
                        through: 4,
                        expected_account: fixture.account.clone(),
                    }
                )
                .await,
            Response::Applied
        ));
        error_is(
            fixture
                .service
                .handle(APP, fixture.open_request(id(4)))
                .await,
            "operation_retired",
        );
        error_is(fixture.close(id(4)).await, "operation_retired");
        assert_eq!(
            fixture.disk().persistent_forward_operations[APP][&id(4).namespace].retired_through,
            4
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn failed_close_receipt_write_keeps_actual_joined_listener_until_retry() {
    bounded(async {
        let fixture = Fixture::new().await;
        let opened = fixture.open(id(5)).await;
        let forward_id = opened.forward.unwrap().id;
        // Seed the existing durable Closing intent, representing a prior Close
        // whose waiter was cancelled after that write but before physical join.
        {
            let mut state = fixture.service.state.lock().await;
            let operation = state
                .persistent_forward_operations
                .get_mut(APP)
                .unwrap()
                .get_mut(&id(5).namespace)
                .unwrap()
                .operations
                .get_mut(&5)
                .unwrap();
            operation.phase = Phase::Closing;
            fixture.service.persist(&state).unwrap();
        }
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        let (failed, failed_evidence) = fixture
            .service
            .close_persistent_forward_operation_observed(APP, id(5), fixture.account.clone())
            .await;
        blocked.restore();
        assert!(
            failed_evidence.is_none(),
            "failed receipt persistence must not publish captured data"
        );
        error_is(failed, "storage");
        let actual = fixture
            .service
            .tcp_v2
            .listeners
            .get(APP, &forward_id)
            .unwrap();
        assert_eq!(actual.state, PersistentForwardState::Closed);
        let disk = fixture.disk();
        let persisted = &disk.persistent_forward_operations[APP][&id(5).namespace].operations[&5];
        assert_eq!(persisted.phase, Phase::Closing);
        assert!(persisted.close.is_none());
        error_is(
            fixture
                .service
                .handle(
                    APP,
                    Request::RetirePersistentTcpForwardOperationsThrough {
                        namespace: id(5).namespace,
                        through: 5,
                        expected_account: fixture.account.clone(),
                    },
                )
                .await,
            "operation_active",
        );
        let (saved, evidence) = fixture
            .service
            .close_persistent_forward_operation_observed(APP, id(5), fixture.account.clone())
            .await;
        let saved = receipt(saved);
        assert!(
            evidence.is_some(),
            "successful original retry carries its retained Entry snapshot"
        );
        assert_eq!(saved.phase, Phase::Closed);
        assert!(saved.close.as_ref().is_some_and(confirmed_close));
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &forward_id)
                .is_none()
        );
        let (replayed, replay_evidence) = fixture
            .service
            .close_persistent_forward_operation_observed(APP, id(5), fixture.account.clone())
            .await;
        assert_eq!(receipt(replayed), saved);
        assert!(
            replay_evidence.is_none(),
            "terminal replay cannot recreate released runtime evidence"
        );
        assert!(matches!(
            fixture
                .service
                .handle(
                    APP,
                    Request::RetirePersistentTcpForwardOperationsThrough {
                        namespace: id(5).namespace,
                        through: 5,
                        expected_account: fixture.account.clone(),
                    }
                )
                .await,
            Response::Applied
        ));
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &forward_id)
                .is_none()
        );
        error_is(fixture.close(id(5)).await, "operation_retired");
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn lost_close_reply_replays_saved_physical_join_after_registry_and_provider_replacement() {
    bounded(async {
        let fixture = Fixture::new().await;
        let opened = fixture.open(id(6)).await;
        let forward_id = opened.forward.unwrap().id;
        // Runtime collected this actual join before IPC Close persisted the
        // same result and released its Registry owner.
        let collected = fixture
            .service
            .tcp_v2
            .listeners
            .close_retained(APP, &forward_id)
            .await
            .unwrap();
        let closed = receipt(fixture.close(id(6)).await);
        assert_eq!(closed.close.as_ref(), Some(&collected));
        assert!(closed.close.as_ref().is_some_and(confirmed_close));
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &forward_id)
                .is_none()
        );
        assert_eq!(receipt(fixture.close(id(6)).await), closed);
        fixture
            .service
            .settle_persistent_forward_operations(std::slice::from_ref(&collected))
            .await
            .unwrap();
        let mut different = collected.clone();
        different.remote_confirmed = false;
        assert!(
            fixture
                .service
                .settle_persistent_forward_operations(std::slice::from_ref(&different))
                .await
                .is_err()
        );
        assert_eq!(receipt(fixture.get(id(6)).await), closed);
        fixture.stop().await;
        let replacement = CenteralService::open(fixture.temporary.path().to_path_buf()).unwrap();
        assert_ne!(
            replacement.persistent_forward_instance,
            closed.provider_instance
        );
        let replay = receipt(
            replacement
                .handle(
                    APP,
                    Request::ClosePersistentTcpForwardOperation {
                        operation_id: id(6),
                        expected_account: fixture.account.clone(),
                    },
                )
                .await,
        );
        assert_eq!(replay.phase, Phase::Closed);
        assert!(!replay.provider_current);
        assert_eq!(replay.provider_instance, closed.provider_instance);
        assert_eq!(replay.close, closed.close);
        assert!(replacement.tcp_v2.listeners.list(APP).is_empty());
        replacement.backends.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn restart_from_unsettled_durable_image_never_reopens_or_invents_close() {
    bounded(async {
        let fixture = Fixture::new().await;
        let opened = fixture.open(id(7)).await;
        let saved = fixture.service.state.lock().await.clone();
        // Close all actual test resources first. Restore the previously captured
        // durable image to model recovery without a later shutdown receipt; this
        // is not a claim that a killed Provider performed graceful cleanup.
        assert_eq!(receipt(fixture.close(id(7)).await).phase, Phase::Closed);
        fixture.stop().await;
        persist_state(
            fixture.temporary.path(),
            &saved,
            fixture.service.state_key.as_ref(),
        )
        .unwrap();
        let replacement = CenteralService::open(fixture.temporary.path().to_path_buf()).unwrap();
        let observed = receipt(replacement.handle(APP, fixture.open_request(id(7))).await);
        assert!(!observed.provider_current);
        assert_eq!(observed.phase, Phase::Interrupted);
        assert_eq!(observed.provider_instance, opened.provider_instance);
        assert!(observed.close.is_none());
        assert!(replacement.tcp_v2.listeners.list(APP).is_empty());
        let close = receipt(
            replacement
                .handle(
                    APP,
                    Request::ClosePersistentTcpForwardOperation {
                        operation_id: id(7),
                        expected_account: fixture.account.clone(),
                    },
                )
                .await,
        );
        assert_eq!(close.phase, Phase::Interrupted);
        assert!(close.close.is_none());
        error_is(
            replacement
                .handle(
                    APP,
                    Request::RetirePersistentTcpForwardOperationsThrough {
                        namespace: id(7).namespace,
                        through: 7,
                        expected_account: fixture.account.clone(),
                    },
                )
                .await,
            "operation_active",
        );
        replacement.backends.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn runtime_settlement_persists_actual_join_before_callback_release() {
    bounded(async {
        let fixture = Fixture::new().await;
        let opened = fixture.open(id(8)).await;
        let forward_id = opened.forward.unwrap().id;
        let actual = fixture
            .service
            .tcp_v2
            .listeners
            .close_retained(APP, &forward_id)
            .await
            .unwrap();
        assert!(confirmed_close(&actual));
        let mut blocked = PersistenceBlock::new(fixture.temporary.path());
        let failed = fixture
            .service
            .settle_persistent_forward_operations(std::slice::from_ref(&actual))
            .await;
        blocked.restore();
        assert!(failed.is_err());
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &forward_id)
                .is_some()
        );
        let disk = fixture.disk();
        let stored = &disk.persistent_forward_operations[APP][&id(8).namespace].operations[&8];
        assert_eq!(stored.phase, Phase::Open);
        assert!(stored.close.is_none());
        fixture
            .service
            .settle_persistent_forward_operations(std::slice::from_ref(&actual))
            .await
            .unwrap();
        let recovered = receipt(fixture.get(id(8)).await);
        assert_eq!(recovered.phase, Phase::Closed);
        assert_eq!(recovered.close.as_ref(), Some(&actual));
        assert_eq!(
            receipt(fixture.close(id(8)).await).close.as_ref(),
            Some(&actual)
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn identity_transition_preserves_receipts_and_fences_original_account_namespace() {
    bounded(async {
        let fixture = Fixture::new().await;
        let opened = fixture.open(id(9)).await;
        let listener_id = opened.forward.as_ref().unwrap().id.clone();
        let next_account = "ef".repeat(32);
        fixture
            .service
            .set_local_public_key(next_account.clone())
            .await
            .unwrap();
        let changed = fixture.disk();
        assert_eq!(changed.local_public_key, next_account);
        assert!(valid_operation_state(&changed));
        let namespace = &changed.persistent_forward_operations[APP][&id(9).namespace];
        assert_eq!(namespace.account_public_key, fixture.account);
        assert_eq!(namespace.operations[&9].account_public_key, fixture.account);
        error_is(fixture.get(id(9)).await, "account_changed");
        for request in [
            Request::GetPersistentTcpForwardOperation {
                operation_id: id(9),
                expected_account: next_account.clone(),
            },
            Request::ClosePersistentTcpForwardOperation {
                operation_id: id(9),
                expected_account: next_account.clone(),
            },
            Request::OpenPersistentTcpForwardOperation {
                operation_id: id(9),
                expected_account: next_account.clone(),
                target: fixture.target.clone(),
                tunnel_id: "owned-tcp-endpoint".into(),
                local_port: 0,
            },
            Request::RetirePersistentTcpForwardOperationsThrough {
                namespace: id(9).namespace,
                through: 9,
                expected_account: next_account.clone(),
            },
        ] {
            error_is(
                fixture.service.handle(APP, request).await,
                "operation_account",
            );
        }
        // The original runtime still owns the physical listener and may save
        // its actual join even while the Provider is initializing another account.
        let actual = fixture
            .service
            .tcp_v2
            .listeners
            .close_retained(APP, &listener_id)
            .await
            .unwrap();
        assert!(confirmed_close(&actual));
        fixture
            .service
            .settle_persistent_forward_operations(std::slice::from_ref(&actual))
            .await
            .unwrap();
        let settled = fixture.disk();
        assert!(valid_operation_state(&settled));
        assert_eq!(
            settled.persistent_forward_operations[APP][&id(9).namespace].operations[&9].close,
            Some(actual.clone())
        );
        fixture
            .service
            .set_local_public_key(fixture.account.clone())
            .await
            .unwrap();
        let recovered = receipt(fixture.close(id(9)).await);
        assert_eq!(recovered.phase, Phase::Closed);
        assert_eq!(recovered.close, Some(actual));
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &listener_id)
                .is_none()
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn saved_closed_before_release_is_reconciled_by_replay_and_retirement() {
    bounded(async {
        let fixture = Fixture::new().await;
        let mut owners = Vec::new();
        for sequence in [10, 11] {
            let opened = fixture.open(id(sequence)).await;
            let forward_id = opened.forward.unwrap().id;
            let actual = fixture
                .service
                .tcp_v2
                .listeners
                .close_retained(APP, &forward_id)
                .await
                .unwrap();
            assert!(confirmed_close(&actual));
            let forward = fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &forward_id)
                .unwrap();
            assert_eq!(forward.state, PersistentForwardState::Closed);
            // Reconstruct the durable completion-write/owner-release boundary
            // with the real joined outcome; no synthetic cleanup proof or
            // Registry ownership is inserted. The release step has not run.
            {
                let mut state = fixture.service.state.lock().await;
                let operation = state
                    .persistent_forward_operations
                    .get_mut(APP)
                    .unwrap()
                    .get_mut(&id(sequence).namespace)
                    .unwrap()
                    .operations
                    .get_mut(&sequence)
                    .unwrap();
                operation.phase = Phase::Closed;
                operation.forward = Some(forward);
                operation.close = Some(actual.clone());
                fixture.service.persist(&state).unwrap();
            }
            assert!(
                fixture
                    .service
                    .tcp_v2
                    .listeners
                    .get(APP, &forward_id)
                    .is_some()
            );
            owners.push((forward_id, actual));
        }
        let replay = receipt(fixture.close(id(10)).await);
        assert_eq!(replay.close.as_ref(), Some(&owners[0].1));
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &owners[0].0)
                .is_none()
        );
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &owners[1].0)
                .is_some()
        );
        assert!(matches!(
            fixture
                .service
                .handle(
                    APP,
                    Request::RetirePersistentTcpForwardOperationsThrough {
                        namespace: id(11).namespace,
                        through: 11,
                        expected_account: fixture.account.clone(),
                    }
                )
                .await,
            Response::Applied
        ));
        assert!(
            fixture
                .service
                .tcp_v2
                .listeners
                .get(APP, &owners[1].0)
                .is_none()
        );
        let disk = fixture.disk();
        let namespace = &disk.persistent_forward_operations[APP][&id(11).namespace];
        assert_eq!(namespace.retired_through, 11);
        assert!(namespace.operations.is_empty());
        error_is(fixture.close(id(11)).await, "operation_retired");
        fixture.stop().await;
    })
    .await;
}

fn udp_receipt(response: Response) -> TransportForwardOperationRecord {
    match response {
        Response::ForwardOperation(Some(record)) => record,
        Response::Error { code, .. } => panic!("UDP operation rejected: {code}"),
        _ => panic!("unexpected UDP operation response"),
    }
}
impl Fixture {
    fn udp_target(&self) -> Target {
        Target::AccountDevice {
            public_key: "ab".repeat(32),
            device_id: "ef".repeat(32),
        }
    }
    fn udp_request(&self, operation_id: SessionOperationId) -> Request {
        Request::OpenPersistentForwardOperation {
            operation_id,
            expected_account: self.account.clone(),
            target: self.udp_target(),
            tunnel_id: "owned-udp-endpoint".into(),
            local_port: 0,
            transport: TunnelTransport::Udp,
        }
    }
    async fn udp_open(&self, operation: SessionOperationId) -> TransportForwardOperationRecord {
        udp_receipt(self.service.handle(APP, self.udp_request(operation)).await)
    }
    async fn udp_close(&self, operation_id: SessionOperationId) -> TransportForwardOperationRecord {
        udp_receipt(
            self.service
                .handle(
                    APP,
                    Request::ClosePersistentForwardOperation {
                        operation_id,
                        expected_account: self.account.clone(),
                        transport: TunnelTransport::Udp,
                    },
                )
                .await,
        )
    }
    async fn reserve_child(&self, forward: &str, association: &str) -> UdpChildAuthority {
        self.service
            .reserve_udp_forward_child(
                APP,
                &self.account,
                &self.service.persistent_forward_instance,
                forward,
                association,
            )
            .await
            .unwrap()
    }
    async fn admit_child(&self, authority: &UdpChildAuthority) -> Response {
        self.service
            .open_session_idempotent_for_udp(
                APP,
                authority.operation_id.clone(),
                self.udp_target(),
                "centeral.tunnel.udp".into(),
                SessionTransport::Datagram,
                BTreeMap::from([("tunnel_id".into(), "owned-udp-endpoint".into())]),
                authority,
            )
            .await
    }
    async fn join_child(&self, authority: &UdpChildAuthority) -> Result<(), String> {
        self.service
            .join_udp_forward_child(
                APP,
                &self.account,
                &self.service.persistent_forward_instance,
                &authority.forward_id,
                &authority.operation_id,
            )
            .await
    }
}

#[test]
fn legacy_stored_tcp_json_is_unchanged_and_udp_tombstone_is_explicit() {
    let original = serde_json::json!({"account_public_key":"cd".repeat(32), "provider_instance":"provider", "request":null, "forward_id":null, "phase":"cancelled", "forward":null, "close":null, "error":null});
    let old: StoredOperation = serde_json::from_value(original.clone()).unwrap();
    assert_eq!(old.transport, TunnelTransport::Tcp);
    assert_eq!(serde_json::to_value(&old).unwrap(), original);
    let udp = StoredOperation::cancelled(&"cd".repeat(32), "provider", TunnelTransport::Udp);
    let value = serde_json::to_value(&udp).unwrap();
    assert_eq!(value["transport"], "udp");
    assert!(value.get("udp_close").is_none());
    assert!(udp.terminal());
}

#[tokio::test]
async fn udp_operation_replay_and_legacy_aliases_preserve_one_listener() {
    bounded(async {
        let fixture = Fixture::new_udp().await;
        let first = fixture.udp_open(id(1)).await;
        let second = fixture.udp_open(id(1)).await;
        assert_eq!(first.operation.forward, second.operation.forward);
        assert_eq!(second.transport, TunnelTransport::Udp);
        assert!(second.operation.close.is_none());
        assert_eq!(fixture.service.persistent_udp.list(APP).len(), 1);
        let before = serde_json::to_value(fixture.disk().persistent_forward_operations).unwrap();
        error_is(fixture.get(id(1)).await, "operation_mismatch");
        error_is(fixture.close(id(1)).await, "operation_mismatch");
        error_is(
            fixture
                .service
                .handle(APP, fixture.open_request(id(1)))
                .await,
            "operation_mismatch",
        );
        assert_eq!(
            serde_json::to_value(fixture.disk().persistent_forward_operations).unwrap(),
            before
        );
        let closed = fixture.udp_close(id(1)).await;
        assert_eq!(closed.operation.phase, Phase::Closed);
        assert!(closed.operation.close.is_none());
        assert!(closed.udp_close.as_ref().unwrap().is_locally_closed());
        let address = first.operation.forward.unwrap();
        let rebound = std::net::UdpSocket::bind((address.host.as_str(), address.port)).unwrap();
        drop(rebound);
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn mixed_transport_retirement_prevalidates_entire_prefix() {
    bounded(async {
        let fixture = Fixture::new().await;
        assert_eq!(receipt(fixture.close(id(1)).await).phase, Phase::Cancelled);
        assert_eq!(
            fixture.udp_close(id(2)).await.operation.phase,
            Phase::Cancelled
        );
        let before = serde_json::to_value(fixture.disk().persistent_forward_operations).unwrap();
        error_is(
            fixture
                .service
                .handle(
                    APP,
                    Request::RetirePersistentTcpForwardOperationsThrough {
                        namespace: id(1).namespace.clone(),
                        through: 2,
                        expected_account: fixture.account.clone(),
                    },
                )
                .await,
            "operation_mismatch",
        );
        assert_eq!(
            serde_json::to_value(fixture.disk().persistent_forward_operations).unwrap(),
            before
        );
        assert_eq!(
            fixture
                .service
                .handle(
                    APP,
                    Request::RetirePersistentForwardOperationsThrough {
                        namespace: id(1).namespace,
                        through: 2,
                        expected_account: fixture.account.clone()
                    }
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            fixture.disk().persistent_forward_operations[APP][&id(1).namespace].retired_through,
            2
        );
        error_is(
            fixture
                .service
                .handle(APP, fixture.udp_request(id(2)))
                .await,
            "operation_retired",
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn udp_child_admission_rechecks_original_owner_and_reserves_private_namespace() {
    bounded(async {
        let fixture = Fixture::new_udp().await;
        let opened = fixture.udp_open(id(1)).await;
        let forward = opened.operation.forward.unwrap().id;
        let authority = fixture.reserve_child(&forward, "owned-association").await;
        assert_eq!(
            fixture.disk().session_operations[APP][&authority.operation_id.namespace]
                .retired_through,
            0
        );
        assert!(
            fixture.disk().session_operations[APP][&authority.operation_id.namespace]
                .sessions
                .is_empty()
        );
        let request = Request::OpenSessionIdempotent {
            operation: authority.operation_id.clone(),
            target: fixture.udp_target(),
            protocol: "centeral.tunnel.udp".into(),
            transport: SessionTransport::Datagram,
            metadata: BTreeMap::from([("tunnel_id".into(), "owned-udp-endpoint".into())]),
        };
        error_is(
            fixture.service.handle(APP, request).await,
            "operation_reserved",
        );
        error_is(
            fixture
                .service
                .retire_session_operations_through(
                    APP,
                    authority.operation_id.namespace.clone(),
                    authority.operation_id.sequence,
                )
                .await,
            "operation_reserved",
        );
        let wrong = UdpChildAuthority {
            provider: "different-provider".into(),
            ..authority.clone()
        };
        error_is(fixture.admit_child(&wrong).await, "udp_owner_changed");
        {
            let mut state = fixture.service.state.lock().await;
            state.local_public_key = "aa".repeat(32);
            fixture.service.persist(&state).unwrap();
        }
        error_is(fixture.admit_child(&authority).await, "udp_owner_changed");
        assert!(fixture.service.state.lock().await.sessions.is_empty());
        {
            let mut state = fixture.service.state.lock().await;
            state.local_public_key = fixture.account.clone();
            fixture.service.persist(&state).unwrap();
        }
        // No admission was attempted by a retained Runner in this isolated
        // adapter test; exercise definitive no-session cleanup and receipt reuse.
        fixture
            .service
            .acknowledge_udp_child_close(APP, &authority, None, false)
            .await
            .unwrap();
        fixture.join_child(&authority).await.unwrap();
        assert_eq!(
            fixture.disk().session_operations[APP][&authority.operation_id.namespace]
                .retired_through,
            1
        );
        assert!(
            fixture
                .udp_close(id(1))
                .await
                .udp_close
                .unwrap()
                .is_locally_closed()
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn udp_child_rejected_identity_is_distinct_and_only_joined_prefix_retires() {
    bounded(async {
        let fixture = Fixture::new_udp().await;
        let forward = fixture.udp_open(id(1)).await.operation.forward.unwrap().id;
        let first = fixture.reserve_child(&forward, "first-association").await;
        let second = fixture.reserve_child(&forward, "second-association").await;
        let response = fixture.admit_child(&first).await;
        let Response::Session(session) = &response else {
            panic!("expected original child session");
        };
        fixture
            .service
            .finish_udp_child_admission(APP, &first, &response)
            .await
            .unwrap();
        assert!(
            fixture
                .service
                .acknowledge_udp_child_rejection(APP, &first, &session.id)
                .await
                .is_err()
        );
        assert!(fixture.join_child(&first).await.is_err());
        fixture
            .service
            .peer_accounts
            .write()
            .unwrap()
            .insert([0xef; 32], "ab".repeat(32));
        // Exercise the existing authenticated route-state reducer; this isolated
        // fixture does not claim network delivery or an actual worker join.
        fixture
            .service
            .handle_peer_frame(
                [0xef; 32],
                PeerFrame::SessionState {
                    app_id: APP.into(),
                    session_id: session.id.clone(),
                    status: SessionStatus::Rejected,
                },
            )
            .await;
        assert!(
            fixture
                .service
                .acknowledge_udp_child_rejection(APP, &first, "wrong-session")
                .await
                .is_err()
        );
        fixture
            .service
            .acknowledge_udp_child_rejection(APP, &first, &session.id)
            .await
            .unwrap();
        let disk = fixture.disk();
        assert_eq!(
            disk.sessions
                .iter()
                .find(|value| value.id == session.id)
                .unwrap()
                .status,
            SessionStatus::Rejected
        );
        assert_eq!(
            disk.session_operations[APP][&first.operation_id.namespace].retired_through,
            0
        );
        // A later completed child cannot jump over the first unjoined identity.
        fixture
            .service
            .acknowledge_udp_child_close(APP, &second, None, false)
            .await
            .unwrap();
        fixture.join_child(&second).await.unwrap();
        assert_eq!(
            fixture.disk().session_operations[APP][&first.operation_id.namespace].retired_through,
            0
        );
        fixture.join_child(&first).await.unwrap();
        assert_eq!(
            fixture.disk().session_operations[APP][&first.operation_id.namespace].retired_through,
            2
        );
        // A canceled completion observer may repeat this durable join receipt,
        // but it cannot reopen or change the old operation.
        fixture.join_child(&first).await.unwrap();
        let third = fixture.reserve_child(&forward, "third-association").await;
        assert_eq!(third.operation_id.namespace, first.operation_id.namespace);
        assert_eq!(third.operation_id.sequence, 3);
        fixture
            .service
            .acknowledge_udp_child_close(APP, &third, None, false)
            .await
            .unwrap();
        fixture.join_child(&third).await.unwrap();
        assert!(
            fixture
                .udp_close(id(1))
                .await
                .udp_close
                .unwrap()
                .is_locally_closed()
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn udp_child_join_persistence_failure_retains_exact_cleanup_and_prefix() {
    bounded(async {
        let fixture = Fixture::new_udp().await;
        let forward = fixture.udp_open(id(1)).await.operation.forward.unwrap().id;
        let authority = fixture
            .reserve_child(&forward, "persisted-association")
            .await;
        fixture
            .service
            .acknowledge_udp_child_close(APP, &authority, None, false)
            .await
            .unwrap();
        let before = serde_json::to_value(&fixture.disk().udp_forward_children).unwrap();
        let before_sessions = serde_json::to_value(&fixture.disk().session_operations).unwrap();
        let mut failure = PersistenceBlock::new(fixture.temporary.path());
        assert!(fixture.join_child(&authority).await.is_err());
        {
            let state = fixture.service.state.lock().await;
            assert_eq!(
                serde_json::to_value(&state.udp_forward_children).unwrap(),
                before
            );
            assert_eq!(
                serde_json::to_value(&state.session_operations).unwrap(),
                before_sessions
            );
        }
        failure.restore();
        fixture.join_child(&authority).await.unwrap();
        assert_eq!(
            fixture.disk().session_operations[APP][&authority.operation_id.namespace]
                .retired_through,
            1
        );
        assert!(
            fixture
                .udp_close(id(1))
                .await
                .udp_close
                .unwrap()
                .is_locally_closed()
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn udp_policy_settlement_preserves_replacement_account_operation() {
    bounded(async {
        let fixture = Fixture::new_udp().await;
        let opened = fixture.udp_open(id(1)).await;
        let forward = opened.operation.forward.unwrap();
        let principal = local_integration::LocalPackagePrincipal {
            package_name: APP.into(),
            uid: 10001,
            signer_sha256: vec!["55".repeat(32)],
        };
        {
            let mut state = fixture.service.state.lock().await;
            // Persist the exact principal binding in this isolated service
            // fixture; this does not claim Android UID/signature verification.
            let mut bindings = serde_json::to_value(&state.local_package_bindings).unwrap();
            bindings["persistent_operations"] =
                serde_json::json!({ (APP): { (id(1).namespace): principal } });
            state.local_package_bindings = serde_json::from_value(bindings).unwrap();
            assert!(state.local_package_bindings.valid());
            fixture.service.persist(&state).unwrap();
        }
        let before = serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap();
        let error = fixture
            .service
            .settle_package_udp_forwards(&principal, &"aa".repeat(32))
            .await
            .unwrap_err();
        error_is(*error, "account_changed");
        assert_eq!(
            serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap(),
            before
        );
        assert_eq!(
            fixture
                .service
                .persistent_udp
                .get(APP, &forward.id)
                .unwrap(),
            forward
        );
        assert!(
            fixture
                .service
                .persistent_udp
                .is_admitting(APP, &forward.id)
        );
        fixture
            .service
            .settle_package_udp_forwards(&principal, &fixture.account)
            .await
            .unwrap();
        assert!(
            fixture
                .service
                .persistent_udp
                .get(APP, &forward.id)
                .is_none()
        );
        assert_eq!(
            fixture.udp_close(id(1)).await.operation.phase,
            Phase::Closed
        );
        fixture.stop().await;
    })
    .await;
}

#[tokio::test]
async fn udp_protocol_declaration_precedes_intent_and_bind_without_gating_cleanup() {
    bounded(async {
        let fixture = Fixture::new().await;
        let exact_error =
            |response: Response, expected_code: &str, expected_message: &str| match response {
                Response::Error { code, message } => {
                    assert_eq!(code, expected_code);
                    assert_eq!(message, expected_message);
                }
                _ => panic!("expected exact operation rejection"),
            };
        for transport in [TunnelTransport::Tcp, TunnelTransport::Udp] {
            let label = if transport == TunnelTransport::Tcp {
                "persistent TCP"
            } else {
                "persistent forward"
            };
            exact_error(
                fixture
                    .service
                    .handle(
                        APP,
                        Request::OpenPersistentForwardOperation {
                            operation_id: id(0),
                            expected_account: fixture.account.clone(),
                            target: fixture.udp_target(),
                            tunnel_id: "owned-udp-endpoint".into(),
                            local_port: 0,
                            transport,
                        },
                    )
                    .await,
                "operation_id",
                &format!("invalid {label} operation or request"),
            );
            for request in [
                Request::GetPersistentForwardOperation {
                    operation_id: id(0),
                    expected_account: fixture.account.clone(),
                    transport,
                },
                Request::ClosePersistentForwardOperation {
                    operation_id: id(0),
                    expected_account: fixture.account.clone(),
                    transport,
                },
            ] {
                exact_error(
                    fixture.service.handle(APP, request).await,
                    "operation_id",
                    &format!("invalid {label} operation identity"),
                );
            }
        }
        let before = serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap();
        error_is(
            fixture
                .service
                .handle(APP, fixture.udp_request(id(1)))
                .await,
            "application_protocol",
        );
        assert_eq!(
            serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap(),
            before
        );
        assert!(fixture.disk().udp_forward_children.is_empty());
        assert!(fixture.disk().session_operations.is_empty());
        assert!(fixture.service.persistent_udp.list(APP).is_empty());

        // An original saved Pending intent is not permission to bind after its
        // protocol declaration was withdrawn. Its cleanup identity stays intact.
        {
            let mut state = fixture.service.state.lock().await;
            let pending = StoredOperation {
                transport: TunnelTransport::Udp,
                udp_close: None,
                account_public_key: fixture.account.clone(),
                provider_instance: fixture.service.persistent_forward_instance.clone(),
                request: Some(PersistentForwardOperationRequest {
                    target: fixture.udp_target(),
                    tunnel_id: "owned-udp-endpoint".into(),
                    local_port: 0,
                }),
                forward_id: Some(new_id()),
                phase: Phase::Pending,
                forward: None,
                close: None,
                error: None,
            };
            put(&mut state, APP, &id(2), pending);
            fixture.service.persist(&state).unwrap();
        }
        let pending_before =
            serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap();
        error_is(
            fixture
                .service
                .handle(APP, fixture.udp_request(id(2)))
                .await,
            "application_protocol",
        );
        assert_eq!(
            serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap(),
            pending_before
        );
        assert!(fixture.service.persistent_udp.list(APP).is_empty());
        assert_eq!(
            fixture.udp_close(id(2)).await.operation.phase,
            Phase::Cancelled
        );
        exact_error(
            fixture
                .service
                .handle(APP, fixture.udp_request(id(2)))
                .await,
            "operation_cancelled",
            "persistent forward operation was cancelled before admission",
        );

        assert!(matches!(
            fixture
                .service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned operation fixture".into(),
                        protocols: vec![
                            "owned.persistent.operations".into(),
                            "centeral.tunnel.udp".into()
                        ],
                    })
                )
                .await,
            Response::App(_)
        ));
        let opened = fixture.udp_open(id(1)).await;
        assert_eq!(opened.operation.phase, Phase::Open);
        let forward = opened.operation.forward.unwrap();
        assert!(
            fixture
                .service
                .persistent_udp
                .is_admitting(APP, &forward.id)
        );
        let child_state_before =
            serde_json::to_value(&fixture.disk().udp_forward_children).unwrap();

        assert!(matches!(
            fixture
                .service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned operation fixture".into(),
                        protocols: vec!["owned.persistent.operations".into()],
                    })
                )
                .await,
            Response::App(_)
        ));
        // RegisterApp withdrew the protocol while the real original listener
        // was still open. Exercise child admission directly without creating a
        // worker or pretending this listener-only fixture carried peer traffic.
        assert!(
            !fixture
                .service
                .persistent_udp
                .is_admitting(APP, &forward.id)
        );
        assert!(
            fixture
                .service
                .reserve_udp_forward_child(
                    APP,
                    &fixture.account,
                    &fixture.service.persistent_forward_instance,
                    &forward.id,
                    "withdrawn-association",
                )
                .await
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(&fixture.disk().udp_forward_children).unwrap(),
            child_state_before
        );
        assert!(fixture.disk().session_operations.is_empty());
        let withdrawn_before =
            serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap();
        error_is(
            fixture
                .service
                .handle(APP, fixture.udp_request(id(3)))
                .await,
            "application_protocol",
        );
        assert_eq!(
            serde_json::to_value(&fixture.disk().persistent_forward_operations).unwrap(),
            withdrawn_before
        );
        let closed = fixture.udp_close(id(1)).await;
        assert_eq!(closed.operation.phase, Phase::Closed);
        assert!(closed.udp_close.as_ref().unwrap().is_locally_closed());
        let rebound = std::net::UdpSocket::bind((forward.host.as_str(), forward.port)).unwrap();
        drop(rebound);

        // A capability declaration controls new admission, not saved Get/Close
        // or the original terminal Open replay after the listener is released.
        let observed = udp_receipt(
            fixture
                .service
                .handle(
                    APP,
                    Request::GetPersistentForwardOperation {
                        operation_id: id(1),
                        expected_account: fixture.account.clone(),
                        transport: TunnelTransport::Udp,
                    },
                )
                .await,
        );
        assert_eq!(observed, closed);
        assert_eq!(fixture.udp_close(id(1)).await, closed);
        assert_eq!(
            udp_receipt(
                fixture
                    .service
                    .handle(APP, fixture.udp_request(id(1)))
                    .await
            ),
            closed
        );
        assert!(fixture.service.persistent_udp.list(APP).is_empty());
        fixture.stop().await;
    })
    .await;
}
