// Private real-handler regressions. Tests are authored, not executed by authors.
// Same-OS-user app IDs exercise cooperative namespaces, not an OS isolation claim.
// Owned worker tasks below do not open listeners and do not prove physical tunnel drain.
use super::app_unregister::{AppUnregisterNamespace, valid_state};
use super::*;
use centeral_sdk::app_unregister::{
    AppRegistrationBinding, AppUnregisterOperationRecord, AppUnregisterOutcome,
    AppUnregisterRejection,
};
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration, SessionOperationId};
use std::time::Duration;

const APP: &str = "unregister-operation.fixture";
const OTHER: &str = "unregister-operation.retained";
const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NAMESPACE: &str = "ab000000000000000000000000000001";
// Contract boundary; the production constant remains private to its module.
const MAX_NAMESPACES_PER_APP: usize = 64;

fn registration() -> AppRegistration {
    AppRegistration {
        display_name: "Owned integration".into(),
        protocols: vec!["fixture.echo".into()],
    }
}
fn operation(sequence: u64) -> SessionOperationId {
    SessionOperationId {
        namespace: NAMESPACE.into(),
        sequence,
    }
}
fn unregister(sequence: u64, expected: &AppRegistrationBinding) -> Request {
    Request::UnregisterAppIdempotent {
        operation_id: operation(sequence),
        expected: expected.clone(),
    }
}
fn cancel(sequence: u64, expected: &AppRegistrationBinding) -> Request {
    Request::CancelAppUnregisterOperation {
        operation_id: operation(sequence),
        expected: expected.clone(),
    }
}
fn query(sequence: u64) -> Request {
    Request::GetAppUnregisterOperation {
        operation_id: operation(sequence),
        expected_account: ACCOUNT.into(),
    }
}
fn retire(through: u64) -> Request {
    Request::RetireAppUnregisterThrough {
        namespace: NAMESPACE.into(),
        through,
        expected_account: ACCOUNT.into(),
    }
}
fn receipt(response: Response) -> AppUnregisterOperationRecord {
    match response {
        Response::AppUnregisterOperation(Some(record)) => record,
        _ => panic!("expected unregister operation receipt"),
    }
}
fn error(response: Response, expected: &str) {
    assert!(
        matches!(response, Response::Error { code, .. } if code == expected),
        "unexpected response kind/error code"
    );
}
async fn binding(service: &CenteralService, app: &str) -> AppRegistrationBinding {
    match service
        .handle(app, Request::GetAppRegistrationBinding)
        .await
    {
        Response::AppRegistrationBinding(Some(binding)) => binding,
        _ => panic!("missing registration binding"),
    }
}
async fn fixture() -> (
    tempfile::TempDir,
    CenteralService,
    AppRegistrationBinding,
    String,
) {
    let temp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert!(service.network.is_none());
    {
        let mut state = service.state.lock().await;
        state.local_public_key = ACCOUNT.into();
        service.persist(&state).unwrap();
    }
    for app in [APP, OTHER] {
        assert!(matches!(
            service
                .handle(app, Request::RegisterApp(registration()))
                .await,
            Response::App(_)
        ));
        assert!(matches!(
            service
                .handle(
                    app,
                    Request::RegisterResource(ResourceRegistration {
                        id: "settings".into(),
                        display_name: "Owned settings".into(),
                        kind: ResourceKind::KeyValue,
                        metadata: BTreeMap::new(),
                    })
                )
                .await,
            Response::Resource(_)
        ));
        assert_eq!(
            service
                .handle(
                    app,
                    Request::KvPut {
                        resource_id: "settings".into(),
                        key: "preserved".into(),
                        value: app.as_bytes().to_vec(),
                    }
                )
                .await,
            Response::Applied
        );
    }
    let Response::Group(group) = service
        .handle(
            APP,
            Request::CreateGroup {
                name: "Owned removal group".into(),
            },
        )
        .await
    else {
        panic!("group creation failed")
    };
    for app in [APP, OTHER] {
        assert_eq!(
            service
                .handle(
                    app,
                    Request::ShareResource {
                        group_id: group.id.clone(),
                        resource_id: "settings".into()
                    }
                )
                .await,
            Response::Applied
        );
    }
    let expected = binding(&service, APP).await;
    (temp, service, expected, group.id)
}
async fn assert_retained(service: &CenteralService, group_id: &str) {
    assert_eq!(
        service
            .handle(
                OTHER,
                Request::KvGet {
                    resource_id: "settings".into(),
                    key: "preserved".into()
                }
            )
            .await,
        Response::Value(Some(OTHER.as_bytes().to_vec()))
    );
    let state = service.state.lock().await;
    assert!(state.apps.iter().any(|app| app.id == OTHER));
    assert!(
        state
            .resources
            .iter()
            .any(|resource| resource.key.app_id == OTHER)
    );
    assert!(
        state
            .groups
            .iter()
            .find(|group| group.id == group_id)
            .unwrap()
            .resources
            .iter()
            .any(|key| key.app_id == OTHER)
    );
}
async fn state_equal(service: &CenteralService, expected: &ServiceState) {
    let actual = service.state.lock().await;
    assert_eq!(
        serde_json::to_value(&*actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_eq!(actual.event_bytes, expected.event_bytes);
    assert_eq!(actual.event_total_bytes, expected.event_total_bytes);
}
async fn shutdown(service: CenteralService) {
    assert!(service.network.is_none());
    service.controlled.stop();
    service.relay_tasks.close();
    service.pairing_invite_tasks.close();
    service.controlled.join().await;
    service.relay_tasks.shutdown().await;
    service.pairing_invite_tasks.shutdown().await;
    service.backends.shutdown().await.unwrap();
    assert!(service.local_forwards.lock().await.is_empty());
    assert!(service.incoming_tunnel_tasks.lock().await.is_empty());
    assert!(service.tunnel_inputs.lock().await.is_empty());
    assert!(service.tunnel_status.lock().await.is_empty());
}
fn block_registry(temp: &tempfile::TempDir) -> (PathBuf, Vec<u8>) {
    let registry = state_path(temp.path());
    let retained = registry.with_extension("unregister-fixture-retained");
    let bytes = std::fs::read(&registry).unwrap();
    std::fs::rename(&registry, &retained).unwrap();
    std::fs::create_dir(&registry).unwrap();
    (retained, bytes)
}
fn restore_registry(temp: &tempfile::TempDir, retained: PathBuf, bytes: &[u8]) {
    let registry = state_path(temp.path());
    assert_eq!(std::fs::read(&retained).unwrap(), bytes);
    std::fs::remove_dir(&registry).unwrap();
    std::fs::rename(retained, registry).unwrap();
}

#[tokio::test]
async fn duplicate_removal_and_lost_reply_reopen_return_one_durable_outcome() {
    let (temp, service, expected, group) = fixture().await;
    let barrier = tokio::sync::Barrier::new(2);
    let (first, second) = tokio::join!(
        async {
            barrier.wait().await;
            service.handle(APP, unregister(1, &expected)).await
        },
        async {
            barrier.wait().await;
            service.handle(APP, unregister(1, &expected)).await
        },
    );
    let first = receipt(first);
    assert_eq!(receipt(second), first);
    assert_eq!(first.expected, expected);
    assert_eq!(first.outcome, AppUnregisterOutcome::Applied);
    assert_eq!(first.decision_provider_instance, expected.provider_instance);
    assert_eq!(
        service
            .handle(APP, Request::GetAppRegistrationBinding)
            .await,
        Response::AppRegistrationBinding(None)
    );
    {
        let state = service.state.lock().await;
        assert!(
            state
                .resources
                .iter()
                .all(|resource| resource.key.app_id != APP)
        );
        assert!(
            state
                .groups
                .iter()
                .find(|item| item.id == group)
                .unwrap()
                .resources
                .iter()
                .all(|key| key.app_id != APP)
        );
    }
    assert_retained(&service, &group).await;
    shutdown(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    // The fixture discards the original reply for the modeled caller; its oracle
    // retains the expected result. This is a real registry reopen, not a crash.
    assert_eq!(receipt(reopened.handle(APP, query(1)).await), first);
    assert_eq!(
        receipt(reopened.handle(APP, unregister(1, &expected)).await),
        first
    );
    assert!(matches!(
        reopened
            .handle(APP, Request::RegisterApp(registration()))
            .await,
        Response::App(_)
    ));
    let replacement_binding = binding(&reopened, APP).await;
    assert_ne!(
        replacement_binding.registration_revision,
        expected.registration_revision
    );
    assert!(matches!(
        reopened
            .handle(
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: "replacement-settings".into(),
                    display_name: "Replacement settings".into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::new(),
                })
            )
            .await,
        Response::Resource(_)
    ));
    let replacement_state = reopened.state.lock().await.clone();
    let replacement_bytes = std::fs::read(state_path(temp.path())).unwrap();
    assert_eq!(
        receipt(reopened.handle(APP, unregister(1, &expected)).await),
        first
    );
    state_equal(&reopened, &replacement_state).await;
    assert_eq!(
        std::fs::read(state_path(temp.path())).unwrap(),
        replacement_bytes
    );
    assert_eq!(binding(&reopened, APP).await, replacement_binding);
    assert_retained(&reopened, &group).await;
    shutdown(reopened).await;
}

#[tokio::test]
async fn cancellation_before_dispatch_fences_late_removal_and_cancel_after_commit_returns_applied()
{
    let (_temp, service, expected, group) = fixture().await;
    assert_eq!(
        service.handle(APP, query(1)).await,
        Response::AppUnregisterOperation(None)
    );
    let cancelled = receipt(service.handle(APP, cancel(1, &expected)).await);
    assert_eq!(cancelled.outcome, AppUnregisterOutcome::Cancelled);
    assert_eq!(
        receipt(service.handle(APP, unregister(1, &expected)).await),
        cancelled
    );
    assert_eq!(binding(&service, APP).await, expected);
    assert_eq!(
        service
            .handle(
                APP,
                Request::KvGet {
                    resource_id: "settings".into(),
                    key: "preserved".into()
                }
            )
            .await,
        Response::Value(Some(APP.as_bytes().to_vec()))
    );
    // None is a read only observation, not a cancellation fence: a different
    // previously unseen operation may still arrive and remove the registration.
    assert_eq!(
        service.handle(APP, query(2)).await,
        Response::AppUnregisterOperation(None)
    );
    let applied = receipt(service.handle(APP, unregister(2, &expected)).await);
    assert_eq!(applied.outcome, AppUnregisterOutcome::Applied);
    assert_eq!(
        receipt(service.handle(APP, cancel(2, &expected)).await),
        applied
    );
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

#[tokio::test]
async fn cancellation_racing_removal_has_one_durable_terminal_order() {
    let (_temp, service, expected, group) = fixture().await;
    let barrier = tokio::sync::Barrier::new(2);
    let (removed, cancelled) = tokio::join!(
        async {
            barrier.wait().await;
            service.handle(APP, unregister(1, &expected)).await
        },
        async {
            barrier.wait().await;
            service.handle(APP, cancel(1, &expected)).await
        },
    );
    let result = receipt(removed);
    assert_eq!(receipt(cancelled), result);
    assert!(matches!(
        result.outcome,
        AppUnregisterOutcome::Applied | AppUnregisterOutcome::Cancelled
    ));
    assert_eq!(
        service
            .state
            .lock()
            .await
            .apps
            .iter()
            .any(|app| app.id == APP),
        result.outcome == AppUnregisterOutcome::Cancelled
    );
    assert_eq!(
        receipt(service.handle(APP, unregister(1, &expected)).await),
        result
    );
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

#[tokio::test]
async fn identical_registration_aba_rejects_the_old_binding_without_removing_replacement() {
    let (temp, service, expected, group) = fixture().await;
    assert_eq!(
        service.handle(APP, Request::UnregisterApp).await,
        Response::Applied
    );
    assert!(matches!(
        service
            .handle(APP, Request::RegisterApp(registration()))
            .await,
        Response::App(_)
    ));
    let replacement = binding(&service, APP).await;
    assert_eq!(replacement.app, expected.app);
    assert_eq!(replacement.provider_instance, expected.provider_instance);
    assert_ne!(
        replacement.registration_revision,
        expected.registration_revision
    );
    let unchanged_revision = replacement.registration_revision.clone();
    assert!(matches!(
        service
            .handle(APP, Request::RegisterApp(registration()))
            .await,
        Response::App(_)
    ));
    assert_eq!(
        binding(&service, APP).await.registration_revision,
        unchanged_revision
    );
    let rejected = receipt(service.handle(APP, unregister(1, &expected)).await);
    assert_eq!(
        rejected.outcome,
        AppUnregisterOutcome::Rejected {
            reason: AppUnregisterRejection::RegistrationChanged
        }
    );
    assert_eq!(binding(&service, APP).await, replacement);
    let before = service.state.lock().await.clone();
    let disk = std::fs::read(state_path(temp.path())).unwrap();
    assert_eq!(
        receipt(service.handle(APP, unregister(1, &expected)).await),
        rejected
    );
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

#[tokio::test]
async fn removal_persistence_failure_restores_registration_resources_grants_payload_and_receipt_state()
 {
    let (temp, service, expected, group) = fixture().await;
    let before = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    error(service.handle(APP, cancel(1, &expected)).await, "storage");
    state_equal(&service, &before).await;
    error(
        service.handle(APP, unregister(1, &expected)).await,
        "storage",
    );
    state_equal(&service, &before).await;
    restore_registry(&temp, retained, &bytes);
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), bytes);
    assert_eq!(
        service.handle(APP, query(1)).await,
        Response::AppUnregisterOperation(None)
    );
    assert_eq!(binding(&service, APP).await, expected);
    assert_eq!(
        service
            .handle(
                APP,
                Request::KvGet {
                    resource_id: "settings".into(),
                    key: "preserved".into()
                }
            )
            .await,
        Response::Value(Some(APP.as_bytes().to_vec()))
    );
    assert_retained(&service, &group).await;
    let applied = receipt(service.handle(APP, unregister(1, &expected)).await);
    assert_eq!(applied.outcome, AppUnregisterOutcome::Applied);
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

#[tokio::test]
async fn newer_identical_registration_from_actual_account_merge_invalidates_old_review() {
    let (_temp, service, expected, group) = fixture().await;
    let peer = peeroxide::KeyPair::from_seed([42; 32]).public_key;
    let revision = {
        let mut state = service.state.lock().await;
        // An owned synthetic linked-device fixture; the actual account-state
        // merge below, not direct revision mutation, changes the registration.
        state.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Owned linked device".into(),
            platform: "test".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        service.persist(&state).unwrap();
        format!(
            "{:016x}{}{}",
            state.next_mutation_sequence.checked_add(1).unwrap(),
            hex::encode([42; 32]),
            hex::encode([42; 8])
        )
    };
    let mut entities = AccountEntityRevisions::default();
    entities.apps.insert(APP.into(), revision.clone());
    service
        .apply_account_state_sync(
            peer,
            "",
            AccountStateRevisions {
                apps: revision.clone(),
                ..Default::default()
            },
            entities,
            ConnectionPolicy::Open,
            vec![expected.app.clone()],
            Vec::new(),
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            Vec::new(),
        )
        .await;
    let current = binding(&service, APP).await;
    assert_eq!(current.app, expected.app);
    assert_eq!(current.registration_revision, revision);
    assert_ne!(
        current.registration_revision,
        expected.registration_revision
    );
    let rejected = receipt(service.handle(APP, unregister(1, &expected)).await);
    assert_eq!(
        rejected.outcome,
        AppUnregisterOutcome::Rejected {
            reason: AppUnregisterRejection::RegistrationChanged
        }
    );
    assert_eq!(binding(&service, APP).await, current);
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

#[tokio::test]
async fn mismatched_operation_and_cross_account_queries_preserve_all_state() {
    let (temp, service, expected, group) = fixture().await;
    let cancelled = receipt(service.handle(APP, cancel(1, &expected)).await);
    let before = service.state.lock().await.clone();
    let disk = std::fs::read(state_path(temp.path())).unwrap();
    for case in 0..3 {
        let mut changed = expected.clone();
        match case {
            0 => changed.app.display_name = "Changed review".into(),
            1 => changed.registration_revision = "different-opaque-revision".into(),
            2 => changed.provider_instance = "ef".repeat(16),
            _ => unreachable!(),
        }
        error(
            service.handle(APP, unregister(1, &changed)).await,
            "operation_mismatch",
        );
        error(
            service.handle(APP, cancel(1, &changed)).await,
            "operation_mismatch",
        );
    }
    error(
        service.handle(OTHER, unregister(1, &expected)).await,
        "operation_binding",
    );
    assert_eq!(
        service.handle(OTHER, query(1)).await,
        Response::AppUnregisterOperation(None)
    );
    let mut foreign = expected.clone();
    foreign.account_public_key = "dd".repeat(32);
    error(
        service.handle(APP, unregister(1, &foreign)).await,
        "account_mismatch",
    );
    error(
        service.handle(APP, cancel(1, &foreign)).await,
        "account_mismatch",
    );
    error(
        service
            .handle(
                APP,
                Request::GetAppUnregisterOperation {
                    operation_id: operation(1),
                    expected_account: foreign.account_public_key.clone(),
                },
            )
            .await,
        "account_mismatch",
    );
    error(
        service
            .handle(
                APP,
                Request::RetireAppUnregisterThrough {
                    namespace: NAMESPACE.into(),
                    through: 1,
                    expected_account: foreign.account_public_key,
                },
            )
            .await,
        "account_mismatch",
    );
    error(service.handle(APP, retire(0)).await, "operation_id");
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    assert_eq!(receipt(service.handle(APP, query(1)).await), cancelled);
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

#[tokio::test]
async fn another_provider_decision_is_not_a_fence_or_closure_proof_for_the_original_store() {
    let (_first_temp, first, original, first_group) = fixture().await;
    let (_second_temp, second, second_binding, second_group) = fixture().await;
    assert_eq!(
        original.account_public_key,
        second_binding.account_public_key
    );
    assert_ne!(original.provider_instance, second_binding.provider_instance);
    let cancelled = receipt(second.handle(APP, cancel(1, &original)).await);
    assert_eq!(cancelled.outcome, AppUnregisterOutcome::Cancelled);
    assert_eq!(
        cancelled.expected.provider_instance,
        original.provider_instance
    );
    assert_eq!(
        cancelled.decision_provider_instance,
        second_binding.provider_instance
    );
    assert_eq!(
        first.handle(APP, query(1)).await,
        Response::AppUnregisterOperation(None)
    );
    assert_eq!(binding(&first, APP).await, original);
    let rejected = receipt(second.handle(APP, unregister(2, &original)).await);
    assert_eq!(
        rejected.outcome,
        AppUnregisterOutcome::Rejected {
            reason: AppUnregisterRejection::ProviderChanged
        }
    );
    assert_eq!(
        rejected.decision_provider_instance,
        second_binding.provider_instance
    );
    assert_eq!(binding(&second, APP).await, second_binding);
    let actual_original = receipt(first.handle(APP, unregister(1, &original)).await);
    assert_eq!(actual_original.outcome, AppUnregisterOutcome::Applied);
    assert_eq!(
        actual_original.decision_provider_instance,
        original.provider_instance
    );
    assert_ne!(actual_original, cancelled);
    assert_retained(&first, &first_group).await;
    assert_retained(&second, &second_group).await;
    shutdown(first).await;
    shutdown(second).await;
}

#[tokio::test]
async fn terminal_history_retirement_rolls_back_then_persists_holes_across_reopen() {
    let (temp, service, expected, group) = fixture().await;
    let cancelled = receipt(service.handle(APP, cancel(3, &expected)).await);
    let before = service.state.lock().await.clone();
    let (retained, bytes) = block_registry(&temp);
    error(service.handle(APP, retire(5)).await, "storage");
    state_equal(&service, &before).await;
    restore_registry(&temp, retained, &bytes);
    assert_eq!(receipt(service.handle(APP, query(3)).await), cancelled);
    assert_eq!(service.handle(APP, retire(5)).await, Response::Applied);
    assert!(
        service.state.lock().await.unregister_operations[APP][NAMESPACE]
            .operations
            .is_empty()
    );
    assert_eq!(
        service.state.lock().await.unregister_operations[APP][NAMESPACE].retired_through,
        5
    );
    assert_retained(&service, &group).await;
    shutdown(service).await;
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    for sequence in [1, 3, 5] {
        error(
            reopened.handle(APP, query(sequence)).await,
            "operation_retired",
        );
        error(
            reopened.handle(APP, unregister(sequence, &expected)).await,
            "operation_retired",
        );
        error(
            reopened.handle(APP, cancel(sequence, &expected)).await,
            "operation_retired",
        );
    }
    let current = binding(&reopened, APP).await;
    assert_ne!(current.provider_instance, expected.provider_instance);
    let applied = receipt(reopened.handle(APP, unregister(6, &current)).await);
    assert_eq!(applied.outcome, AppUnregisterOutcome::Applied);
    assert_eq!(
        applied.decision_provider_instance,
        current.provider_instance
    );
    assert_retained(&reopened, &group).await;
    shutdown(reopened).await;
}

#[tokio::test]
async fn bounded_history_never_evicts_an_existing_receipt_or_retirement_floor() {
    let (_temp, service, expected, group) = fixture().await;
    let template = receipt(service.handle(APP, cancel(1, &expected)).await);
    let baseline = service.state.lock().await.clone();
    // Seed exact finite owned state boundaries instead of thousands of repeated
    // backend registrations or unrelated registry writes.
    {
        let mut state = service.state.lock().await;
        let namespace = state
            .unregister_operations
            .get_mut(APP)
            .unwrap()
            .get_mut(NAMESPACE)
            .unwrap();
        for sequence in 2..=MAX_DURABLE_SESSIONS as u64 {
            let mut record = template.clone();
            record.operation_id.sequence = sequence;
            namespace.operations.insert(sequence, record);
        }
        assert!(valid_state(&state));
        service.persist(&state).unwrap();
    }
    let before = service.state.lock().await.clone();
    error(
        service
            .handle(APP, cancel(MAX_DURABLE_SESSIONS as u64 + 1, &expected))
            .await,
        "operation_limit",
    );
    error(
        service
            .handle(APP, unregister(MAX_DURABLE_SESSIONS as u64 + 1, &expected))
            .await,
        "operation_limit",
    );
    assert_eq!(
        receipt(service.handle(APP, cancel(1, &expected)).await),
        template
    );
    state_equal(&service, &before).await;
    for global in [false, true] {
        {
            let mut state = service.state.lock().await;
            *state = baseline.clone();
            state.unregister_operations.clear();
            let count = if global {
                MAX_DURABLE_SESSIONS
            } else {
                MAX_NAMESPACES_PER_APP
            };
            for index in 0..count {
                let app = if global {
                    format!("unregister-capacity.app{}", index / MAX_NAMESPACES_PER_APP)
                } else {
                    APP.into()
                };
                state.unregister_operations.entry(app).or_default().insert(
                    format!("{index:032x}"),
                    AppUnregisterNamespace {
                        account_public_key: ACCOUNT.into(),
                        retired_through: 1,
                        operations: BTreeMap::new(),
                    },
                );
            }
            assert!(valid_state(&state));
            service.persist(&state).unwrap();
        }
        let before = service.state.lock().await.clone();
        error(
            service.handle(APP, cancel(2, &expected)).await,
            "operation_limit",
        );
        error(service.handle(APP, retire(2)).await, "operation_limit");
        state_equal(&service, &before).await;
    }
    assert_retained(&service, &group).await;
    shutdown(service).await;
}

fn owned_pending_worker() -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    struct Closed(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for Closed {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }
    let (started, ready) = tokio::sync::oneshot::channel();
    let (closed, receipt) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _closed = Closed(Some(closed));
        let _ = started.send(());
        std::future::pending::<()>().await;
    });
    (task, ready, receipt)
}

#[tokio::test]
async fn committed_old_unregister_cleanup_preserves_a_reregistered_forward_generation() {
    for idempotent in [false, true] {
        let (temp, service, expected, group) = fixture().await;
        // Never delete evidence while an assertion/timeout can skip cleanup.
        let retained_path = temp.keep();
        let (mut old, mut old_ready, mut old_closed) = owned_pending_worker();
        let (mut orphan, mut orphan_ready, mut orphan_closed) = owned_pending_worker();
        let (mut replacement, mut replacement_ready, mut replacement_closed) =
            owned_pending_worker();
        let mut old_joined = false;
        let mut orphan_joined = false;
        let mut removal: Option<tokio::task::JoinHandle<Response>> = None;
        let hook = Arc::new(app_unregister::CleanupHook::default());
        let exercise = tokio::time::timeout(
            Duration::from_secs(20),
            catch_fixture_panic(async {
                for ready in [&mut old_ready, &mut orphan_ready, &mut replacement_ready] {
                    tokio::time::timeout(Duration::from_secs(5), ready)
                        .await
                        .expect("owned worker started")
                        .expect("worker start receipt");
                }
                {
                    let mut forwards = service.local_forwards.lock().await;
                    // Deliberately no durable session rows: the ownership snapshot must
                    // cover terminal/orphan map owners as well as removed session IDs.
                    forwards.insert(
                        "old-forward".into(),
                        LocalForwardTask {
                            session_id: "old-session".into(),
                            app_id: APP.into(),
                            abort: old.abort_handle(),
                        },
                    );
                    forwards.insert(
                        "old-orphan".into(),
                        LocalForwardTask {
                            session_id: "orphan-session".into(),
                            app_id: APP.into(),
                            abort: orphan.abort_handle(),
                        },
                    );
                }
                *service.unregister_cleanup_hook.lock().unwrap() = Some(hook.clone());
                let removing = service.clone();
                let request = if idempotent {
                    unregister(1, &expected)
                } else {
                    Request::UnregisterApp
                };
                removal = Some(tokio::spawn(
                    async move { removing.handle(APP, request).await },
                ));
                tokio::time::timeout(Duration::from_secs(5), hook.reached.notified())
                    .await
                    .expect("old registration committed before cleanup");
                assert_eq!(
                    service
                        .handle(APP, Request::GetAppRegistrationBinding)
                        .await,
                    Response::AppRegistrationBinding(None)
                );
                assert!(matches!(
                    service
                        .handle(APP, Request::RegisterApp(registration()))
                        .await,
                    Response::App(_)
                ));
                let replacement_binding = binding(&service, APP).await;
                assert_eq!(replacement_binding.app, expected.app);
                assert_ne!(
                    replacement_binding.registration_revision,
                    expected.registration_revision
                );
                let replacement_id = replacement.id();
                service.local_forwards.lock().await.insert(
                    "replacement-forward".into(),
                    LocalForwardTask {
                        session_id: "replacement-session".into(),
                        app_id: APP.into(),
                        abort: replacement.abort_handle(),
                    },
                );
                hook.release.notify_one();
                let response =
                    tokio::time::timeout(Duration::from_secs(5), removal.as_mut().unwrap())
                        .await
                        .expect("unregister cleanup completed");
                removal.take(); // Completed handle must never be polled a second time.
                let response = response.expect("unregister task joined");
                if idempotent {
                    assert_eq!(receipt(response).outcome, AppUnregisterOutcome::Applied);
                } else {
                    assert_eq!(response, Response::Applied);
                }
                for (task, closed, joined) in [
                    (&mut old, &mut old_closed, &mut old_joined),
                    (&mut orphan, &mut orphan_closed, &mut orphan_joined),
                ] {
                    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut *task)
                        .await
                        .expect("old worker joined");
                    *joined = true;
                    assert!(outcome.unwrap_err().is_cancelled());
                    tokio::time::timeout(Duration::from_secs(5), closed)
                        .await
                        .expect("old worker destruction observed")
                        .unwrap();
                }
                assert!(!replacement.is_finished());
                {
                    let forwards = service.local_forwards.lock().await;
                    assert_eq!(forwards.len(), 1);
                    assert_eq!(forwards["replacement-forward"].abort.id(), replacement_id);
                }
                assert_eq!(binding(&service, APP).await, replacement_binding);
                assert_retained(&service, &group).await;
            }),
        )
        .await;

        // This path runs after success, timeout or assertion panic. It retains
        // every handle, releases the barrier and reconciles the same removal.
        let mut cleanup_errors = Vec::new();
        *service
            .unregister_cleanup_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        hook.release.notify_one();
        if let Some(task) = removal.as_mut() {
            match tokio::time::timeout(Duration::from_secs(5), &mut *task).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => cleanup_errors.push(format!("unregister task failed: {error}")),
                Err(_) => {
                    cleanup_errors
                        .push("unregister did not finish normally after gate release".into());
                    task.abort();
                    let outcome = task.await;
                    cleanup_errors.push(format!(
                        "owned unregister task aborted and joined: {outcome:?}"
                    ));
                }
            }
            removal.take();
        }
        for (task, joined) in [
            (&mut old, old_joined),
            (&mut orphan, orphan_joined),
            (&mut replacement, false),
        ] {
            if !joined {
                // These exact pending fixture tasks are exclusively owned.
                task.abort();
                if !task.await.as_ref().is_err_and(|error| error.is_cancelled()) {
                    cleanup_errors.push("unexpected owned worker terminal result".into());
                }
            }
        }
        // Replacement closure must be observed independently of sending abort.
        if !matches!(
            tokio::time::timeout(Duration::from_secs(5), &mut replacement_closed).await,
            Ok(Ok(()))
        ) {
            cleanup_errors.push("replacement destruction receipt not confirmed".into());
        }
        service.local_forwards.lock().await.clear(); // All enrolled workers joined above.
        match tokio::time::timeout(
            Duration::from_secs(10),
            catch_fixture_panic(shutdown(service.clone())),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => cleanup_errors.push("service shutdown assertion failed".into()),
            Err(_) => cleanup_errors.push("service shutdown remains unconfirmed".into()),
        }
        if !matches!(&exercise, Ok(Ok(()))) || !cleanup_errors.is_empty() {
            eprintln!(
                "fixture retained at {}; cleanup errors: {cleanup_errors:?}",
                retained_path.display()
            );
        }
        drop(service);
        match exercise {
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(error) => panic!("exercise timed out: {error}; cleanup: {cleanup_errors:?}"),
            Ok(Ok(())) => assert!(
                cleanup_errors.is_empty(),
                "cleanup failed: {cleanup_errors:?}"
            ),
        }
        std::fs::remove_dir_all(retained_path).expect("delete fully closed successful fixture");
    }
}

// Equivalent to catch_unwind on each Future::poll, without adding the optional
// desktop futures dependency to service tests. The borrowed owner stays outside.
async fn catch_fixture_panic<F: std::future::Future>(
    future: F,
) -> Result<F::Output, Box<dyn std::any::Any + Send>> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::future::Future::poll(future.as_mut(), cx)
        })) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(value)) => std::task::Poll::Ready(Ok(value)),
            Err(panic) => std::task::Poll::Ready(Err(panic)),
        }
    })
    .await
}
