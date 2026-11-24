// Private authored runtime regressions; root alone compiles/runs them.
// Fixtures use an ordinary owned loopback SDK endpoint and real backend worker,
// without a Swarm, user profiles, shared folders, or platform filesystem grants.
use super::*;
use centeral_sdk::managed_sync::{
    ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId,
};
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use std::time::Duration;

const APP: &str = "managed-runtime.fixture";
const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NAMESPACE: &str = "ab000000000000000000000000000001";
const SET_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ATTACHMENT: &str = "cccccccccccccccccccccccccccccccc";

fn operation(sequence: u64) -> ManagedSyncOperationId {
    ManagedSyncOperationId {
        namespace: NAMESPACE.into(),
        sequence,
    }
}
fn record(response: Response) -> ManagedSyncRequestRecord {
    match response {
        Response::ManagedFolderSync(record) => record,
        _ => panic!("unexpected managed record response kind"),
    }
}
fn expect_error<T>(result: Result<T, Box<Response>>, expected: &str) {
    match result.err().as_deref() {
        Some(Response::Error { code, .. }) => assert_eq!(code, expected),
        _ => panic!("expected managed error response kind"),
    }
}
async fn current(service: &CenteralService, sequence: u64) -> ManagedSyncRequestRecord {
    match service
        .handle(
            APP,
            Request::GetManagedFolderSync {
                operation_id: operation(sequence),
            },
        )
        .await
    {
        Response::ManagedFolderSyncOperation(Some(record)) => record,
        _ => panic!("request disappeared"),
    }
}
async fn fixture() -> (
    tempfile::TempDir,
    CenteralService,
    ServiceRuntime,
    ManagedSyncIntent,
) {
    let temp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert!(service.network.is_none());
    {
        let mut state = service.state.lock().await;
        state.local_public_key = ACCOUNT.into();
        service.persist(&state).unwrap();
    }
    assert!(matches!(
        service
            .handle(
                APP,
                Request::RegisterApp(AppRegistration {
                    display_name: "Owned runtime fixture".into(),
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
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: format!("sync/{SET_ID}/{suffix}"),
                    display_name: suffix.into(),
                    kind,
                    metadata: BTreeMap::from([
                        ("centeralsync.set_id".into(), SET_ID.into()),
                        ("centeralsync.alpha".into(), "true".into()),
                    ]),
                }),
            )
            .await;
        let Response::Resource(resource) = response else {
            panic!("owned bundle registration failed")
        };
        expected_bundle.push(resource);
    }
    let intent = ManagedSyncIntent {
        expected_account: ACCOUNT.into(),
        descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
            set_id: SET_ID.into(),
            name: "Owned files".into(),
        },
        expected_bundle,
        suggested_name: "Owned files".into(),
    };
    let runtime = bind_service_with_retirement_barrier(
        service.clone(),
        temp.path().join("runtime.endpoint"),
        None,
    )
    .await
    .unwrap();
    (temp, service, runtime, intent)
}
async fn request(
    service: &CenteralService,
    intent: &ManagedSyncIntent,
    sequence: u64,
) -> ManagedSyncRequestRecord {
    record(
        service
            .handle(
                APP,
                Request::RequestManagedFolderSync {
                    operation_id: operation(sequence),
                    intent: intent.clone(),
                },
            )
            .await,
    )
}
async fn approve(
    service: &CenteralService,
    runtime: &ServiceRuntime,
    intent: &ManagedSyncIntent,
) -> ManagedSyncLease {
    let pending = request(service, intent, 1).await;
    runtime
        .managed_sync_controller()
        .approve(&pending, ATTACHMENT.into(), ManagedSyncMode::SendReceive)
        .await
        .unwrap()
}
async fn shutdown(runtime: ServiceRuntime, service: &CenteralService, base: &Path) {
    // These service fixtures have no platform ledger or local scan/apply work.
    // Acknowledge only exact durable completion receipts, after actual finish.
    let completed = service
        .state
        .lock()
        .await
        .managed_sync_completed_cycles
        .clone();
    let controller = runtime.managed_sync_controller();
    for completion in completed {
        assert_eq!(
            controller
                .completed_cycle(&completion.receipt)
                .await
                .unwrap(),
            Some(completion.clone())
        );
        controller
            .acknowledge_cycle_completion(&completion.receipt)
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(15), runtime.shutdown())
        .await
        .expect("owned runtime shutdown did not complete");
    assert!(!base.join("runtime.endpoint").exists());
    assert!(
        service
            .managed_runtime
            .owners
            .lock()
            .unwrap()
            .values()
            .all(|owner| owner.tasks.is_finished() && owner.cycles.lock().unwrap().is_empty())
    );
    assert!(service.incoming_tunnel_tasks.lock().await.is_empty());
    assert!(service.local_forwards.lock().await.is_empty());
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
async fn wait_stopping(service: &CenteralService) -> ManagedSyncRequestRecord {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let record = current(service, 1).await;
            if record.status == ManagedSyncStatus::Stopping {
                break record;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Stop never closed admission")
}
fn preparation_paths(service: &CenteralService) -> Vec<PathBuf> {
    let directory = managed_preparation_dir(&service.base_path);
    match std::fs::read_dir(directory) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "intent")
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("owned preparation directory: {error}"),
    }
}

