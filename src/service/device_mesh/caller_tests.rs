//! Real local Provider control/persistence with no Swarm, helper, routes or successful
//! negotiation claim. The owned endpoint and evidence directory are retained on failure.
use super::*;
use crate::service::{SessionRoute, bind_service_with_retirement_barrier};
use centeral_sdk::protocol::{AppRegistration, DeviceRecord};
use std::{collections::BTreeMap, time::Duration};
fn require(value: bool, detail: &str) -> Result<()> {
    if value { Ok(()) } else { Err(detail.into()) }
}

async fn exercise(service: &CenteralService, runtime: &ServiceRuntime) -> Result<()> {
    let local = hex::encode([2; 32]);
    let remote = hex::encode([3; 32]);
    let controller = runtime.device_mesh_controller();
    require(
        controller.review_device(&local).await.is_err(),
        "self review was accepted",
    )?;
    require(
        controller
            .review_device(&hex::encode([9; 32]))
            .await
            .is_err(),
        "unrelated device review was accepted",
    )?;
    let stopped_review = controller.review_device(&remote).await?;
    let guard = service.mesh.caller_control.lock().await;
    let future = controller.enable_reviewed(stopped_review);
    tokio::pin!(future);
    require(
        tokio::time::timeout(Duration::from_millis(10), future.as_mut())
            .await
            .is_err(),
        "serialized start did not wait for original control owner",
    )?;
    controller.request_stop()?;
    drop(guard);
    require(
        future.await.is_err(),
        "Stop during queued start was absorbed as new admission",
    )?;
    require(
        service.mesh.caller_owner()?.is_none(),
        "cancelled review created a store",
    )?;
    let review = controller.review_device(&remote).await?;
    require(
        review.stops_devices().is_empty(),
        "new policy claimed unrelated owners",
    )?;
    // The real offline setup cannot establish transport. Its saved operation must
    // remain exact and visible; retry must not allocate a replacement automatically.
    require(
        controller.enable_reviewed(review.clone()).await.is_err(),
        "offline mesh unexpectedly negotiated",
    )?;
    require(
        controller.enable_reviewed(review).await.is_err(),
        "single-use review reused",
    )?;
    let owner = service.mesh.caller_owner()?.ok_or("saved owner missing")?;
    let journal = owner
        .caller_journal(service, false)
        .await?
        .ok_or("journal missing")?;
    let intent = journal
        .records()
        .next()
        .cloned()
        .ok_or("operation was not saved")?;
    require(
        controller.snapshot(&remote).await?.phase == DeviceMeshPhase::SavedOperation,
        "saved operation became idle",
    )?;
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    require(
        service
            .mesh
            .inner
            .lock()
            .map_err(|_| "slot poisoned")?
            .native
            .is_none(),
        "offline enable launched helper",
    )?;
    controller.stop().await?;
    require(
        owner
            .caller_journal(service, false)
            .await?
            .ok_or("journal missing")?
            .records()
            .next()
            .is_none(),
        "retired operation still retained",
    )?;
    let replay = service
        .handle(
            APP,
            Request::OpenSessionIdempotent {
                operation: intent.operation.clone(),
                target: Target::Device {
                    device_id: remote.clone(),
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::Datagram,
                metadata: BTreeMap::from([("centeral.mesh.coordinator".into(), "1".into())]),
            },
        )
        .await;
    require(
        matches!(replay, Response::Error { ref code, .. } if code == "operation_retired"),
        "cleanup did not persist delayed-open fence",
    )?;
    // Terminal Rejected is already local closure; it must not be transitioned to Closed.
    let old = owner
        .caller_journal(service, false)
        .await?
        .ok_or("journal missing")?;
    let mut next = old.clone();
    let rejected_intent = next.allocate(
        [3; 32],
        service.persistent_forward_instance.clone(),
        owner.status().revision.ok_or("revision missing")?,
        MTU,
    )?;
    owner.save_caller(service, Some(&old), &next).await?;
    let rejected = SessionRecord {
        id: "owned-rejected-mesh".into(),
        owner_app: APP.into(),
        target: Target::Device {
            device_id: remote.clone(),
        },
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Rejected,
        metadata: BTreeMap::from([("centeral.mesh.coordinator".into(), "1".into())]),
        created_at: 1,
    };
    {
        let mut state = service.state.lock().await;
        state.sessions.push(rejected.clone());
        let account_public_key = state.local_public_key.clone();
        state.session_routes.insert(
            rejected.id.clone(),
            vec![SessionRoute {
                controlled: None,
                account_public_key,
                device_id: Some(remote.clone()),
                initiated_by_local: true,
                status: SessionStatus::Rejected,
            }],
        );
        service.persist(&state)?;
    }
    // Current admission revocation cannot prohibit cleanup of this saved exact owner.
    {
        let mut state = service.state.lock().await;
        state
            .devices
            .iter_mut()
            .find(|d| d.id == remote)
            .ok_or("remote missing")?
            .revoked = true;
        service.persist(&state)?;
        service.mesh.state_changed(&state);
    }
    require(
        controller.review_device(&remote).await.is_err(),
        "revoked device review accepted",
    )?;
    controller.stop().await?;
    require(
        service
            .state
            .lock()
            .await
            .sessions
            .iter()
            .any(|s| s == &rejected),
        "rejected terminal session changed",
    )?;
    require(
        owner
            .caller_journal(service, false)
            .await?
            .ok_or("journal missing")?
            .records()
            .next()
            .is_none(),
        "rejected cleanup remained pending",
    )?;
    let replay = service
        .handle(
            APP,
            Request::OpenSessionIdempotent {
                operation: rejected_intent.operation,
                target: Target::Device { device_id: remote },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::Datagram,
                metadata: BTreeMap::new(),
            },
        )
        .await;
    require(
        matches!(replay, Response::Error { ref code, .. } if code == "operation_retired"),
        "rejected operation was not fenced",
    )?;
    // Actual CAS uses the registration gate and must preserve the concurrent edit.
    let changed = AppRecord {
        id: APP.into(),
        display_name: "Owned changed registration".into(),
        protocols: vec![PROTOCOL.into()],
    };
    require(
        service
            .handle(
                APP,
                Request::RegisterApp(AppRegistration {
                    display_name: changed.display_name.clone(),
                    protocols: changed.protocols.clone(),
                }),
            )
            .await
            == Response::App(changed.clone()),
        "fixture registration edit failed",
    )?;
    require(
        register_reviewed(service, Some(&registration()))
            .await
            .is_err(),
        "stale registration review overwrote a change",
    )?;
    require(
        service
            .state
            .lock()
            .await
            .apps
            .iter()
            .any(|app| app == &changed),
        "changed registration not preserved",
    )?;
    let epoch = service.mesh.caller_epoch()?;
    service.mesh.request_caller_stop()?;
    require(
        service.mesh.check_caller_epoch(epoch).is_err(),
        "Stop failed to invalidate old enrollment",
    )?;
    Ok(())
}

#[tokio::test]
#[ignore = "owned local Provider endpoint; selected runtime owner only, no native helper"]
async fn actual_caller_persists_before_offline_enrollment_and_fences_cleanup_without_helper() {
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
        state.devices.push(DeviceRecord {
            id: hex::encode([3; 32]),
            name: "Owned offline peer".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        service.persist(&state).unwrap();
    }
    let endpoint = root.join("ipc/endpoint.json");
    let bind_service = service.clone();
    let bind_endpoint = endpoint.clone();
    let mut bind = Some(tokio::spawn(async move {
        bind_service_with_retirement_barrier(bind_service, bind_endpoint, None).await
    }));
    let mut runtime: Option<ServiceRuntime> = None;
    let exercise = {
        use std::future::Future;
        let future = async {
            let result = bind
                .as_mut()
                .ok_or("bind handle absent")?
                .await
                .map_err(|error| error.to_string())?;
            bind.take();
            runtime = Some(result?);
            exercise(&service, runtime.as_ref().ok_or("runtime absent")?).await
        };
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(_) => std::task::Poll::Ready(Err(
                    "caller exercise panicked; owned cleanup follows".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(30), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(30), async {
        if let Some(task) = bind.as_mut() {
            let result = task.await.map_err(|error| error.to_string())?;
            bind.take();
            runtime = Some(result?);
        }
        let owner = runtime
            .as_ref()
            .ok_or("original runtime closure unavailable")?;
        owner.device_mesh_controller().stop().await?;
        owner.clone().shutdown().await;
        Ok::<_, String>(())
    })
    .await;
    let closed = matches!(cleanup, Ok(Ok(()))) && !endpoint.exists();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),"endpoint_absent":!endpoint.exists(),"native_helper_started":false});
    let saved = std::fs::write(
        root.join("caller-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !closed {
        std::mem::forget((bind, runtime, service));
    }
    assert!(
        matches!(exercise, Ok(Ok(()))) && closed && saved.is_ok(),
        "caller evidence retained at {}: {}",
        root.display(),
        receipt
    );
}

#[test]
fn stop_generation_never_revives_an_old_enrollment_review() {
    let slot = Slot::default();
    let old = slot.caller_epoch().unwrap();
    slot.request_caller_stop().unwrap();
    assert!(slot.check_caller_epoch(old).is_err());
    let stopped = slot.caller_epoch().unwrap();
    assert!(slot.request_caller_stop_if(old).is_err());
    assert_eq!(slot.caller_epoch().unwrap(), stopped);
    // No actor/authority is fabricated by this local generation test.
    assert!(slot.inner.lock().unwrap().coordinators.is_empty());
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    assert!(slot.inner.lock().unwrap().native.is_none());
}
