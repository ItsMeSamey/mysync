// Private regression candidate; include as the tests module of service/session_operation.rs.
// Exercises the real Provider handler and durable registry without a network backend.
use super::*;
use centeral_sdk::protocol::{AppRegistration, SessionOperationId};
use std::collections::BTreeMap;

const TEST_APP: &str = "session-operation.fixture";
const OTHER_APP: &str = "session-operation.other";
const TEST_NAMESPACE: &str = "a1000000000000000000000000000001";
const OTHER_NAMESPACE: &str = "b2000000000000000000000000000002";

// These fixtures use open(), not a started ServiceRuntime: no network or IPC
// producer exists. Retire every owned task set and await the actual storage
// worker completion before a test reopens the same durable directory.
async fn shutdown_fixture(service: CenteralService) {
    assert!(service.network.is_none());
    service.controlled.stop();
    service.relay_tasks.close();
    service.pairing_invite_tasks.close();
    service.controlled.join().await;
    service.relay_tasks.shutdown().await;
    service.pairing_invite_tasks.shutdown().await;
    service
        .backends
        .shutdown()
        .await
        .expect("fixture storage worker shutdown");
    assert!(service.incoming_tunnel_tasks.lock().await.is_empty());
    assert!(service.local_forwards.lock().await.is_empty());
    assert!(service.tunnel_inputs.lock().await.is_empty());
    assert!(service.tunnel_status.lock().await.is_empty());
}

async fn fixture() -> (tempfile::TempDir, CenteralService) {
    let temp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    for app in [TEST_APP, OTHER_APP] {
        assert!(matches!(
            service
                .handle(
                    app,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned session operation fixture".into(),
                        protocols: vec!["fixture.echo".into()],
                    })
                )
                .await,
            Response::App(_)
        ));
    }
    {
        let mut state = service.state.lock().await;
        for public_key in ["11".repeat(32), "22".repeat(32)] {
            state.people.push(AccountRecord {
                public_key,
                display_name: Some("Owned offline counterpart".into()),
                status: ConnectionStatus::Connected,
                connected_at: Some(1),
            });
        }
        service.persist(&state).unwrap();
    }
    assert!(service.network.is_none());
    (temp, service)
}

fn operation(namespace: &str, sequence: u64) -> SessionOperationId {
    SessionOperationId {
        namespace: namespace.into(),
        sequence,
    }
}

fn open_request(operation: SessionOperationId) -> Request {
    Request::OpenSessionIdempotent {
        operation,
        target: Target::Account {
            public_key: "11".repeat(32),
        },
        protocol: "fixture.echo".into(),
        transport: SessionTransport::ReliableStream,
        metadata: BTreeMap::from([("label".into(), "owned fixture".into())]),
    }
}

fn session(response: Response) -> SessionRecord {
    match response {
        Response::Session(session) => session,
        _ => panic!("expected a session response"),
    }
}

fn error_code(response: Response, expected: &str) {
    assert!(matches!(response, Response::Error { code, .. } if code == expected));
}