#[tokio::test]
async fn duplicate_attachment_identity_cannot_commit_an_invalid_registry() {
    let (temp, service, runtime, intent) = fixture().await;
    let first = approve(&service, &runtime, &intent).await;
    let second = request(&service, &intent, 2).await;
    let before = service.state.lock().await.clone();
    let disk = std::fs::read(state_path(temp.path())).unwrap();
    expect_error(
        runtime
            .managed_sync_controller()
            .approve(&second, ATTACHMENT.into(), ManagedSyncMode::SendReceive)
            .await,
        "managed_execution",
    );
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    assert!(managed_sync::valid_state(&*service.state.lock().await));
    let again = runtime
        .managed_sync_controller()
        .approve(
            first.record(),
            ATTACHMENT.into(),
            ManagedSyncMode::SendReceive,
        )
        .await
        .unwrap();
    assert_eq!(again.record(), first.record());
    runtime
        .managed_sync_controller()
        .stop(first.record())
        .await
        .unwrap();
    runtime
        .managed_sync_controller()
        .decline(&second)
        .await
        .unwrap();
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn stop_waits_for_the_live_platform_cycle_then_accepts_actual_finish() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    assert!(
        service
            .state
            .lock()
            .await
            .managed_sync_cycles
            .contains(&receipt)
    );
    let controller = runtime.managed_sync_controller();
    let expected = lease.record().clone();
    let stopping = tokio::spawn(async move { controller.stop(&expected).await });
    let pending = wait_stopping(&service).await;
    assert!(
        !stopping.is_finished(),
        "Stop completed while a real platform cycle was still live"
    );
    expect_error(lease.begin_cycle().await, "managed_execution");
    assert_eq!(
        service.state.lock().await.managed_sync_cycles,
        vec![receipt]
    );
    cycle.finish(Ok(())).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(3), stopping)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, ManagedSyncStatus::Stopped);
    assert!(stopped.revision > pending.revision);
    assert!(service.state.lock().await.managed_sync_cycles.is_empty());
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn unfinished_cycle_drop_retains_debt_and_only_exact_recovery_can_clear_it() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    drop(cycle);
    let controller = runtime.managed_sync_controller();
    expect_error(
        controller.stop(lease.record()).await,
        "managed_cleanup_pending",
    );
    let stopping = current(&service, 1).await;
    assert_eq!(stopping.status, ManagedSyncStatus::Stopping);
    assert_eq!(
        controller.recovery_receipt(&stopping).await.unwrap(),
        Some(receipt.clone())
    );
    let mut wrong = receipt.clone();
    wrong.nonce = "ef".repeat(16);
    expect_error(
        controller.recover_cycle(&stopping, &wrong).await,
        "managed_execution",
    );
    let recovery = controller.recover_cycle(&stopping, &receipt).await.unwrap();
    expect_error(
        controller.recover_cycle(&stopping, &receipt).await,
        "managed_execution",
    );
    drop(recovery);
    assert!(
        service
            .state
            .lock()
            .await
            .managed_sync_cycles
            .contains(&receipt)
    );
    let recovery = controller.recover_cycle(&stopping, &receipt).await.unwrap();
    // No local platform work occurred in this fixture. The error represents an
    // explicit unresolved local cleanup report, not a successful acknowledgement.
    expect_error(
        recovery
            .finish(Err("owned cleanup still pending".into()))
            .await,
        "managed_cleanup_pending",
    );
    assert!(
        service
            .state
            .lock()
            .await
            .managed_sync_cycles
            .contains(&receipt)
    );
    let recovery = controller.recover_cycle(&stopping, &receipt).await.unwrap();
    recovery.finish(Ok(())).await.unwrap();
    assert!(service.state.lock().await.managed_sync_cycles.is_empty());
    assert_eq!(
        controller.stop(&stopping).await.unwrap().status,
        ManagedSyncStatus::Stopped
    );
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn real_reopen_retains_a_saved_process_loss_cycle_until_recovery_acknowledgement() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    let approved = lease.record().clone();
    let crash_snapshot = std::fs::read(state_path(temp.path())).unwrap();
    drop(cycle);
    let controller = runtime.managed_sync_controller();
    controller
        .recover_cycle(&approved, &receipt)
        .await
        .unwrap()
        .finish(Ok(()))
        .await
        .unwrap();
    controller.stop(&approved).await.unwrap();
    shutdown(runtime, &service, temp.path()).await;
    drop(controller);
    drop(lease);
    drop(service);
    // Model process loss by restoring ONLY this owned temp registry snapshot,
    // captured from real begin_cycle. The original runtime closed normally;
    // this does not claim an actual process crash or unjoined-owner cleanup.
    std::fs::write(state_path(temp.path()), &crash_snapshot).unwrap();
    let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert_eq!(
        reopened.state.lock().await.managed_sync_cycles,
        vec![receipt.clone()]
    );
    let new_runtime = bind_service_with_retirement_barrier(
        reopened.clone(),
        temp.path().join("runtime.endpoint"),
        None,
    )
    .await
    .unwrap();
    let controller = new_runtime.managed_sync_controller();
    assert_ne!(
        controller.provider_instance().unwrap(),
        receipt.provider_instance
    );
    assert!(reopened.managed_runtime.owners.lock().unwrap().is_empty());
    let closure = reopened.managed_runtime.shutdown(&reopened.state).await;
    assert!(
        closure.is_err(),
        "fresh owner-free shutdown ignored a durable active cycle"
    );
    assert!(reopened.managed_runtime.owners.lock().unwrap().is_empty());
    let still_approved = current(&reopened, 1).await;
    assert_eq!(still_approved, approved);
    assert_eq!(
        controller.recovery_receipt(&still_approved).await.unwrap(),
        Some(receipt.clone())
    );
    controller
        .recover_cycle(&still_approved, &receipt)
        .await
        .unwrap()
        .finish(Ok(()))
        .await
        .unwrap();
    shutdown(new_runtime, &reopened, temp.path()).await;
}

#[tokio::test]
async fn completed_reply_admits_next_data_call_before_retained_task_returns() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let owner = lease.owner.clone();
    let hook = Arc::new(ManagedReplyTestHook::default());
    *service.managed_runtime.reply_test_hook.lock().unwrap() = Some(hook.clone());
    let payload = b"sequential managed calls must observe this exact owned payload";
    let observed = tokio::time::timeout(Duration::from_secs(15), async {
        if !matches!(
            cycle
                .execute(ManagedSyncOperation::FilePut {
                    path: "reply-boundary.bin".into(),
                    bytes: payload.to_vec(),
                })
                .await,
            Ok(ManagedSyncReply::Applied)
        ) {
            return Err("first actual managed write failed");
        }
        hook.replied.notified().await;
        if owner.tasks.is_finished() {
            return Err("post-reply barrier did not retain the original task");
        }
        // Hold the first task after its actual reply. The next operation must
        // succeed without waiting for that task's return, sleeping or retrying.
        match cycle
            .execute(ManagedSyncOperation::FileGet {
                path: "reply-boundary.bin".into(),
            })
            .await
        {
            Ok(ManagedSyncReply::Value(Some(bytes))) if bytes.as_slice() == payload => Ok(()),
            _ => Err("completed write did not admit the next exact payload read"),
        }
    })
    .await;

    // Release the fixture barrier even on an operation error/timeout, then join
    // retained work and perform ordinary cycle/Provider cleanup before failing.
    hook.release.notify_one();
    let _ = service
        .managed_runtime
        .reply_test_hook
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !owner.tasks.is_finished() {
            tokio::task::yield_now().await;
        }
        let finished = cycle.finish(Ok(())).await;
        let stopped = runtime.managed_sync_controller().stop(lease.record()).await;
        shutdown(runtime, &service, temp.path()).await;
        assert!(finished.is_ok(), "owned cycle did not finish");
        assert!(stopped.is_ok(), "owned attachment did not stop");
    })
    .await
    .expect("post-reply fixture cleanup must join within its bound");
    observed
        .expect("actual sequential managed operations must finish within their bound")
        .expect("a completed operation must release admission before publishing its reply");
}

