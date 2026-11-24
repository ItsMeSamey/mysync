//! Real local persistence and original Provider failure paths, no native setup.
//! Included as a second child of caller::batch. Network-less registry rows below
//! are explicit fixture state, not linked-device or account-proof qualification.
use super::*;
use crate::service::bind_service_with_retirement_barrier;
use centeral_sdk::protocol::DeviceRecord;
use std::{collections::BTreeMap, future::Future, os::unix::fs::MetadataExt, time::Duration};
fn require(value: bool, detail: &str) -> Result<()> {
    if value { Ok(()) } else { Err(detail.into()) }
}

#[test]
fn actual_batch_journal_publication_failure_recovers_both_original_operations() {
    for fault in [store::Fault::BeforeRename, store::Fault::AfterRename] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("unrelated"), b"keep original data").unwrap();
        let meta = std::fs::metadata(root.path()).unwrap();
        let identity = (meta.dev(), meta.ino());
        let mut held = store::Store::create(root.path(), [1; 32], identity).unwrap();
        let mut next = store::Journal::new([1; 32], [2; 32]);
        let intents: Vec<_> = [3, 4]
            .into_iter()
            .map(|peer| {
                next.allocate([peer; 32], hex::encode([7; 16]), 4, MTU)
                    .unwrap()
            })
            .collect();
        held.fault = Some(fault);
        assert!(held.save_caller([2; 32], None, &next).is_err());
        assert!(held.caller_journal([2; 32]).is_err());
        drop(held);
        let mut reopened = store::Store::open(root.path(), [1; 32], identity).unwrap();
        reopened.recover_caller([2; 32]).unwrap();
        let mut saved = reopened.caller_journal([2; 32]).unwrap().unwrap();
        assert_eq!(saved, next);
        assert_eq!(saved.records().cloned().collect::<Vec<_>>(), intents);
        for intent in &intents {
            assert!(
                saved
                    .allocate(intent.device, hex::encode([8; 16]), 5, MTU)
                    .is_err()
            );
        }
        assert!(!reopened.book().unwrap().enabled());
        assert_eq!(
            std::fs::read(root.path().join("unrelated")).unwrap(),
            b"keep original data"
        );
    }
}