async fn assert_admission_state_equal(service: &CenteralService, before: &ServiceState) {
    let after = service.state.lock().await;
    assert_eq!(
        serde_json::to_value(&*after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert_eq!(after.event_bytes, before.event_bytes);
    assert_eq!(after.event_total_bytes, before.event_total_bytes);
}

fn block_registry(temp: &tempfile::TempDir) -> (std::path::PathBuf, Vec<u8>) {
    let registry = state_path(temp.path());
    let retained = registry.with_extension("operation-fixture-retained");
    let bytes = std::fs::read(&registry).unwrap();
    std::fs::rename(&registry, &retained).unwrap();
    std::fs::create_dir(&registry).unwrap();
    (retained, bytes)
}

fn restore_registry(temp: &tempfile::TempDir, retained: std::path::PathBuf, bytes: &[u8]) {
    let registry = state_path(temp.path());
    assert_eq!(std::fs::read(&retained).unwrap(), bytes);
    std::fs::remove_dir(&registry).unwrap();
    std::fs::rename(retained, registry).unwrap();
}

async fn close(service: &CenteralService, app: &str, session: &SessionRecord) {
    assert_eq!(
        service
            .handle(
                app,
                Request::CloseSession {
                    session_id: session.id.clone()
                }
            )
            .await,
        Response::Applied
    );
}

#[tokio::test]
async fn concurrent_identical_admission_returns_one_persisted_session() {
    let (_temp, service) = fixture().await;
    let op = operation(TEST_NAMESPACE, 1);
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::GetSessionOperation {
                    operation: op.clone()
                }
            )
            .await,
        Response::SessionOperation(None)
    );
    let barrier = tokio::sync::Barrier::new(2);
    let (first, second) = tokio::join!(
        async {
            barrier.wait().await;
            service.handle(TEST_APP, open_request(op.clone())).await
        },
        async {
            barrier.wait().await;
            service.handle(TEST_APP, open_request(op.clone())).await
        },
    );
    let first = session(first);
    let second = session(second);
    assert_eq!(first, second);
    {
        let state = service.state.lock().await;
        assert_eq!(
            state
                .sessions
                .iter()
                .filter(|item| item.owner_app == TEST_APP)
                .count(),
            1
        );
        assert_eq!(
            state.session_operations[TEST_APP][TEST_NAMESPACE].sessions[&1],
            first.id
        );
        assert_eq!(state.session_routes.len(), 1);
    }
    assert_eq!(
        service
            .handle(TEST_APP, Request::GetSessionOperation { operation: op })
            .await,
        Response::SessionOperation(Some(first))
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn immutable_mismatches_preserve_state_and_operation_lookup_is_app_scoped() {
    let (_temp, service) = fixture().await;
    let op = operation(TEST_NAMESPACE, 7);
    let first = session(service.handle(TEST_APP, open_request(op.clone())).await);
    let before = service.state.lock().await.clone();
    for changed in 0..4 {
        let mut request = open_request(op.clone());
        if let Request::OpenSessionIdempotent {
            target,
            protocol,
            transport,
            metadata,
            ..
        } = &mut request
        {
            match changed {
                0 => {
                    *target = Target::Account {
                        public_key: "22".repeat(32),
                    }
                }
                1 => *protocol = "fixture.other".into(),
                2 => *transport = SessionTransport::Datagram,
                3 => {
                    metadata.insert("label".into(), "changed".into());
                }
                _ => unreachable!(),
            }
        }
        error_code(
            service.handle(TEST_APP, request).await,
            "operation_mismatch",
        );
        assert_admission_state_equal(&service, &before).await;
    }
    assert_eq!(
        service
            .handle(
                OTHER_APP,
                Request::GetSessionOperation {
                    operation: op.clone()
                }
            )
            .await,
        Response::SessionOperation(None)
    );
    let other = session(service.handle(OTHER_APP, open_request(op.clone())).await);
    assert_ne!(first.id, other.id);
    assert_eq!(other.owner_app, OTHER_APP);
    assert_eq!(
        service
            .handle(TEST_APP, Request::GetSessionOperation { operation: op })
            .await,
        Response::SessionOperation(Some(first))
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn lost_response_reopen_returns_original_session_and_current_terminal_status() {
    let (temp, service) = fixture().await;
    let op = operation(TEST_NAMESPACE, 3);
    // The fixture discards the reply for the caller, while retaining its ID only as an oracle.
    let persisted = session(service.handle(TEST_APP, open_request(op.clone())).await);
    shutdown_fixture(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert_eq!(
        session(reopened.handle(TEST_APP, open_request(op.clone())).await),
        persisted
    );
    close(&reopened, TEST_APP, &persisted).await;
    let terminal = session(reopened.handle(TEST_APP, open_request(op.clone())).await);
    assert_eq!(terminal.id, persisted.id);
    assert_eq!(terminal.status, SessionStatus::Closed);
    shutdown_fixture(reopened).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert_eq!(
        reopened
            .handle(TEST_APP, Request::GetSessionOperation { operation: op })
            .await,
        Response::SessionOperation(Some(terminal))
    );
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn failed_admission_persist_restores_receipt_session_route_and_events() {
    let (temp, service) = fixture().await;
    let before = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    let op = operation(TEST_NAMESPACE, 1);
    error_code(
        service.handle(TEST_APP, open_request(op.clone())).await,
        "storage",
    );
    assert_admission_state_equal(&service, &before).await;
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::GetSessionOperation {
                    operation: op.clone()
                }
            )
            .await,
        Response::SessionOperation(None)
    );
    restore_registry(&temp, retained, &bytes);
    let admitted = session(service.handle(TEST_APP, open_request(op)).await);
    assert_eq!(admitted.status, SessionStatus::Requested);
    assert_eq!(
        service.state.lock().await.sessions.len(),
        before.sessions.len() + 1
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn retirement_waits_for_terminal_and_failed_persist_preserves_pins() {
    let (temp, service) = fixture().await;
    let op = operation(TEST_NAMESPACE, 2);
    let admitted = session(service.handle(TEST_APP, open_request(op.clone())).await);
    let before = service.state.lock().await.clone();
    error_code(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 10,
                },
            )
            .await,
        "operation_active",
    );
    assert_admission_state_equal(&service, &before).await;
    close(&service, TEST_APP, &admitted).await;
    let terminal = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    error_code(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 10,
                },
            )
            .await,
        "storage",
    );
    assert_admission_state_equal(&service, &terminal).await;
    restore_registry(&temp, retained, &bytes);
    for through in [10, 10, 3] {
        assert_eq!(
            service
                .handle(
                    TEST_APP,
                    Request::RetireSessionOperationsThrough {
                        namespace: TEST_NAMESPACE.into(),
                        through,
                    }
                )
                .await,
            Response::Applied
        );
    }
    {
        let state = service.state.lock().await;
        let namespace = &state.session_operations[TEST_APP][TEST_NAMESPACE];
        assert_eq!(namespace.retired_through, 10);
        assert!(namespace.sessions.is_empty());
        assert!(state.sessions.iter().any(|entry| entry.id == admitted.id));
    }
    // Both the known operation and never-used holes belong to the retired prefix.
    for sequence in [1, 2, 9, 10] {
        let retired = operation(TEST_NAMESPACE, sequence);
        error_code(
            service
                .handle(TEST_APP, open_request(retired.clone()))
                .await,
            "operation_retired",
        );
        error_code(
            service
                .handle(
                    TEST_APP,
                    Request::GetSessionOperation { operation: retired },
                )
                .await,
            "operation_retired",
        );
    }
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn unseen_retirement_survives_restart_and_application_reregistration() {
    let (temp, service) = fixture().await;
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: OTHER_NAMESPACE.into(),
                    through: 19,
                }
            )
            .await,
        Response::Applied
    );
    assert_eq!(
        service.handle(TEST_APP, Request::UnregisterApp).await,
        Response::Applied
    );
    shutdown_fixture(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert!(matches!(
        reopened
            .handle(
                TEST_APP,
                Request::RegisterApp(AppRegistration {
                    display_name: "Re-registered owned fixture".into(),
                    protocols: Vec::new(),
                })
            )
            .await,
        Response::App(_)
    ));
    let retired = operation(OTHER_NAMESPACE, 19);
    error_code(
        reopened
            .handle(TEST_APP, open_request(retired.clone()))
            .await,
        "operation_retired",
    );
    error_code(
        reopened
            .handle(
                TEST_APP,
                Request::GetSessionOperation { operation: retired },
            )
            .await,
        "operation_retired",
    );
    let next = session(
        reopened
            .handle(TEST_APP, open_request(operation(OTHER_NAMESPACE, 20)))
            .await,
    );
    assert_eq!(next.status, SessionStatus::Requested);
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn concurrent_admission_and_retirement_have_one_durable_order() {
    let (_temp, service) = fixture().await;
    let op = operation(TEST_NAMESPACE, 1);
    let barrier = tokio::sync::Barrier::new(2);
    let (opened, retired) = tokio::join!(
        async {
            barrier.wait().await;
            service.handle(TEST_APP, open_request(op.clone())).await
        },
        async {
            barrier.wait().await;
            service
                .handle(
                    TEST_APP,
                    Request::RetireSessionOperationsThrough {
                        namespace: TEST_NAMESPACE.into(),
                        through: 1,
                    },
                )
                .await
        },
    );
    match opened {
        Response::Session(admitted) => {
            error_code(retired, "operation_active");
            assert_eq!(
                service
                    .handle(TEST_APP, Request::GetSessionOperation { operation: op })
                    .await,
                Response::SessionOperation(Some(admitted.clone()))
            );
            let state = service.state.lock().await;
            let namespace = &state.session_operations[TEST_APP][TEST_NAMESPACE];
            assert_eq!(namespace.retired_through, 0);
            assert_eq!(namespace.sessions[&1], admitted.id);
        }
        Response::Error { code, .. } => {
            assert_eq!(code, "operation_retired");
            assert_eq!(retired, Response::Applied);
            let state = service.state.lock().await;
            let namespace = &state.session_operations[TEST_APP][TEST_NAMESPACE];
            assert_eq!(namespace.retired_through, 1);
            assert!(namespace.sessions.is_empty());
            assert!(state.sessions.is_empty());
        }
        _ => panic!("unexpected concurrent admission result"),
    }
    shutdown_fixture(service).await;
}

async fn wait_for_dispatch(hook: &DispatchTestHook) {
    tokio::time::timeout(std::time::Duration::from_secs(2), hook.reached.notified())
        .await
        .expect("owned admission did not reach dispatch hook");
}

#[tokio::test]
async fn persisted_dispatch_blocks_close_and_retirement_without_blocking_query() {
    let (_temp, mut service) = fixture().await;
    let hook = Arc::new(DispatchTestHook::default());
    service.session_operation_dispatch_test_hook = Some(hook.clone());
    let opening_service = service.clone();
    service.session_operation_dispatch_test_hook = None;
    let op = operation(TEST_NAMESPACE, 1);
    let opening_op = op.clone();
    let mut opening = tokio::spawn(async move {
        opening_service
            .handle(TEST_APP, open_request(opening_op))
            .await
    });
    wait_for_dispatch(&hook).await;
    let queried = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service.handle(
            TEST_APP,
            Request::GetSessionOperation {
                operation: op.clone(),
            },
        ),
    )
    .await
    .expect("dispatch gate must not hold the state mutex");
    let Response::SessionOperation(Some(queued)) = queried else {
        panic!("dispatch hook must follow durable operation admission");
    };
    let (close_started, close_seen) = tokio::sync::oneshot::channel();
    let closing_service = service.clone();
    let session_id = queued.id.clone();
    let mut closing = tokio::spawn(async move {
        close_started.send(()).unwrap();
        closing_service
            .handle(TEST_APP, Request::CloseSession { session_id })
            .await
    });
    let (retire_started, retire_seen) = tokio::sync::oneshot::channel();
    let retiring_service = service.clone();
    let mut retiring = tokio::spawn(async move {
        retire_started.send(()).unwrap();
        retiring_service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                },
            )
            .await
    });
    close_seen.await.unwrap();
    retire_seen.await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), &mut closing)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), &mut retiring)
            .await
            .is_err()
    );
    hook.release.notify_one();
    let admitted = session(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut opening)
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(admitted.id, queued.id);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut closing)
            .await
            .unwrap()
            .unwrap(),
        Response::Applied
    );
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut retiring)
        .await
        .unwrap()
        .unwrap()
    {
        Response::Applied => {}
        response => error_code(response, "operation_active"),
    }
    // If retirement acquired the app gate before Close, its known rejection is
    // retryable now that Close has completed; the earlier Open is never replayed.
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                }
            )
            .await,
        Response::Applied
    );
    error_code(
        service.handle(TEST_APP, open_request(op)).await,
        "operation_retired",
    );
    assert_eq!(service.state.lock().await.sessions.len(), 1);
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn persisted_dispatch_orders_application_unregister_after_admission() {
    let (_temp, mut service) = fixture().await;
    let hook = Arc::new(DispatchTestHook::default());
    service.session_operation_dispatch_test_hook = Some(hook.clone());
    let opening_service = service.clone();
    service.session_operation_dispatch_test_hook = None;
    let op = operation(TEST_NAMESPACE, 1);
    let opening_op = op.clone();
    let mut opening = tokio::spawn(async move {
        opening_service
            .handle(TEST_APP, open_request(opening_op))
            .await
    });
    wait_for_dispatch(&hook).await;
    let unregistering_service = service.clone();
    let (started, seen) = tokio::sync::oneshot::channel();
    let mut unregistering = tokio::spawn(async move {
        started.send(()).unwrap();
        unregistering_service
            .handle(TEST_APP, Request::UnregisterApp)
            .await
    });
    seen.await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), &mut unregistering)
            .await
            .is_err()
    );
    hook.release.notify_one();
    let admitted = session(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut opening)
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut unregistering)
            .await
            .unwrap()
            .unwrap(),
        Response::Applied
    );
    let Response::SessionOperation(Some(closed)) = service
        .handle(
            TEST_APP,
            Request::GetSessionOperation {
                operation: op.clone(),
            },
        )
        .await
    else {
        panic!("unregister must retain the operation receipt");
    };
    assert_eq!(closed.id, admitted.id);
    assert_eq!(closed.status, SessionStatus::Closed);
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                }
            )
            .await,
        Response::Applied
    );
    error_code(
        service.handle(TEST_APP, open_request(op)).await,
        "operation_retired",
    );
    assert_eq!(service.state.lock().await.sessions.len(), 1);
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn cancelling_a_dispatch_gate_waiter_does_not_strand_later_operations() {
    let (_temp, mut service) = fixture().await;
    let hook = Arc::new(DispatchTestHook::default());
    service.session_operation_dispatch_test_hook = Some(hook.clone());
    let opening_service = service.clone();
    service.session_operation_dispatch_test_hook = None;
    let mut opening = tokio::spawn(async move {
        opening_service
            .handle(TEST_APP, open_request(operation(TEST_NAMESPACE, 1)))
            .await
    });
    wait_for_dispatch(&hook).await;
    let waiting_service = service.clone();
    let (started, seen) = tokio::sync::oneshot::channel();
    let mut waiting = tokio::spawn(async move {
        started.send(()).unwrap();
        waiting_service
            .handle(TEST_APP, open_request(operation(TEST_NAMESPACE, 2)))
            .await
    });
    seen.await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), &mut waiting)
            .await
            .is_err()
    );
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::GetSessionOperation {
                    operation: operation(TEST_NAMESPACE, 2)
                }
            )
            .await,
        Response::SessionOperation(None)
    );
    hook.release.notify_one();
    let first = session(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut opening)
            .await
            .unwrap()
            .unwrap(),
    );
    let second = session(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            service.handle(TEST_APP, open_request(operation(TEST_NAMESPACE, 2))),
        )
        .await
        .unwrap(),
    );
    assert_ne!(first.id, second.id);
    assert_eq!(service.state.lock().await.sessions.len(), 2);
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn cancelling_owner_inside_scoped_dispatch_releases_gate_without_late_continuation() {
    let (_temp, mut service) = fixture().await;
    let hook = Arc::new(DispatchTestHook {
        pause_dispatch: true,
        ..DispatchTestHook::default()
    });
    service.session_operation_dispatch_test_hook = Some(hook.clone());
    let opening_service = service.clone();
    service.session_operation_dispatch_test_hook = None;
    let op = operation(TEST_NAMESPACE, 1);
    let opening_op = op.clone();
    let opening = tokio::spawn(async move {
        opening_service
            .handle(TEST_APP, open_request(opening_op))
            .await
    });
    wait_for_dispatch(&hook).await;
    hook.release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        hook.dispatch_reached.notified(),
    )
    .await
    .expect("admission did not enter its scoped dispatcher");
    let queried = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service.handle(
            TEST_APP,
            Request::GetSessionOperation {
                operation: op.clone(),
            },
        ),
    )
    .await
    .unwrap();
    let Response::SessionOperation(Some(persisted)) = queried else {
        panic!("admission must be persisted before entering the scoped dispatcher");
    };
    assert_eq!(persisted.status, SessionStatus::Requested);
    assert_eq!(
        hook.dispatch_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        hook.dispatch_continued
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    // The actual owner is suspended inside its scoped dispatcher. This is an
    // offline cancellation observation, not a queued or delivered wire frame.
    opening.abort();
    assert!(opening.await.unwrap_err().is_cancelled());
    // Releasing the old inner hook after join cannot resurrect cancelled work.
    hook.dispatch_release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        close(&service, TEST_APP, &persisted),
    )
    .await
    .expect("cancelled admission retained the application dispatch gate");
    let terminal = session(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            service.handle(TEST_APP, open_request(op)),
        )
        .await
        .unwrap(),
    );
    assert_eq!(terminal.id, persisted.id);
    assert_eq!(terminal.status, SessionStatus::Closed);
    assert_eq!(service.state.lock().await.sessions.len(), 1);
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            service.handle(TEST_APP, Request::UnregisterApp),
        )
        .await
        .unwrap(),
        Response::Applied
    );
    assert_eq!(
        hook.dispatch_attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        hook.dispatch_continued
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    shutdown_fixture(service).await;
}