#[tokio::test]
async fn cancelled_caller_cannot_queue_more_three_megabyte_owned_operations() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = Arc::new(lease.begin_cycle().await.unwrap());
    let owner = lease.owner.clone();
    let held = owner.serial.lock().await;
    let initial_budget = service.managed_runtime.payload_budget.available_permits();
    let caller_cycle = cycle.clone();
    let caller = tokio::spawn(async move {
        caller_cycle
            .execute(ManagedSyncOperation::FilePut {
                path: "bounded.bin".into(),
                bytes: vec![0x5a; MAX_LOCAL_BINARY_PAYLOAD_BYTES],
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while owner.admission.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        service.managed_runtime.payload_budget.available_permits(),
        initial_budget - MAX_LOCAL_BINARY_PAYLOAD_BYTES
    );
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(
        !owner.tasks.is_finished(),
        "cancelled caller lost the retained operation owner"
    );
    for _ in 0..4 {
        expect_error(
            cycle
                .execute(ManagedSyncOperation::FilePut {
                    path: "must-not-queue.bin".into(),
                    bytes: vec![0x6b; MAX_LOCAL_BINARY_PAYLOAD_BYTES],
                })
                .await,
            "managed_execution",
        );
        assert_eq!(
            service.managed_runtime.payload_budget.available_permits(),
            initial_budget - MAX_LOCAL_BINARY_PAYLOAD_BYTES
        );
        assert_eq!(owner.admission.available_permits(), 0);
    }
    drop(held);
    // is_finished reaps completed JoinSet entries; join() would additionally
    // close future task admission, which is reserved for the eventual Stop.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !owner.tasks.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(owner.admission.available_permits(), 1);
    assert_eq!(
        service.managed_runtime.payload_budget.available_permits(),
        initial_budget
    );
    assert!(owner.debt.lock().unwrap().is_empty());
    match cycle
        .execute(ManagedSyncOperation::FileGet {
            path: "bounded.bin".into(),
        })
        .await
        .unwrap()
    {
        ManagedSyncReply::Value(Some(bytes)) => {
            assert_eq!(bytes, vec![0x5a; MAX_LOCAL_BINARY_PAYLOAD_BYTES])
        }
        _ => panic!("retained operation did not produce the exact owned payload"),
    }
    match cycle
        .execute(ManagedSyncOperation::FileGet {
            path: "must-not-queue.bin".into(),
        })
        .await
        .unwrap()
    {
        ManagedSyncReply::Value(None) => {}
        _ => panic!("rejected operation created data"),
    }
    Arc::try_unwrap(cycle)
        .ok()
        .expect("caller still owns cycle")
        .finish(Ok(()))
        .await
        .unwrap();
    runtime
        .managed_sync_controller()
        .stop(lease.record())
        .await
        .unwrap();
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn unadmitted_preparation_is_not_recovered_and_changed_bundle_blocks_queue_commit() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = Arc::new(lease.begin_cycle().await.unwrap());
    let hook = Arc::new(ManagedAdmissionTestHook::default());
    *service.managed_runtime.admission_test_hook.lock().unwrap() = Some(hook.clone());
    let writer_cycle = cycle.clone();
    let writer = tokio::spawn(async move {
        writer_cycle
            .execute(ManagedSyncOperation::FilePut {
                path: "not-admitted.txt".into(),
                bytes: b"owned candidate".to_vec(),
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), hook.entered.notified())
        .await
        .unwrap();
    let paths = preparation_paths(&service);
    assert_eq!(paths.len(), 1);
    let prepared = std::fs::read(&paths[0]).unwrap();
    assert!(
        list_file_mutation_intent_paths(&service.base_path)
            .unwrap()
            .is_empty()
    );
    service.recover_file_mutation_intents().await.unwrap();
    assert_eq!(
        std::fs::read(&paths[0]).unwrap(),
        prepared,
        "ordinary recovery consumed an unadmitted preparation"
    );
    let original = intent
        .expected_bundle
        .iter()
        .find(|record| record.kind == ResourceKind::Hyperdrive)
        .unwrap()
        .clone();
    {
        let mut state = service.state.lock().await;
        state
            .resources
            .iter_mut()
            .find(|record| record.key == original.key)
            .unwrap()
            .public_key = "dd".repeat(32);
        service.persist(&state).unwrap();
    }
    hook.release.notify_one();
    expect_error(
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .unwrap()
            .unwrap(),
        "storage",
    );
    assert!(preparation_paths(&service).is_empty());
    assert!(
        list_file_mutation_intent_paths(&service.base_path)
            .unwrap()
            .is_empty()
    );
    *service.managed_runtime.admission_test_hook.lock().unwrap() = None;
    {
        let mut state = service.state.lock().await;
        let destination = state
            .resources
            .iter_mut()
            .find(|record| record.key == original.key)
            .unwrap();
        *destination = original;
        service.persist(&state).unwrap();
    }
    match cycle
        .execute(ManagedSyncOperation::FileGet {
            path: "not-admitted.txt".into(),
        })
        .await
        .unwrap()
    {
        ManagedSyncReply::Value(None) => {}
        _ => panic!("unadmitted managed write changed the backend"),
    }
    assert!(matches!(
        cycle
            .execute(ManagedSyncOperation::FilePut {
                path: "admitted.txt".into(),
                bytes: b"actual admitted bytes".to_vec()
            })
            .await
            .unwrap(),
        ManagedSyncReply::Applied
    ));
    match cycle
        .execute(ManagedSyncOperation::FileGet {
            path: "admitted.txt".into(),
        })
        .await
        .unwrap()
    {
        ManagedSyncReply::Value(Some(bytes)) => assert_eq!(bytes, b"actual admitted bytes"),
        _ => panic!("admitted backend write missing"),
    }
    assert!(preparation_paths(&service).is_empty());
    assert!(
        list_file_mutation_intent_paths(&service.base_path)
            .unwrap()
            .is_empty()
    );
    Arc::try_unwrap(cycle)
        .ok()
        .expect("writer still owns cycle")
        .finish(Ok(()))
        .await
        .unwrap();
    runtime
        .managed_sync_controller()
        .stop(lease.record())
        .await
        .unwrap();
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn exact_revision_account_and_resource_bindings_are_revalidated_before_new_cycles() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let baseline = service.state.lock().await.clone();
    for case in 0..3 {
        {
            let mut state = service.state.lock().await;
            *state = baseline.clone();
            match case {
                0 => {
                    state
                        .managed_sync_requests
                        .get_mut(APP)
                        .unwrap()
                        .get_mut(NAMESPACE)
                        .unwrap()
                        .records
                        .get_mut(&1)
                        .unwrap()
                        .revision += 1
                }
                1 => state.local_public_key = "ee".repeat(32),
                2 => state.resources[0].public_key = "ff".repeat(32),
                _ => unreachable!(),
            }
        }
        let before = service.state.lock().await.clone();
        expect_error(
            lease.begin_cycle().await,
            match case {
                1 => "managed_account",
                2 => "managed_bundle_changed",
                _ => "managed_execution",
            },
        );
        state_equal(&service, &before).await;
        assert!(service.state.lock().await.managed_sync_cycles.is_empty());
    }
    {
        let mut state = service.state.lock().await;
        *state = baseline;
    }
    let paused = runtime
        .managed_sync_controller()
        .pause(lease.record())
        .await
        .unwrap();
    let read_only = runtime
        .managed_sync_controller()
        .resume(&paused, ManagedSyncMode::ReceiveOnly)
        .await
        .unwrap();
    expect_error(lease.begin_cycle().await, "managed_execution");
    let cycle = read_only.begin_cycle().await.unwrap();
    expect_error(
        cycle
            .execute(ManagedSyncOperation::FilePut {
                path: "forbidden.txt".into(),
                bytes: b"never upload".to_vec(),
            })
            .await,
        "managed_execution",
    );
    cycle.finish(Ok(())).await.unwrap();
    runtime
        .managed_sync_controller()
        .stop(read_only.record())
        .await
        .unwrap();
    shutdown(runtime, &service, temp.path()).await;
}

async fn wait_status(
    service: &CenteralService,
    status: ManagedSyncStatus,
) -> ManagedSyncRequestRecord {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let record = current(service, 1).await;
            if record.status == status {
                break record;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("managed transition never reached its intended status")
}

#[tokio::test]
async fn pause_waiter_cancellation_is_retryable_and_external_cancel_wins_over_pause() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    let controller = runtime.managed_sync_controller();
    let waiter = controller.clone();
    let expected = lease.record().clone();
    let pausing = tokio::spawn(async move { waiter.pause(&expected).await });
    let paused_intent = wait_status(&service, ManagedSyncStatus::Pausing).await;
    assert!(!pausing.is_finished());
    pausing.abort();
    assert!(pausing.await.unwrap_err().is_cancelled());
    cycle.finish(Ok(())).await.unwrap();
    let queried = current(&service, 1).await;
    assert_eq!(queried, paused_intent);
    let paused = controller.pause(&queried).await.unwrap();
    assert_eq!(paused.status, ManagedSyncStatus::Paused);
    controller
        .acknowledge_cycle_completion(&receipt)
        .await
        .unwrap();
    let resumed = controller
        .resume(&paused, ManagedSyncMode::SendReceive)
        .await
        .unwrap();
    let cycle = resumed.begin_cycle().await.unwrap();
    let waiter = controller.clone();
    let expected = resumed.record().clone();
    let pausing = tokio::spawn(async move { waiter.pause(&expected).await });
    let paused_intent = wait_status(&service, ManagedSyncStatus::Pausing).await;
    let stopping = record(
        service
            .handle(
                APP,
                Request::CancelManagedFolderSync {
                    operation_id: operation(1),
                    expected_revision: paused_intent.revision,
                },
            )
            .await,
    );
    assert_eq!(stopping.status, ManagedSyncStatus::Stopping);
    cycle.finish(Ok(())).await.unwrap();
    expect_error(
        tokio::time::timeout(Duration::from_secs(3), pausing)
            .await
            .unwrap()
            .unwrap(),
        "managed_execution",
    );
    assert_eq!(current(&service, 1).await, stopping);
    expect_error(controller.pause(&paused_intent).await, "managed_execution");
    assert_eq!(
        controller.stop(&stopping).await.unwrap().status,
        ManagedSyncStatus::Stopped
    );
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn shutdown_snapshot_excludes_late_begin_and_recovery_enrollment() {
    for recovery_case in [false, true] {
        let (temp, service, runtime, intent) = fixture().await;
        let lease = approve(&service, &runtime, &intent).await;
        let controller = runtime.managed_sync_controller();
        let receipt = if recovery_case {
            let cycle = lease.begin_cycle().await.unwrap();
            let receipt = cycle.receipt().clone();
            drop(cycle);
            Some(receipt)
        } else {
            None
        };
        let held = service.state.lock().await;
        let (started, observed) = tokio::sync::oneshot::channel();
        let waiter_lease = lease.clone();
        let waiter_controller = controller.clone();
        let waiter_receipt = receipt.clone();
        let admission = tokio::spawn(async move {
            started.send(()).unwrap();
            if let Some(receipt) = waiter_receipt {
                waiter_controller
                    .recover_cycle(waiter_lease.record(), &receipt)
                    .await
                    .map(|owner| {
                        drop(owner);
                    })
            } else {
                waiter_lease.begin_cycle().await.map(|cycle| {
                    drop(cycle);
                })
            }
        });
        observed.await.unwrap();
        let shutdown_owner = service.managed_runtime.clone();
        let state = service.state.clone();
        let closure = tokio::spawn(async move { shutdown_owner.shutdown(&state).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !service
                .managed_runtime
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Closing took its enrollment snapshot while both contenders waited
        // for this exact state lock; neither could persist or enroll yet.
        drop(held);
        expect_error(
            tokio::time::timeout(Duration::from_secs(3), admission)
                .await
                .unwrap()
                .unwrap(),
            "managed_execution",
        );
        let closed = tokio::time::timeout(Duration::from_secs(3), closure)
            .await
            .unwrap()
            .unwrap();
        if let Some(receipt) = receipt {
            assert!(closed.is_err());
            assert_eq!(
                service.state.lock().await.managed_sync_cycles,
                vec![receipt.clone()]
            );
            controller
                .recover_cycle(lease.record(), &receipt)
                .await
                .unwrap()
                .finish(Ok(()))
                .await
                .unwrap();
        } else {
            assert!(closed.is_ok());
            assert!(service.state.lock().await.managed_sync_cycles.is_empty());
        }
        shutdown(runtime, &service, temp.path()).await;
    }
}

fn owned_preparation(
    resource: ResourceRecord,
    receipt: &ManagedSyncCycleReceipt,
) -> FileMutationIntent {
    FileMutationIntent {
        mutation_id: format!(
            "{:016x}{}{}{}",
            1,
            ACCOUNT,
            storage_id(&resource.key),
            "22".repeat(8)
        ),
        resource,
        path: "unpublished-recovery.txt".into(),
        operation: FileMutationIntentOperation::Put {
            content_sha256: hex::encode(Sha256::digest(b"not published")),
            size: 13,
        },
        owner_to_insert: None,
        resource_was_present: true,
        bootstrap_guard: None,
        emit_resource_event: false,
        canonicalize_aliases: false,
        managed_cycle: Some(receipt.clone()),
    }
}

#[tokio::test]
async fn exact_preparation_recovery_clears_known_journal_debt_but_not_unknown_operation_debt() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    let resource = intent
        .expected_bundle
        .iter()
        .find(|resource| resource.kind == ResourceKind::Hyperdrive)
        .unwrap()
        .clone();
    // Model the durable boundary after private preparation but before backend
    // admission. The real intent writer binds the actual cycle provenance.
    let handle = persist_file_mutation_intent_at(
        &service.base_path,
        service.state_key.as_ref(),
        &owned_preparation(resource, &receipt),
        true,
    )
    .unwrap();
    lease.owner.journal_debt(
        &receipt.nonce,
        "owned unadmitted preparation retained".into(),
    );
    drop(cycle);
    // Model interruption of the operation's completion guard. This is not a
    // claim that the backend panicked or that unknown work is recoverable.
    drop(CompletionGuard {
        owner: lease.owner.clone(),
        finished: false,
    });
    let controller = runtime.managed_sync_controller();
    expect_error(
        controller.stop(lease.record()).await,
        "managed_cleanup_pending",
    );
    let stopping = current(&service, 1).await;
    let recovery = controller.recover_cycle(&stopping, &receipt).await.unwrap();
    expect_error(recovery.finish(Ok(())).await, "managed_cleanup_pending");
    assert!(lease.owner.debt.lock().unwrap().contains_key("operation"));
    assert!(
        service
            .state
            .lock()
            .await
            .managed_sync_cycles
            .contains(&receipt)
    );
    assert!(
        service
            .state
            .lock()
            .await
            .managed_sync_completed_cycles
            .is_empty()
    );
    expect_error(controller.stop(&stopping).await, "managed_cleanup_pending");
    // Teardown removes ONLY this deliberately injected unknown marker. This
    // is not a production recovery API or an independent closure proof.
    assert!(
        lease
            .owner
            .debt
            .lock()
            .unwrap()
            .remove("operation")
            .is_some()
    );
    controller
        .recover_cycle(&stopping, &receipt)
        .await
        .unwrap()
        .finish(Ok(()))
        .await
        .unwrap();
    assert!(!handle.path.exists());
    assert!(
        !lease
            .owner
            .debt
            .lock()
            .unwrap()
            .contains_key(&format!("journal:{}", receipt.nonce))
    );
    assert!(service.state.lock().await.managed_sync_cycles.is_empty());
    assert_eq!(
        controller.stop(&stopping).await.unwrap().status,
        ManagedSyncStatus::Stopped
    );
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn malformed_cycle_is_rejected_before_startup_repair_rewrites_registry() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let mut snapshot = service.state.lock().await.clone();
    cycle.finish(Ok(())).await.unwrap();
    runtime
        .managed_sync_controller()
        .stop(lease.record())
        .await
        .unwrap();
    shutdown(runtime, &service, temp.path()).await;
    drop(lease);
    drop(service);
    let clean = std::fs::read(state_path(temp.path())).unwrap();
    // Ordinary startup would close this stale local-forward session and persist
    // the repair. The malformed cycle must reject the whole input first.
    snapshot.sessions.push(SessionRecord {
        id: "owned-startup-repair".into(),
        owner_app: APP.into(),
        target: Target::Account {
            public_key: "dd".repeat(32),
        },
        protocol: "fixture.forward".into(),
        transport: SessionTransport::ReliableStream,
        status: SessionStatus::Open,
        metadata: BTreeMap::from([("centeral.local_forward".into(), "true".into())]),
        created_at: 1,
    });
    assert!(valid_persisted_state_shape(&snapshot));
    snapshot.managed_sync_cycles[0].nonce = "malformed".into();
    assert!(!valid_persisted_state_shape(&snapshot));
    persist_state(temp.path(), &snapshot, None).unwrap();
    let malformed = std::fs::read(state_path(temp.path())).unwrap();
    match CenteralService::open(temp.path().to_path_buf()) {
        Err(_) => {}
        Ok(unexpected) => {
            unexpected.backends.shutdown().await.unwrap();
            panic!("loader accepted a malformed cycle before startup repair");
        }
    }
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), malformed);
    std::fs::write(state_path(temp.path()), clean).unwrap();
}

#[tokio::test]
async fn lost_finish_and_acknowledgement_replies_have_exact_durable_readback() {
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let approved = lease.record().clone();
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    // Discard the reply for the modeled caller, while the fixture oracle knows
    // actual finish completed. No platform scan or local ledger exists here.
    cycle.finish(Ok(())).await.unwrap();
    assert!(service.state.lock().await.managed_sync_cycles.is_empty());
    assert_eq!(
        service.state.lock().await.managed_sync_completed_cycles,
        vec![ManagedSyncCycleCompletion {
            receipt: receipt.clone(),
            acknowledged: false
        }]
    );
    // Completed-only history must permit real normal Provider shutdown without
    // erasing the outstanding platform acknowledgement.
    tokio::time::timeout(Duration::from_secs(15), runtime.shutdown())
        .await
        .unwrap();
    assert!(!temp.path().join("runtime.endpoint").exists());
    drop(lease);
    drop(service);
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    let runtime = bind_service_with_retirement_barrier(
        service.clone(),
        temp.path().join("runtime.endpoint"),
        None,
    )
    .await
    .unwrap();
    let controller = runtime.managed_sync_controller();
    let completion = controller.completed_cycle(&receipt).await.unwrap().unwrap();
    assert_eq!(completion.receipt, receipt);
    assert!(!completion.acknowledged);
    let renewed = controller.lease(&approved).await.unwrap();
    expect_error(renewed.begin_cycle().await, "managed_execution");
    let stopped = controller.stop(&approved).await.unwrap();
    assert_eq!(stopped.status, ManagedSyncStatus::Stopped);
    let retire = || Request::RetireManagedFolderSyncThrough {
        namespace: NAMESPACE.into(),
        through: 1,
    };
    assert!(matches!(service.handle(APP, retire()).await,
        Response::Error { code, .. } if code == "managed_request_active"));
    let before = service.state.lock().await.clone();
    let disk_before = std::fs::read(state_path(temp.path())).unwrap();
    let mut wrong = receipt.clone();
    wrong.nonce = "de".repeat(16);
    assert_eq!(controller.completed_cycle(&wrong).await.unwrap(), None);
    expect_error(
        controller.acknowledge_cycle_completion(&wrong).await,
        "managed_execution",
    );
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk_before);
    // Acknowledgement itself may lose its response. Its exact durable proof
    // remains queryable after another real close/reopen.
    controller
        .acknowledge_cycle_completion(&receipt)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), runtime.shutdown())
        .await
        .unwrap();
    assert!(!temp.path().join("runtime.endpoint").exists());
    drop(controller);
    drop(renewed);
    drop(service);
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    let runtime = bind_service_with_retirement_barrier(
        service.clone(),
        temp.path().join("runtime.endpoint"),
        None,
    )
    .await
    .unwrap();
    let controller = runtime.managed_sync_controller();
    let completion = controller.completed_cycle(&receipt).await.unwrap().unwrap();
    assert_eq!(completion.receipt, receipt);
    assert!(completion.acknowledged);
    controller
        .acknowledge_cycle_completion(&receipt)
        .await
        .unwrap();
    let before = service.state.lock().await.clone();
    let registry = state_path(temp.path());
    let retained = registry.with_extension("owned-completion-rollback");
    let bytes = std::fs::read(&registry).unwrap();
    std::fs::rename(&registry, &retained).unwrap();
    std::fs::create_dir(&registry).unwrap();
    assert!(matches!(service.handle(APP, retire()).await,
        Response::Error { code, .. } if code == "storage"));
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(&retained).unwrap(), bytes);
    std::fs::remove_dir(&registry).unwrap();
    std::fs::rename(retained, &registry).unwrap();
    assert_eq!(std::fs::read(&registry).unwrap(), bytes);
    assert_eq!(service.handle(APP, retire()).await, Response::Applied);
    assert!(
        service
            .state
            .lock()
            .await
            .managed_sync_completed_cycles
            .is_empty()
    );
    assert_eq!(
        service.state.lock().await.managed_sync_requests[APP][NAMESPACE].retired_through,
        1
    );
    shutdown(runtime, &service, temp.path()).await;
}