async fn offline_exercise(service: &CenteralService, runtime: &ServiceRuntime) -> Result<()> {
    let selected = vec![hex::encode([3; 32]), hex::encode([4; 32])];
    let controller = runtime.device_mesh_controller();
    // One newly revoked selected peer invalidates the whole consumed old review;
    // neither the unaffected peer nor policy is created as a partial acceptance.
    let stale = controller.review_devices(&selected).await?;
    {
        let mut state = service.state.lock().await;
        state
            .devices
            .iter_mut()
            .find(|row| row.id == selected[1])
            .ok_or("fixture peer absent")?
            .revoked = true;
        service.persist(&state)?;
        service.mesh.state_changed(&state);
    }
    require(
        controller.enable_devices_reviewed(stale).await.is_err(),
        "stale selected peer did not reject the old whole-set review",
    )?;
    require(
        service.mesh.caller_owner()?.is_none(),
        "stale set created policy before rejecting",
    )?;
    {
        let mut state = service.state.lock().await;
        state
            .devices
            .iter_mut()
            .find(|row| row.id == selected[1])
            .ok_or("fixture peer absent")?
            .revoked = false;
        service.persist(&state)?;
        service.mesh.state_changed(&state);
    }
    let queued = controller.review_devices(&selected).await?;
    let control = service.mesh.caller_control.lock().await;
    let start = controller.enable_devices_reviewed(queued);
    tokio::pin!(start);
    require(
        tokio::time::timeout(Duration::from_millis(10), start.as_mut())
            .await
            .is_err(),
        "batch did not wait for original serialization owner",
    )?;
    controller.request_stop()?;
    drop(control);
    require(
        start.await.is_err(),
        "queued batch absorbed Stop into fresh admission",
    )?;
    require(
        service.mesh.caller_owner()?.is_none(),
        "cancelled queued batch created a store",
    )?;
    // This per-controller checkpoint is after the actual fsynced publication and
    // before any capture. The only saved-operation mutation is real caller code.
    let mut checkpoint_controller = controller.clone();
    let (checkpoint, reached, release) = BatchCheckpoint::new(BatchPoint::Saved);
    checkpoint_controller.batch_checkpoint = Some(checkpoint);
    let saved_review = checkpoint_controller.review_devices(&selected).await?;
    let saved_start = checkpoint_controller.enable_devices_reviewed(saved_review);
    tokio::pin!(saved_start);
    tokio::select! {
        reached = reached => { reached.map_err(|_| "saved checkpoint disappeared")?; }
        result = &mut saved_start => { return Err(format!("batch ended before saved checkpoint: {result:?}")); }
    }
    let saved_owner = service.mesh.caller_owner()?.ok_or("saved owner absent")?;
    let saved_journal = saved_owner
        .caller_journal(service, false)
        .await?
        .ok_or("saved checkpoint journal absent")?;
    require(
        saved_journal
            .records()
            .map(|record| hex::encode(record.device))
            .collect::<Vec<_>>()
            == selected,
        "checkpoint did not expose both durably saved original intents",
    )?;
    require(
        service
            .mesh
            .inner
            .lock()
            .map_err(|_| "slot poisoned")?
            .coordinators
            .is_empty(),
        "coordinator started before saved checkpoint",
    )?;
    require(
        service.state.lock().await.sessions.is_empty(),
        "session created before saved checkpoint",
    )?;
    controller.request_stop()?;
    drop(release);
    require(
        saved_start.await.is_err(),
        "Stop after durable save was ignored",
    )?;
    require(
        service
            .mesh
            .inner
            .lock()
            .map_err(|_| "slot poisoned")?
            .coordinators
            .is_empty(),
        "stopped saved batch created a coordinator",
    )?;
    controller.stop().await?;
    require(
        saved_owner
            .caller_journal(service, false)
            .await?
            .ok_or("retired saved journal missing")?
            .records()
            .next()
            .is_none(),
        "saved-before-capture Stop did not retire all intents",
    )?;
    // These registry-only peers have no authenticated account proof. Real
    // coordinator capture rejects that before inspecting the absent network.
    require(
        service.network.is_none(),
        "offline fixture unexpectedly has a network",
    )?;
    require(
        service
            .peer_accounts
            .read()
            .map_err(|_| "fixture peer proof lock poisoned")?
            .is_empty(),
        "offline fixture unexpectedly has authenticated peer proof",
    )?;
    let review = controller.review_devices(&selected).await?;
    let replay = review.clone();
    let error = controller
        .enable_devices_reviewed(review)
        .await
        .err()
        .ok_or("offline batch unexpectedly captured a transport")?;
    require(
        error == "mesh authenticated account proof missing",
        &format!(
            "failure did not reach the expected authenticated-proof check in actual coordinator capture: {error}"
        ),
    )?;
    require(
        controller.enable_devices_reviewed(replay).await.is_err(),
        "consumed batch review was replayable",
    )?;
    let owner = service
        .mesh
        .caller_owner()?
        .ok_or("offline owner missing")?;
    let journal = owner
        .caller_journal(service, false)
        .await?
        .ok_or("offline journal absent")?;
    let records: Vec<_> = journal.records().cloned().collect();
    require(
        records.len() == 2
            && records
                .iter()
                .map(|record| hex::encode(record.device))
                .collect::<Vec<_>>()
                == selected,
        "first capture failure lost a selected original intent",
    )?;
    let final_revision = owner.caller_book(service).await?.revision();
    require(
        records
            .iter()
            .all(|record| record.revision == final_revision),
        "failed batch intents do not share final policy revision",
    )?;
    require(
        service
            .mesh
            .inner
            .lock()
            .map_err(|_| "slot poisoned")?
            .coordinators
            .is_empty(),
        "offline failure started a coordinator",
    )?;
    require(
        service.state.lock().await.sessions.is_empty(),
        "offline failure created a session",
    )?;
    require(
        controller
            .snapshots(&selected)
            .await?
            .iter()
            .all(|row| row.phase == DeviceMeshPhase::SavedOperation),
        "retained failed enrollment was hidden as idle",
    )?;
    controller.stop().await?;
    require(
        owner
            .caller_journal(service, false)
            .await?
            .ok_or("retired journal missing")?
            .records()
            .next()
            .is_none(),
        "Stop did not retire every saved failed-batch operation",
    )?;
    for intent in records {
        let reply = service
            .handle(
                APP,
                Request::OpenSessionIdempotent {
                    operation: intent.operation,
                    target: Target::Device {
                        device_id: hex::encode(intent.device),
                    },
                    protocol: PROTOCOL.into(),
                    transport: SessionTransport::Datagram,
                    metadata: BTreeMap::from([("centeral.mesh.coordinator".into(), "1".into())]),
                },
            )
            .await;
        require(
            matches!(reply, Response::Error { ref code, .. } if code == "operation_retired"),
            "actual Provider did not fence delayed replay of saved failed operation",
        )?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "owned local Provider IPC; explicit runtime owner only; no network or native interface"]
async fn actual_batch_stale_peer_stop_and_offline_failure_preserve_then_retire_all_intents() {
    let root = tempfile::tempdir().unwrap().keep();
    let service = CenteralService::open(root.join("profile")).unwrap();
    service
        .set_local_public_key(hex::encode([1; 32]))
        .await
        .unwrap();
    service
        .set_current_device_identity(hex::encode([2; 32]))
        .await
        .unwrap();
    {
        let mut state = service.state.lock().await;
        for peer in [3, 4] {
            state.devices.push(DeviceRecord {
                id: hex::encode([peer; 32]),
                name: format!("Owned offline peer {peer}"),
                platform: "linux".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
        }
        service.persist(&state).unwrap();
    }
    let endpoint = root.join("ipc/endpoint.json");
    let child_service = service.clone();
    let child_endpoint = endpoint.clone();
    let mut bind = Some(tokio::spawn(async move {
        bind_service_with_retirement_barrier(child_service, child_endpoint, None).await
    }));
    let mut runtime = None;
    let exercise = {
        let future = async {
            let joined = bind
                .as_mut()
                .ok_or("original runtime bind missing")?
                .await
                .map_err(|e| e.to_string())?;
            bind.take();
            runtime = Some(joined?);
            offline_exercise(&service, runtime.as_ref().ok_or("runtime missing")?).await
        };
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(_) => std::task::Poll::Ready(Err(
                    "batch offline exercise panicked; original cleanup follows".to_string(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(30), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(30), async {
        if let Some(task) = bind.as_mut() {
            let joined = task.await.map_err(|e| e.to_string())?;
            bind.take();
            runtime = Some(joined?);
        }
        let runtime = runtime
            .as_ref()
            .ok_or("actual runtime closure unavailable")?;
        runtime.device_mesh_controller().stop().await?;
        runtime.clone().shutdown().await;
        Ok::<_, String>(())
    })
    .await;
    let closed = matches!(cleanup, Ok(Ok(()))) && !endpoint.exists();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),"endpoint_absent":!endpoint.exists(),"network":false});
    let saved = std::fs::write(
        root.join("batch-offline-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !closed {
        std::mem::forget((bind, runtime, service));
    }
    assert!(
        matches!(exercise, Ok(Ok(()))) && closed && saved.is_ok(),
        "batch offline fixture retained at {}: {}",
        root.display(),
        receipt
    );
}