#[test]
fn capacity_pruning_preserves_operation_pins_in_single_and_multiple_eviction_branches() {
    for extra in [0, 1] {
        let mut state = ServiceState {
            sessions: (0..MAX_DURABLE_SESSIONS + extra)
                .map(|index| SessionRecord {
                    id: format!("capacity-{index}"),
                    owner_app: TEST_APP.into(),
                    target: Target::Account {
                        public_key: "11".repeat(32),
                    },
                    protocol: "fixture.echo".into(),
                    transport: SessionTransport::ReliableStream,
                    status: if index <= 2 {
                        SessionStatus::Closed
                    } else {
                        SessionStatus::Open
                    },
                    metadata: BTreeMap::new(),
                    created_at: index as u64,
                })
                .collect(),
            ..ServiceState::default()
        };
        for index in 0..=2 {
            state
                .session_routes
                .insert(format!("capacity-{index}"), Vec::new());
        }
        state
            .session_operations
            .entry(TEST_APP.into())
            .or_default()
            .insert(
                TEST_NAMESPACE.into(),
                SessionOperationNamespace {
                    retired_through: 0,
                    sessions: BTreeMap::from([(1, "capacity-0".into())]),
                    native_read_owner:false,
                },
            );
        let before = serde_json::to_value(&state).unwrap();
        let rollback = CenteralService::ensure_session_capacity(&mut state).unwrap();
        assert_eq!(state.sessions.len(), MAX_DURABLE_SESSIONS - 1);
        assert!(
            state
                .sessions
                .iter()
                .any(|session| session.id == "capacity-0")
        );
        assert!(state.session_routes.contains_key("capacity-0"));
        for removed in 1..=extra + 1 {
            assert!(
                !state
                    .sessions
                    .iter()
                    .any(|session| session.id == format!("capacity-{removed}"))
            );
        }
        assert!(valid_operation_state(&state));
        restore_session_capacity(&mut state, rollback);
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }
}