async fn exact_peer_report_sample(
    service: &CenteralService,
    intent: &ManagedSyncIntent,
) -> ManagedFolderReportSample {
    let resources: [ResourceRecord; 3] = intent.expected_bundle.clone().try_into().unwrap();
    let bundle =
        centeral_sdk::folder_run::FolderRunBundle::from_resources(APP, SET_ID, &resources).unwrap();
    let state = service.state.lock().await;
    service
        .sample_managed_folder_report(&state, &bundle, &resources)
        .unwrap()
}

#[tokio::test]
async fn peer_report_sample_reads_exact_existing_inventory_without_creating_an_owner() {
    use super::super::ManagedLocalRunStatus as Status;
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    drop(lease);
    // A controlled loaded-approval fixture before its executor is attached.
    service.managed_runtime.owners.lock().unwrap().clear();
    let before = service.state.lock().await.clone();
    let disk = std::fs::read(state_path(temp.path())).unwrap();
    let sample = exact_peer_report_sample(&service, &intent).await;
    assert_eq!(sample.query(), &Status::Unknown);
    {
        let state = service.state.lock().await;
        assert_eq!(
            service.with_current_managed_folder_report(&state, &sample, |query| {
                assert!(service.state.try_lock().is_err());
                assert!(service.managed_runtime.enrollment.try_lock().is_err());
                assert!(service.managed_runtime.owners.try_lock().is_err());
                assert!(service.managed_runtime.reports.try_lock().is_err());
                query
            }),
            Some(Status::Unknown)
        );
    }
    assert!(service.managed_runtime.owners.lock().unwrap().is_empty());
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk);
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn peer_report_sample_cannot_commit_after_a_new_cycle_or_descriptor_change() {
    use super::super::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    cycle
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    acknowledge_report_cycle(&runtime, &receipt).await;
    let sample = exact_peer_report_sample(&service, &intent).await;
    assert!(matches!(
        sample.query(),
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    {
        let state = service.state.lock().await;
        assert_eq!(
            service.with_current_managed_folder_report(&state, &sample, |_| true),
            Some(true)
        );
        let resources: [ResourceRecord; 3] = intent.expected_bundle.clone().try_into().unwrap();
        let bundle =
            centeral_sdk::folder_run::FolderRunBundle::from_resources(APP, SET_ID, &resources)
                .unwrap();
        let mut changed = resources.clone();
        changed[0].display_name.push_str(" changed");
        let wrong = service
            .sample_managed_folder_report(&state, &bundle, &changed)
            .unwrap();
        assert_eq!(
            wrong.query(),
            &Status::Unknown,
            "keys alone do not bind exact descriptors"
        );
        assert_eq!(
            service.with_current_managed_folder_report(&state, &sample, |_| true),
            Some(true)
        );
    }
    let next = lease.begin_cycle().await.unwrap();
    let receipt = next.receipt().clone();
    {
        let state = service.state.lock().await;
        assert_eq!(
            service.with_current_managed_folder_report(&state, &sample, |_| panic!(
                "stale completion committed"
            )),
            None::<()>
        );
    }
    next.finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    acknowledge_report_cycle(&runtime, &receipt).await;
    {
        let state = service.state.lock().await;
        assert_eq!(
            service.with_current_managed_folder_report(&state, &sample, |_| true),
            None
        );
    }
    let current = exact_peer_report_sample(&service, &intent).await;
    let original = {
        let mut state = service.state.lock().await;
        let original = state.resources[0].clone();
        state.resources[0].display_name.push_str(" changed");
        service.persist(&state).unwrap();
        original
    };
    {
        let mut state = service.state.lock().await;
        state.resources[0] = original;
        service.persist(&state).unwrap();
        assert_eq!(
            service.with_current_managed_folder_report(&state, &current, |_| true),
            None,
            "no query during descriptor ABA is needed to invalidate the sample"
        );
    }
    drop(lease);
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn peer_report_sample_rejects_ambiguity_restore_and_account_epoch_aba() {
    use super::super::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let (temp, service, runtime, intent) = fixture().await;
    let first = approve(&service, &runtime, &intent).await;
    let cycle = first.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    cycle
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    acknowledge_report_cycle(&runtime, &receipt).await;
    let original_sample = exact_peer_report_sample(&service, &intent).await;
    let mut second = request(&service, &intent, 2).await;
    // Internal ambiguity inventory fixture, not public approval acceptance.
    second.status = ManagedSyncStatus::Approved;
    second.attachment_id = Some("ee".repeat(16));
    second.selected_mode = Some(ManagedSyncMode::SendReceive);
    second.revision += 1;
    {
        let mut state = service.state.lock().await;
        persist_transition(&service, &mut state, second.clone()).unwrap();
    }
    let retained_second = service.managed_runtime.owner(&second).unwrap();
    assert_eq!(
        exact_peer_report_sample(&service, &intent).await.query(),
        &Status::Unknown
    );
    runtime
        .managed_sync_controller()
        .stop(&second)
        .await
        .unwrap();
    drop(retained_second);
    let restored = exact_peer_report_sample(&service, &intent).await;
    assert!(
        matches!(
            restored.query(),
            Status::Current {
                observation: Observation::LocalCompleted(_),
                ..
            }
        ),
        "sample invalidation must not retire the legitimate first owner's report or run handles"
    );
    {
        let state = service.state.lock().await;
        assert_eq!(
            service.with_current_managed_folder_report(&state, &original_sample, |_| true),
            None
        );
        assert_eq!(
            service.with_current_managed_folder_report(&state, &restored, |_| true),
            Some(true)
        );
    }
    service.set_local_public_key("dd".repeat(32)).await.unwrap();
    service.set_local_public_key(ACCOUNT.into()).await.unwrap();
    {
        let state = service.state.lock().await;
        assert_eq!(
            service.with_current_managed_folder_report(&state, &restored, |_| true),
            None
        );
    }
    let current_unknown = exact_peer_report_sample(&service, &intent).await;
    assert_eq!(current_unknown.query(), &Status::Unknown);
    drop(first);
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn controller_local_reports_observe_existing_owners_without_leasing_or_writing() {
    use super::super::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let (temp, service, runtime, intent) = fixture().await;
    let initial = approve(&service, &runtime, &intent).await;
    let record = initial.record().clone();
    drop(initial);
    // Model a loaded approval before its executor is attached, without a cycle.
    // A read-only refresh must not recreate the real ExecutionOwner.
    service.managed_runtime.owners.lock().unwrap().clear();
    let before = service.state.lock().await.clone();
    let disk_before = std::fs::read(state_path(temp.path())).unwrap();
    let controller = runtime.managed_sync_controller();
    assert_eq!(
        controller
            .local_run_statuses(std::slice::from_ref(&record))
            .await
            .unwrap(),
        vec![Status::Unknown]
    );
    assert!(controller.local_run_statuses(&[]).await.unwrap().is_empty());
    assert!(
        controller
            .local_run_statuses(&vec![record.clone(); 65])
            .await
            .is_err()
    );
    assert!(service.managed_runtime.owners.lock().unwrap().is_empty());
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk_before);

    let lease = controller.lease(&record).await.unwrap();
    let cycle = lease.begin_cycle().await.unwrap();
    let receipt = cycle.receipt().clone();
    assert!(matches!(
        controller
            .local_run_statuses(std::slice::from_ref(&record))
            .await
            .unwrap()
            .as_slice(),
        [Status::Current {
            observation: Observation::Running,
            ..
        }]
    ));
    cycle
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    acknowledge_report_cycle(&runtime, &receipt).await;
    let before = service.state.lock().await.clone();
    let disk_before = std::fs::read(state_path(temp.path())).unwrap();
    let mut stale = record.clone();
    stale.revision += 1;
    let observed = controller
        .local_run_statuses(&[record.clone(), stale])
        .await
        .unwrap();
    assert!(matches!(
        &observed[0],
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    assert_eq!(observed[1], Status::Unknown);
    assert_eq!(service.managed_runtime.owners.lock().unwrap().len(), 1);
    state_equal(&service, &before).await;
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk_before);
    drop(controller);
    drop(lease);
    shutdown(runtime, &service, temp.path()).await;
}

fn local_completion(intent: &ManagedSyncIntent) -> centeral_sdk::folder_run::FolderRunCompletion {
    centeral_sdk::folder_run::FolderRunCompletion {
        bundle: centeral_sdk::folder_run::FolderRunBundle::from_resources(
            APP,
            SET_ID,
            &intent.expected_bundle,
        )
        .unwrap(),
        mode: ManagedSyncMode::SendReceive,
        checkpoint: [7; 32],
        logical_entries: 1,
        uploaded: 1,
        downloaded: 0,
        deleted_local: 0,
        deleted_remote: 0,
        conflicts: 0,
        preserved_local: 0,
    }
}
async fn acknowledge_report_cycle(runtime: &ServiceRuntime, receipt: &ManagedSyncCycleReceipt) {
    runtime
        .managed_sync_controller()
        .acknowledge_cycle_completion(receipt)
        .await
        .unwrap();
}

// This tests the real Provider/lease/finish boundary with a supplied local
// observation. It does not claim that this fixture scanned or applied files.
#[tokio::test]
async fn local_report_survives_its_cycle_but_not_unreported_successor_or_account_aba() {
    use super::super::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let first = lease.begin_cycle().await.unwrap();
    let receipt = first.receipt().clone();
    assert!(matches!(
        lease.local_run_status().await,
        Status::Current {
            observation: Observation::Running,
            ..
        }
    ));
    first
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    assert!(matches!(
        lease.local_run_status().await,
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    acknowledge_report_cycle(&runtime, &receipt).await;
    // The retained ExecutionOwner remains between runs; old success stops being
    // current as soon as the real next cycle starts.
    let second = lease.begin_cycle().await.unwrap();
    let receipt = second.receipt().clone();
    assert!(matches!(
        lease.local_run_status().await,
        Status::Current {
            observation: Observation::Running,
            ..
        }
    ));
    second.finish(Ok(())).await.unwrap();
    assert_eq!(lease.local_run_status().await, Status::Unknown);
    acknowledge_report_cycle(&runtime, &receipt).await;

    let third = lease.begin_cycle().await.unwrap();
    let receipt = third.receipt().clone();
    service.set_local_public_key("dd".repeat(32)).await.unwrap();
    assert_eq!(lease.local_run_status().await, Status::Unknown);
    service.set_local_public_key(ACCOUNT.into()).await.unwrap();
    third
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    assert_eq!(
        lease.local_run_status().await,
        Status::Unknown,
        "A-B-A must not revive the original report token"
    );
    acknowledge_report_cycle(&runtime, &receipt).await;
    let fourth = lease.begin_cycle().await.unwrap();
    fourth
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    assert!(matches!(
        lease.local_run_status().await,
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    drop(lease);
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn rejected_report_preserves_ordinary_finish_and_revoked_binding_stays_unknown() {
    use super::super::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let (temp, service, runtime, intent) = fixture().await;
    let lease = approve(&service, &runtime, &intent).await;
    let first = lease.begin_cycle().await.unwrap();
    let receipt = first.receipt().clone();
    let mut wrong = local_completion(&intent);
    wrong.mode = ManagedSyncMode::ReceiveOnly;
    // Reporting rejection must neither fail clean shutdown nor request a data retry.
    first
        .finish_with_observation(Ok(()), Some(wrong))
        .await
        .unwrap();
    assert!(
        runtime
            .managed_sync_controller()
            .completed_cycle(&receipt)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(lease.local_run_status().await, Status::Unknown);
    acknowledge_report_cycle(&runtime, &receipt).await;
    let second = lease.begin_cycle().await.unwrap();
    let receipt = second.receipt().clone();
    second
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    assert!(matches!(
        lease.local_run_status().await,
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    {
        let state = service.state.lock().await;
        service.persist(&state).unwrap();
    }
    assert!(
        matches!(
            lease.local_run_status().await,
            Status::Current {
                observation: Observation::LocalCompleted(_),
                ..
            }
        ),
        "an ordinary commit with unchanged authority must retain its report"
    );
    let original = {
        let mut state = service.state.lock().await;
        let original = state.resources[0].clone();
        state.resources[0]
            .metadata
            .insert("owned.fixture.changed".into(), "yes".into());
        service.persist(&state).unwrap();
        original
    };
    // No intervening query: post-commit policy revalidation must catch A-B-A.
    {
        let mut state = service.state.lock().await;
        state.resources[0] = original;
        service.persist(&state).unwrap();
    }
    assert_eq!(
        lease.local_run_status().await,
        Status::Unknown,
        "restoring a record does not restore retired report history"
    );
    acknowledge_report_cycle(&runtime, &receipt).await;
    let third = lease.begin_cycle().await.unwrap();
    third
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    assert!(matches!(
        lease.local_run_status().await,
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    {
        use centeral_sdk::protocol::{GroupMember, GroupRole};
        let mut state = service.state.lock().await;
        let original_groups = state.groups.clone();
        state.groups.push(GroupRecord {
            id: "ab".repeat(32),
            name: "Owned temporary read-only policy".into(),
            created_at: 1,
            members: vec![
                GroupMember {
                    public_key: ACCOUNT.into(),
                    role: GroupRole::Spectator,
                },
                GroupMember {
                    public_key: "dd".repeat(32),
                    role: GroupRole::Admin,
                },
            ],
            resources: intent
                .expected_bundle
                .iter()
                .map(|resource| resource.key.clone())
                .collect(),
        });
        assert!(intent.expected_bundle.iter().all(|resource| {
            let rights = resource_access::current_access(&state, resource);
            rights.can_read && !rights.can_write
        }));
        service.persist(&state).unwrap();
        // Restore without a query or a new cycle between committed policies.
        state.groups = original_groups;
        service.persist(&state).unwrap();
    }
    assert_eq!(
        lease.local_run_status().await,
        Status::Unknown,
        "SendReceive history must retire when write authority was revoked and restored"
    );
    drop(lease);
    shutdown(runtime, &service, temp.path()).await;
}

#[tokio::test]
async fn report_inventory_after_account_reset_counts_an_owner_without_a_new_run() {
    use super::super::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let (temp, service, runtime, intent) = fixture().await;
    let first = approve(&service, &runtime, &intent).await;
    let mut second = request(&service, &intent, 2).await;
    // Controlled internal inventory fixture: this does not qualify the public
    // approval path, which normally prevents overlapping managed attachments.
    second.status = ManagedSyncStatus::Approved;
    second.attachment_id = Some("ee".repeat(16));
    second.selected_mode = Some(ManagedSyncMode::SendReceive);
    second.revision += 1;
    {
        let mut state = service.state.lock().await;
        persist_transition(&service, &mut state, second.clone()).unwrap();
    }
    let retained_second = service.managed_runtime.owner(&second).unwrap();
    service.set_local_public_key("dd".repeat(32)).await.unwrap();
    service.set_local_public_key(ACCOUNT.into()).await.unwrap();
    let cycle = first.begin_cycle().await.unwrap();
    cycle
        .finish_with_observation(Ok(()), Some(local_completion(&intent)))
        .await
        .unwrap();
    assert_eq!(
        first.local_run_status().await,
        Status::Ambiguous,
        "the other real retained owner has no new run but still makes the bundle ambiguous"
    );
    runtime
        .managed_sync_controller()
        .stop(&second)
        .await
        .unwrap();
    drop(retained_second);
    assert!(matches!(
        first.local_run_status().await,
        Status::Current {
            observation: Observation::LocalCompleted(_),
            ..
        }
    ));
    drop(first);
    shutdown(runtime, &service, temp.path()).await;
}
