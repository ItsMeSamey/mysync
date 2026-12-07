// Private handler regressions. No ServiceRuntime, IPC server or network is started.
// Caller app IDs here exercise cooperative desktop namespaces, not OS isolation.
use super::*;
use centeral_sdk::managed_sync::{ManagedFolderDescriptor, ManagedSyncMode};
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};

const APP: &str = "managed-sync.fixture";
const OTHER: &str = "managed-sync.other";
const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NAMESPACE: &str = "a1000000000000000000000000000001";
const SET_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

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

async fn register_bundle(service: &CenteralService, app: &str) -> ManagedSyncIntent {
    assert!(matches!(
        service
            .handle(
                app,
                Request::RegisterApp(AppRegistration {
                    display_name: "Owned managed sync fixture".into(),
                    protocols: Vec::new(),
                })
            )
            .await,
        Response::App(_)
    ));
    let mut expected_bundle = Vec::new();
    for (suffix, kind) in [
        ("files", ResourceKind::Hyperdrive),
        ("manifest", ResourceKind::KeyValue),
        ("entries", ResourceKind::AppendOnlyLog),
    ] {
        let response = service
            .handle(
                app,
                Request::RegisterResource(ResourceRegistration {
                    id: format!("sync/{SET_ID}/{suffix}"),
                    display_name: suffix.into(),
                    kind,
                    metadata: BTreeMap::from([
                        ("centeralsync.set_id".into(), SET_ID.into()),
                        ("centeralsync.alpha".into(), "true".into()),
                        ("application.extra".into(), "retained".into()),
                    ]),
                }),
            )
            .await;
        let Response::Resource(resource) = response else {
            panic!("owned resource registration failed")
        };
        expected_bundle.push(resource);
    }
    ManagedSyncIntent {
        expected_account: ACCOUNT.into(),
        descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
            set_id: SET_ID.into(),
            name: "Extensions".into(),
        },
        expected_bundle,
        suggested_name: "Extension data".into(),
    }
}

async fn fixture() -> (tempfile::TempDir, CenteralService, ManagedSyncIntent) {
    let temp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    {
        let mut state = service.state.lock().await;
        state.local_public_key = ACCOUNT.into();
        service.persist(&state).unwrap();
    }
    let intent = register_bundle(&service, APP).await;
    (temp, service, intent)
}