#[tokio::test]
async fn namespace_budget_retains_watermarks_and_allows_reuse_of_an_existing_namespace() {
    let (_temp, service) = fixture().await;
    for index in 0..MAX_APPLICATION_OPERATION_NAMESPACES {
        assert_eq!(
            service
                .handle(
                    TEST_APP,
                    Request::RetireSessionOperationsThrough {
                        namespace: format!("{index:032x}"),
                        through: 1,
                    }
                )
                .await,
            Response::Applied
        );
    }
    let before = service.state.lock().await.clone();
    error_code(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                },
            )
            .await,
        "operation_limit",
    );
    error_code(
        service
            .handle(TEST_APP, open_request(operation(TEST_NAMESPACE, 2)))
            .await,
        "operation_limit",
    );
    assert_admission_state_equal(&service, &before).await;
    let reused = session(
        service
            .handle(TEST_APP, open_request(operation(&format!("{:032x}", 0), 2)))
            .await,
    );
    assert_eq!(reused.status, SessionStatus::Requested);
    assert_eq!(
        service
            .handle(
                OTHER_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                }
            )
            .await,
        Response::Applied
    );
    assert_eq!(
        service.state.lock().await.session_operations[TEST_APP].len(),
        MAX_APPLICATION_OPERATION_NAMESPACES
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn persisted_operation_index_rejects_wrong_owner_duplicates_and_invalid_routes() {
    let (temp, service) = fixture().await;
    let admitted = session(
        service
            .handle(TEST_APP, open_request(operation(TEST_NAMESPACE, 1)))
            .await,
    );
    let before = service.state.lock().await.clone();
    shutdown_fixture(service).await;
    for variant in 0..7 {
        let mut candidate = before.clone();
        match variant {
            0 => candidate.sessions[0].owner_app = OTHER_APP.into(),
            1 => {
                candidate
                    .session_operations
                    .get_mut(TEST_APP)
                    .unwrap()
                    .get_mut(TEST_NAMESPACE)
                    .unwrap()
                    .sessions
                    .insert(2, admitted.id.clone());
            }
            2 => {
                candidate
                    .session_operations
                    .get_mut(TEST_APP)
                    .unwrap()
                    .get_mut(TEST_NAMESPACE)
                    .unwrap()
                    .sessions
                    .insert(0, admitted.id.clone());
            }
            3 => {
                candidate
                    .session_operations
                    .get_mut(TEST_APP)
                    .unwrap()
                    .get_mut(TEST_NAMESPACE)
                    .unwrap()
                    .retired_through = 1
            }
            4 => {
                candidate.session_routes.remove(&admitted.id);
            }
            5 => {
                candidate.session_routes.get_mut(&admitted.id).unwrap()[0].initiated_by_local =
                    false
            }
            6 => {
                candidate.sessions.clear();
            }
            _ => unreachable!(),
        }
        persist_state(temp.path(), &candidate, None).unwrap();
        match CenteralService::open(temp.path().to_path_buf()) {
            Err(_) => {}
            Ok(unexpected) => {
                shutdown_fixture(unexpected).await;
                panic!("malformed operation index was loaded");
            }
        }
    }
    persist_state(temp.path(), &before, None).unwrap();
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert_eq!(
        reopened
            .handle(
                TEST_APP,
                Request::GetSessionOperation {
                    operation: operation(TEST_NAMESPACE, 1)
                }
            )
            .await,
        Response::SessionOperation(Some(admitted))
    );
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn indexed_outgoing_reject_preserves_state_until_close_then_retirement() {
    let (_temp, service) = fixture().await;
    let op = operation(TEST_NAMESPACE, 1);
    let admitted = session(service.handle(TEST_APP, open_request(op.clone())).await);
    let before = service.state.lock().await.clone();
    error_code(
        service
            .handle(
                TEST_APP,
                Request::RejectSession {
                    session_id: admitted.id.clone(),
                },
            )
            .await,
        "session_transition",
    );
    assert_admission_state_equal(&service, &before).await;
    close(&service, TEST_APP, &admitted).await;
    {
        let state = service.state.lock().await;
        let current = state
            .sessions
            .iter()
            .find(|record| record.id == admitted.id)
            .unwrap();
        assert_eq!(current.status, SessionStatus::Closed);
        let routes = &state.session_routes[&admitted.id];
        assert!(!routes.is_empty());
        assert!(routes.iter().all(|route| matches!(
            route.status,
            SessionStatus::Closed | SessionStatus::Rejected
        )));
        assert!(!service.operation_request_peer_is_current(&state, current, [0x11; 32]));
    }
    assert_eq!(
        service
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                }
            )
            .await,
        Response::Applied
    );
    error_code(
        service.handle(TEST_APP, open_request(op)).await,
        "operation_retired",
    );
    assert_eq!(service.state.lock().await.sessions.len(), 1);
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn restored_terminal_aggregate_with_requested_route_cannot_retire_its_receipt() {
    let (temp, service) = fixture().await;
    let admitted = session(
        service
            .handle(TEST_APP, open_request(operation(TEST_NAMESPACE, 1)))
            .await,
    );
    {
        let mut state = service.state.lock().await;
        state
            .sessions
            .iter_mut()
            .find(|record| record.id == admitted.id)
            .unwrap()
            .status = SessionStatus::Rejected;
        assert!(
            state.session_routes[&admitted.id]
                .iter()
                .any(|route| route.status == SessionStatus::Requested)
        );
        service.persist(&state).unwrap();
    }
    shutdown_fixture(service).await;
    let restored = CenteralService::open(temp.path().to_path_buf()).unwrap();
    let before = restored.state.lock().await.clone();
    let registry_before = std::fs::read(state_path(temp.path())).unwrap();
    error_code(
        restored
            .handle(
                TEST_APP,
                Request::RetireSessionOperationsThrough {
                    namespace: TEST_NAMESPACE.into(),
                    through: 1,
                },
            )
            .await,
        "operation_active",
    );
    assert_admission_state_equal(&restored, &before).await;
    assert_eq!(
        std::fs::read(state_path(temp.path())).unwrap(),
        registry_before
    );
    assert_eq!(
        restored.state.lock().await.session_operations[TEST_APP][TEST_NAMESPACE].sessions[&1],
        admitted.id
    );
    shutdown_fixture(restored).await;
}

#[tokio::test]
async fn first_group_acceptance_keeps_the_other_requested_route_dispatch_eligible() {
    let (_temp, service) = fixture().await;
    {
        let mut state = service.state.lock().await;
        state.local_public_key = "33".repeat(32);
        service.persist(&state).unwrap();
    }
    let Response::Group(group) = service
        .handle(
            TEST_APP,
            Request::CreateGroup {
                name: "Owned offline group".into(),
            },
        )
        .await
    else {
        panic!("owned group creation failed");
    };
    let group_id = group.id;
    for public_key in ["11".repeat(32), "22".repeat(32)] {
        assert_eq!(
            service
                .handle(
                    TEST_APP,
                    Request::AddGroupMember {
                        group_id: group_id.clone(),
                        public_key,
                        role: centeral_sdk::protocol::GroupRole::Member,
                    }
                )
                .await,
            Response::Applied
        );
    }
    {
        let mut peers = service.peer_accounts.write().unwrap();
        peers.insert([0x11; 32], "11".repeat(32));
        peers.insert([0x22; 32], "22".repeat(32));
    }
    let op = operation(TEST_NAMESPACE, 1);
    let request = || Request::OpenSessionIdempotent {
        operation: op.clone(),
        target: Target::Group {
            group_id: group_id.clone(),
        },
        protocol: "fixture.echo".into(),
        transport: SessionTransport::ReliableStream,
        metadata: BTreeMap::new(),
    };
    let admitted = session(service.handle(TEST_APP, request()).await);
    // Drive the actual authenticated route update with the first counterpart's
    // response. This fixture has no network and does not claim wire delivery.
    service
        .handle_peer_frame(
            [0x11; 32],
            PeerFrame::SessionState {
                app_id: TEST_APP.into(),
                session_id: admitted.id.clone(),
                status: SessionStatus::Open,
            },
        )
        .await;
    let current = session(service.handle(TEST_APP, request()).await);
    assert_eq!(current.id, admitted.id);
    assert_eq!(current.status, SessionStatus::Open);
    {
        let state = service.state.lock().await;
        let routes = &state.session_routes[&admitted.id];
        assert_eq!(routes.len(), 2);
        assert_eq!(
            routes
                .iter()
                .find(|route| route.account_public_key == "11".repeat(32))
                .unwrap()
                .status,
            SessionStatus::Open
        );
        assert_eq!(
            routes
                .iter()
                .find(|route| route.account_public_key == "22".repeat(32))
                .unwrap()
                .status,
            SessionStatus::Requested
        );
        assert!(!service.operation_request_peer_is_current(&state, &current, [0x11; 32]));
        assert!(service.operation_request_peer_is_current(&state, &current, [0x22; 32]));
        assert_eq!(state.sessions.len(), 1);
    }
    let PeerFrame::SessionRequest {
        app_id,
        session: request_frame,
    } = CenteralService::operation_request_frame(&current)
    else {
        panic!("operation dispatch must construct a SessionRequest");
    };
    assert_eq!(app_id, TEST_APP);
    assert_eq!(request_frame.status, SessionStatus::Requested);
    assert!(CenteralService::same_session_identity(
        &request_frame,
        &current
    ));
    close(&service, TEST_APP, &current).await;
    {
        let state = service.state.lock().await;
        let closed = state
            .sessions
            .iter()
            .find(|record| record.id == admitted.id)
            .unwrap();
        assert!(!service.operation_request_peer_is_current(&state, closed, [0x11; 32]));
        assert!(!service.operation_request_peer_is_current(&state, closed, [0x22; 32]));
    }
    shutdown_fixture(service).await;
}