fn operation(sequence: u64) -> ManagedSyncOperationId {
    ManagedSyncOperationId {
        namespace: NAMESPACE.into(),
        sequence,
    }
}
fn request(sequence: u64, intent: &ManagedSyncIntent) -> Request {
    Request::RequestManagedFolderSync {
        operation_id: operation(sequence),
        intent: intent.clone(),
    }
}
fn record(response: Response) -> ManagedSyncRequestRecord {
    match response {
        Response::ManagedFolderSync(record) => record,
        _ => panic!("expected managed request record"),
    }
}
fn error(response: Response, expected: &str) {
    let actual = match &response {
        Response::Error { code, .. } => Some(code.as_str()),
        _ => None,
    };
    assert_eq!(actual, Some(expected), "wrong response kind or error code");
}
async fn assert_state(service: &CenteralService, expected: &ServiceState) {
    let actual = service.state.lock().await;
    assert_eq!(
        serde_json::to_value(&*actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_eq!(actual.event_bytes, expected.event_bytes);
    assert_eq!(actual.event_total_bytes, expected.event_total_bytes);
}
fn block_registry(temp: &tempfile::TempDir) -> (PathBuf, Vec<u8>) {
    let path = state_path(temp.path());
    let retained = path.with_extension("managed-test-retained");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::rename(&path, &retained).unwrap();
    std::fs::create_dir(&path).unwrap();
    (retained, bytes)
}
fn restore_registry(temp: &tempfile::TempDir, retained: PathBuf, bytes: &[u8]) {
    let path = state_path(temp.path());
    assert_eq!(std::fs::read(&retained).unwrap(), bytes);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(retained, path).unwrap();
}
async fn cancel(
    service: &CenteralService,
    current: &ManagedSyncRequestRecord,
) -> ManagedSyncRequestRecord {
    record(
        service
            .handle(
                &current.app_id,
                Request::CancelManagedFolderSync {
                    operation_id: current.operation_id.clone(),
                    expected_revision: current.revision,
                },
            )
            .await,
    )
}
fn retire(through: u64) -> Request {
    Request::RetireManagedFolderSyncThrough {
        namespace: NAMESPACE.into(),
        through,
    }
}

#[tokio::test]
async fn concurrent_duplicates_preserve_one_intent_and_mismatch_never_mutates() {
    let (temp, service, intent) = fixture().await;
    let barrier = tokio::sync::Barrier::new(2);
    let (a, b) = tokio::join!(
        async {
            barrier.wait().await;
            service.handle(APP, request(1, &intent)).await
        },
        async {
            barrier.wait().await;
            service.handle(APP, request(1, &intent)).await
        }
    );
    let first = record(a);
    assert_eq!(first, record(b));
    assert_eq!(first.status, ManagedSyncStatus::Pending);
    assert_eq!(first.revision, 1);
    assert!(first.attachment_id.is_none() && first.selected_mode.is_none());
    assert_eq!(
        service.state.lock().await.managed_sync_requests[APP][NAMESPACE]
            .records
            .len(),
        1
    );
    let before = service.state.lock().await.clone();
    let disk = std::fs::read(state_path(temp.path())).unwrap();
    for case in 0..4 {
        let mut changed = intent.clone();
        match case {
            0 => changed.suggested_name = "Different suggestion".into(),
            1 => {
                if let ManagedFolderDescriptor::CenteralSyncV1 { name, .. } =
                    &mut changed.descriptor
                {
                    *name = "Different descriptor".into();
                }
            }
            2 => changed.expected_bundle[0].display_name = "Different resource label".into(),
            3 => {
                changed.expected_bundle[0]
                    .metadata
                    .insert("application.extra".into(), "changed".into());
            }
            _ => unreachable!(),
        }
        error(
            service.handle(APP, request(1, &changed)).await,
            "managed_operation_mismatch",
        );
        assert_state(&service, &before).await;
        assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    }
    assert_eq!(
        service.handle(APP, Request::ListManagedFolderSync).await,
        Response::ManagedFolderSyncs(vec![first])
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn caller_namespace_and_expected_account_are_checked_without_cross_app_disclosure() {
    let (temp, service, intent) = fixture().await;
    let other_intent = register_bundle(&service, OTHER).await;
    // Missing caller namespace is denied by the package-principal gate before
    // record lookup. A different app creating this operation must not change
    // that denial or reveal whether the other app has a matching record.
    let cancel_other = Request::CancelManagedFolderSync {
        operation_id: operation(1),
        expected_revision: 1,
    };
    let before_other_record = service.handle(OTHER, cancel_other.clone()).await;
    let first = record(service.handle(APP, request(1, &intent)).await);
    let before = service.state.lock().await.clone();
    let disk = std::fs::read(state_path(temp.path())).unwrap();
    assert_eq!(
        service
            .handle(
                OTHER,
                Request::GetManagedFolderSync {
                    operation_id: operation(1)
                }
            )
            .await,
        Response::ManagedFolderSyncOperation(None)
    );
    assert_eq!(
        service.handle(OTHER, Request::ListManagedFolderSync).await,
        Response::ManagedFolderSyncs(vec![])
    );
    assert_eq!(first.revision, 1);
    let after_other_record = service.handle(OTHER, cancel_other).await;
    assert_eq!(after_other_record, before_other_record);
    error(after_other_record, "managed_package_principal");
    error(
        service.handle(OTHER, request(1, &intent)).await,
        "managed_intent",
    );
    let mut wrong_account = intent.clone();
    wrong_account.expected_account = "cc".repeat(32);
    error(
        service.handle(APP, request(1, &wrong_account)).await,
        "managed_account",
    );
    assert_state(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    let other = record(service.handle(OTHER, request(1, &other_intent)).await);
    assert_eq!(other.app_id, OTHER);
    assert_eq!(other.operation_id, first.operation_id);
    assert_ne!(other.intent.expected_bundle, first.intent.expected_bundle);
    assert_eq!(
        service
            .handle(
                APP,
                Request::GetManagedFolderSync {
                    operation_id: operation(1)
                }
            )
            .await,
        Response::ManagedFolderSyncOperation(Some(first))
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn cancel_revision_terminal_history_and_retired_holes_survive_real_reopen() {
    let (temp, service, intent) = fixture().await;
    let pending = record(service.handle(APP, request(3, &intent)).await);
    let before = service.state.lock().await.clone();
    error(
        service
            .handle(
                APP,
                Request::CancelManagedFolderSync {
                    operation_id: operation(3),
                    expected_revision: pending.revision + 1,
                },
            )
            .await,
        "managed_revision",
    );
    error(
        service.handle(APP, retire(5)).await,
        "managed_request_active",
    );
    assert_state(&service, &before).await;
    let cancelled = cancel(&service, &pending).await;
    assert_eq!(cancelled.status, ManagedSyncStatus::Cancelled);
    assert_eq!(cancelled.revision, pending.revision + 1);
    let terminal_state = service.state.lock().await.clone();
    let terminal_disk = std::fs::read(state_path(temp.path())).unwrap();
    error(
        service
            .handle(
                APP,
                Request::CancelManagedFolderSync {
                    operation_id: operation(3),
                    expected_revision: 0,
                },
            )
            .await,
        "managed_revision",
    );
    assert_state(&service, &terminal_state).await;
    assert_eq!(
        std::fs::read(state_path(temp.path())).unwrap(),
        terminal_disk
    );
    assert_eq!(
        record(
            service
                .handle(
                    APP,
                    Request::CancelManagedFolderSync {
                        operation_id: operation(3),
                        expected_revision: pending.revision
                    }
                )
                .await
        ),
        cancelled
    );
    shutdown_fixture(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert_eq!(
        record(reopened.handle(APP, request(3, &intent)).await),
        cancelled
    );
    // Terminal receipt remains useful after app removal; this does not reapprove resources.
    assert_eq!(
        reopened.handle(APP, Request::UnregisterApp).await,
        Response::Applied
    );
    assert_eq!(
        record(reopened.handle(APP, request(3, &intent)).await),
        cancelled
    );
    assert_eq!(reopened.handle(APP, retire(5)).await, Response::Applied);
    shutdown_fixture(reopened).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    for sequence in [1, 3, 5] {
        error(
            reopened.handle(APP, request(sequence, &intent)).await,
            "managed_operation_retired",
        );
        error(
            reopened
                .handle(
                    APP,
                    Request::GetManagedFolderSync {
                        operation_id: operation(sequence),
                    },
                )
                .await,
            "managed_operation_retired",
        );
    }
    assert_eq!(
        reopened.handle(APP, Request::ListManagedFolderSync).await,
        Response::ManagedFolderSyncs(vec![])
    );
    assert_eq!(
        reopened.state.lock().await.managed_sync_requests[APP][NAMESPACE].retired_through,
        5
    );
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn failed_request_cancel_and_retirement_persistence_restore_exact_state() {
    let (temp, service, intent) = fixture().await;
    let before = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    error(service.handle(APP, request(1, &intent)).await, "storage");
    assert_state(&service, &before).await;
    restore_registry(&temp, retained, &bytes);
    let pending = record(service.handle(APP, request(1, &intent)).await);
    let before = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    error(
        service
            .handle(
                APP,
                Request::CancelManagedFolderSync {
                    operation_id: operation(1),
                    expected_revision: pending.revision,
                },
            )
            .await,
        "storage",
    );
    assert_state(&service, &before).await;
    restore_registry(&temp, retained, &bytes);
    let cancelled = cancel(&service, &pending).await;
    let before = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    error(service.handle(APP, retire(2)).await, "storage");
    assert_state(&service, &before).await;
    restore_registry(&temp, retained, &bytes);
    shutdown_fixture(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert_eq!(
        reopened
            .handle(
                APP,
                Request::GetManagedFolderSync {
                    operation_id: operation(1)
                }
            )
            .await,
        Response::ManagedFolderSyncOperation(Some(cancelled))
    );
    assert_eq!(reopened.handle(APP, retire(2)).await, Response::Applied);
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn request_racing_retirement_has_one_persisted_order_and_no_late_recreation() {
    let (temp, service, intent) = fixture().await;
    let barrier = tokio::sync::Barrier::new(2);
    let (requested, retired) = tokio::join!(
        async {
            barrier.wait().await;
            service.handle(APP, request(1, &intent)).await
        },
        async {
            barrier.wait().await;
            service.handle(APP, retire(1)).await
        }
    );
    match requested {
        Response::ManagedFolderSync(pending) => {
            error(retired, "managed_request_active");
            assert_eq!(pending.status, ManagedSyncStatus::Pending);
            cancel(&service, &pending).await;
            assert_eq!(service.handle(APP, retire(1)).await, Response::Applied);
        }
        Response::Error { code, .. } => {
            assert_eq!(code, "managed_operation_retired");
            assert_eq!(retired, Response::Applied);
        }
        _ => panic!("unexpected concurrent admission response kind"),
    }
    let before = service.state.lock().await.clone();
    error(
        service.handle(APP, request(1, &intent)).await,
        "managed_operation_retired",
    );
    assert_state(&service, &before).await;
    shutdown_fixture(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    error(
        reopened.handle(APP, request(1, &intent)).await,
        "managed_operation_retired",
    );
    assert!(
        reopened.state.lock().await.managed_sync_requests[APP][NAMESPACE]
            .records
            .is_empty()
    );
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn replaced_missing_pending_delete_and_revoked_bundle_reject_without_admission() {
    let (temp, service, intent) = fixture().await;
    let baseline = service.state.lock().await.clone();
    for case in 0..5 {
        {
            let mut state = service.state.lock().await;
            *state = baseline.clone();
            let key = intent.expected_bundle[0].key.clone();
            match case {
                0 => {
                    state
                        .resources
                        .iter_mut()
                        .find(|record| record.key == key)
                        .unwrap()
                        .public_key = "dd".repeat(32)
                }
                1 => {
                    state
                        .resources
                        .iter_mut()
                        .find(|record| record.key == key)
                        .unwrap()
                        .metadata
                        .insert("application.extra".into(), "replaced".into());
                }
                2 => state.resources.retain(|record| record.key != key),
                3 => state.pending_resource_deletions.push(key),
                4 => {
                    state
                        .resource_owners
                        .insert(resource_entity_id(&key), "ee".repeat(32));
                }
                _ => unreachable!(),
            }
            service.persist(&state).unwrap();
        }
        let before = service.state.lock().await.clone();
        let disk = std::fs::read(state_path(temp.path())).unwrap();
        error(
            service.handle(APP, request(1, &intent)).await,
            if case == 4 {
                "permission_denied"
            } else {
                "managed_bundle_changed"
            },
        );
        assert_state(&service, &before).await;
        assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    }
    {
        let mut state = service.state.lock().await;
        *state = baseline;
        service.persist(&state).unwrap();
    }
    let pending = record(service.handle(APP, request(1, &intent)).await);
    let cancelled = cancel(&service, &pending).await;
    {
        let mut state = service.state.lock().await;
        state.resources.clear();
        service.persist(&state).unwrap();
    }
    let before = service.state.lock().await.clone();
    assert_eq!(
        record(service.handle(APP, request(1, &intent)).await),
        cancelled
    );
    assert_state(&service, &before).await;
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn cancellation_of_an_owned_attachment_closes_admission_but_does_not_claim_drain() {
    let (_temp, service, intent) = fixture().await;
    let mut approved = record(service.handle(APP, request(1, &intent)).await);
    // Model an already-approved internal record. This fixture does not qualify approval or worker execution.
    approved.status = ManagedSyncStatus::Approved;
    approved.revision += 1;
    approved.attachment_id = Some("ab".repeat(16));
    approved.selected_mode = Some(ManagedSyncMode::ReceiveOnly);
    {
        let mut state = service.state.lock().await;
        state
            .managed_sync_requests
            .get_mut(APP)
            .unwrap()
            .get_mut(NAMESPACE)
            .unwrap()
            .records
            .insert(1, approved.clone());
        assert!(valid_state(&state));
        service.persist(&state).unwrap();
    }
    let stopping = cancel(&service, &approved).await;
    assert_eq!(stopping.status, ManagedSyncStatus::Stopping);
    assert_eq!(stopping.attachment_id, approved.attachment_id);
    assert_eq!(stopping.selected_mode, approved.selected_mode);
    error(
        service.handle(APP, retire(1)).await,
        "managed_request_active",
    );
    let before = service.state.lock().await.clone();
    assert_eq!(cancel(&service, &approved).await, stopping);
    assert_state(&service, &before).await;
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn bounded_receipts_keep_watermarks_and_reject_overflow_without_eviction() {
    let (_temp, service, intent) = fixture().await;
    let template = record(service.handle(APP, request(1, &intent)).await);
    // Seed only owned Provider state to reach a finite capacity boundary without
    // hundreds of backend registrations or repeated unrelated registry writes.
    {
        let mut state = service.state.lock().await;
        let ns = state
            .managed_sync_requests
            .get_mut(APP)
            .unwrap()
            .get_mut(NAMESPACE)
            .unwrap();
        for sequence in 2..=MAX_APPLICATION_MANAGED_SYNC_RECORDS as u64 {
            let mut record = template.clone();
            record.operation_id.sequence = sequence;
            ns.records.insert(sequence, record);
        }
        assert!(valid_state(&state));
        service.persist(&state).unwrap();
    }
    let before = service.state.lock().await.clone();
    error(
        service
            .handle(
                APP,
                request(MAX_APPLICATION_MANAGED_SYNC_RECORDS as u64 + 1, &intent),
            )
            .await,
        "managed_request_limit",
    );
    assert_state(&service, &before).await;
    assert_eq!(
        record(service.handle(APP, request(1, &intent)).await),
        template
    );
    {
        let mut state = service.state.lock().await;
        state.managed_sync_requests.clear();
        let namespaces = state.managed_sync_requests.entry(APP.into()).or_default();
        for index in 0..MAX_APPLICATION_MANAGED_SYNC_NAMESPACES {
            namespaces.insert(
                format!("{index:032x}"),
                ManagedSyncNamespace {
                    local_package_principal: None,
                    retired_through: 1,
                    records: BTreeMap::new(),
                },
            );
        }
        assert!(valid_state(&state));
        service.persist(&state).unwrap();
    }
    let before = service.state.lock().await.clone();
    error(
        service.handle(APP, request(1, &intent)).await,
        "managed_request_limit",
    );
    error(
        service.handle(APP, retire(1)).await,
        "managed_request_limit",
    );
    assert_state(&service, &before).await;
    let existing = ManagedSyncOperationId {
        namespace: format!("{:032x}", 0),
        sequence: 2,
    };
    let admitted = record(
        service
            .handle(
                APP,
                Request::RequestManagedFolderSync {
                    operation_id: existing.clone(),
                    intent,
                },
            )
            .await,
    );
    assert_eq!(admitted.operation_id, existing);
    assert_eq!(
        service.state.lock().await.managed_sync_requests[APP][&existing.namespace].retired_through,
        1
    );
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn durable_shape_rejects_misbinding_and_loader_refuses_invalid_receipts() {
    let (temp, service, intent) = fixture().await;
    record(service.handle(APP, request(1, &intent)).await);
    let baseline = service.state.lock().await.clone();
    assert!(valid_state(&baseline));
    shutdown_fixture(service).await;
    for case in 0..8 {
        let mut state = baseline.clone();
        let namespace = state
            .managed_sync_requests
            .get_mut(APP)
            .unwrap()
            .get_mut(NAMESPACE)
            .unwrap();
        let record = namespace.records.get_mut(&1).unwrap();
        match case {
            0 => record.app_id = OTHER.into(),
            1 => record.operation_id.sequence = 2,
            2 => record.revision = 0,
            3 => record.intent.expected_account = "cc".repeat(32),
            4 => record.attachment_id = Some("12".repeat(16)),
            5 => record.status = ManagedSyncStatus::Approved,
            6 => record.operation_id.namespace = "invalid".into(),
            7 => namespace.retired_through = 1,
            _ => unreachable!(),
        }
        assert!(!valid_state(&state), "invalid durable case {case} accepted");
    }
    let mut bad = baseline.clone();
    bad.managed_sync_requests
        .get_mut(APP)
        .unwrap()
        .get_mut(NAMESPACE)
        .unwrap()
        .retired_through = 1;
    persist_state(temp.path(), &bad, None).unwrap();
    match CenteralService::open(temp.path().to_path_buf()) {
        Err(_) => {}
        Ok(unexpected) => {
            shutdown_fixture(unexpected).await;
            panic!("loader accepted retired live receipt");
        }
    }
    persist_state(temp.path(), &baseline, None).unwrap();
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert!(matches!(
        reopened
            .handle(
                APP,
                Request::GetManagedFolderSync {
                    operation_id: operation(1)
                }
            )
            .await,
        Response::ManagedFolderSyncOperation(Some(_))
    ));
    shutdown_fixture(reopened).await;
}

#[tokio::test]
async fn global_budgets_and_combined_intent_size_reject_before_mutation() {
    let (_temp, service, intent) = fixture().await;
    let template = record(service.handle(APP, request(1, &intent)).await);
    let baseline = service.state.lock().await.clone();
    for namespace_limit in [false, true] {
        {
            let mut state = service.state.lock().await;
            *state = baseline.clone();
            state.managed_sync_requests.clear();
            if namespace_limit {
                for index in 0..MAX_MANAGED_SYNC_NAMESPACES {
                    let app = format!(
                        "managed-budget.app{}",
                        index / MAX_APPLICATION_MANAGED_SYNC_NAMESPACES
                    );
                    state.managed_sync_requests.entry(app).or_default().insert(
                        format!("{index:032x}"),
                        ManagedSyncNamespace {
                            local_package_principal: None,
                            retired_through: 1,
                            records: BTreeMap::new(),
                        },
                    );
                }
            } else {
                for index in 0..MAX_MANAGED_SYNC_RECORDS {
                    let app = format!(
                        "managed-budget.app{}",
                        index / MAX_APPLICATION_MANAGED_SYNC_RECORDS
                    );
                    let mut item = template.clone();
                    item.app_id = app.clone();
                    item.operation_id.sequence =
                        (index % MAX_APPLICATION_MANAGED_SYNC_RECORDS + 1) as u64;
                    for resource in &mut item.intent.expected_bundle {
                        resource.key.app_id = app.clone();
                    }
                    state
                        .managed_sync_requests
                        .entry(app)
                        .or_default()
                        .entry(NAMESPACE.into())
                        .or_default()
                        .records
                        .insert(item.operation_id.sequence, item);
                }
            }
            assert!(valid_state(&state));
            service.persist(&state).unwrap();
        }
        let before = service.state.lock().await.clone();
        error(
            service.handle(APP, request(1, &intent)).await,
            "managed_request_limit",
        );
        if namespace_limit {
            error(
                service.handle(APP, retire(1)).await,
                "managed_request_limit",
            );
        }
        assert_state(&service, &before).await;
        let mut over = before.clone();
        over.managed_sync_requests
            .entry(APP.into())
            .or_default()
            .insert(
                NAMESPACE.into(),
                ManagedSyncNamespace {
                    local_package_principal: None,
                    retired_through: 0,
                    records: if namespace_limit {
                        BTreeMap::new()
                    } else {
                        BTreeMap::from([(1, template.clone())])
                    },
                },
            );
        assert!(
            !valid_state(&over),
            "persisted global budget overflow was accepted"
        );
    }
    {
        let mut state = service.state.lock().await;
        *state = baseline;
        service.persist(&state).unwrap();
    }
    let mut oversized = intent;
    for resource in &mut oversized.expected_bundle {
        for index in 0..6 {
            resource.metadata.insert(
                format!("large-{index}"),
                "x".repeat(MAX_RESOURCE_METADATA_VALUE_BYTES),
            );
        }
        assert!(resource_metadata_within_limits(&resource.metadata));
    }
    assert!(oversized.validate_for(APP).is_ok());
    assert!(serde_json::to_vec(&oversized).unwrap().len() > MAX_MANAGED_SYNC_INTENT_BYTES);
    let before = service.state.lock().await.clone();
    error(
        service.handle(APP, request(2, &oversized)).await,
        "managed_intent",
    );
    assert_state(&service, &before).await;
    shutdown_fixture(service).await;
}
