//! Real retained Provider opt-in and retirement. No Swarm or native routing.
use super::*;
use crate::service::{ServiceRuntime, bind_service_with_retirement_barrier};
use centeral_sdk::protocol::DeviceRecord;
use std::time::Duration;
fn require(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
async fn exercise(service: &CenteralService, runtime: &ServiceRuntime) -> Result<()> {
    let controller = runtime.device_mesh_controller();
    let remote = hex::encode([3; 32]);
    let directory = service.base_path.join(store::DIRECTORY);
    let first = controller.review_subnet_setup(&remote).await?;
    require(!directory.exists(), "read-only review created mesh state")?;
    require(
        controller.subnet_status().await.is_err(),
        "absent opt-in reported saved state",
    )?;
    require(!directory.exists(), "status created mesh state")?;
    require(
        !service
            .state
            .lock()
            .await
            .apps
            .iter()
            .any(|app| app.id == advertisement::APP),
        "read-only operation registered subnet capability",
    )?;
    controller.request_stop()?;
    require(
        controller.enable_subnet_setup(first).await.is_err(),
        "Stop revived an old setup review",
    )?;
    require(!directory.exists(), "stale setup created mesh state")?;
    let review = controller.review_subnet_setup(&remote).await?;
    let result = controller.enable_subnet_setup(review.clone()).await?;
    require(
        result.grants.is_empty()
            && result.selected.is_empty()
            && result.transit == DeviceSubnetTransit::Unsupported,
        "opt-in granted or activated transit",
    )?;
    require(
        controller.enable_subnet_setup(review).await.is_err(),
        "setup review reused",
    )?;
    let owner = service.mesh.caller_owner()?.ok_or("owner absent")?;
    let empty = owner.caller_book(service).await?;
    require(
        !empty.enabled() && empty.devices().next().is_none(),
        "control-only subnet opt-in changed endpoint addresses or enablement",
    )?;
    let endpoint_empty =
        std::fs::read(directory.join("checkpoint.json")).map_err(|e| e.to_string())?;
    let stale_addresses = controller.review_subnet_packet_addresses(&remote).await?;
    require(
        stale_addresses.addresses().changed,
        "empty addresses not projected",
    )?;
    require(
        std::fs::read(directory.join("checkpoint.json")).map_err(|e| e.to_string())?
            == endpoint_empty,
        "address review wrote the checkpoint",
    )?;
    // Existing canonical assignment must survive a later explicit subnet pair.
    owner
        .include_device(service, empty.revision(), [4; 32])
        .await?;
    let existing_address = owner
        .caller_book(service)
        .await?
        .address([4; 32])
        .map_err(|e| format!("{e:?}"))?;
    require(
        controller
            .initialize_subnet_packet_addresses(stale_addresses)
            .await
            .is_err(),
        "stale address review accepted a changed book",
    )?;
    let addresses = controller.review_subnet_packet_addresses(&remote).await?;
    let projected = addresses.addresses().clone();
    let saved = controller
        .initialize_subnet_packet_addresses(addresses.clone())
        .await?;
    require(
        saved == projected,
        "saved canonical addresses differ from review",
    )?;
    require(
        controller
            .initialize_subnet_packet_addresses(addresses)
            .await
            .is_err(),
        "address review replayed",
    )?;
    let book = owner.caller_book(service).await?;
    require(
        !book.enabled(),
        "packet address initialization enabled endpoint mesh",
    )?;
    require(
        book.address([2; 32]).map_err(|e| format!("{e:?}"))? == saved.local
            && book.address([3; 32]).map_err(|e| format!("{e:?}"))? == saved.peer
            && book.address([4; 32]).map_err(|e| format!("{e:?}"))? == existing_address,
        "explicit assignment changed an existing mapping",
    )?;
    let assigned_bytes =
        std::fs::read(directory.join("checkpoint.json")).map_err(|e| e.to_string())?;
    let prepared = controller.review_subnet_packet_addresses(&remote).await?;
    require(
        !prepared.addresses().changed && prepared.addresses().book_revision == book.revision(),
        "prepared addresses caused revision churn",
    )?;
    controller
        .initialize_subnet_packet_addresses(prepared)
        .await?;
    require(
        std::fs::read(directory.join("checkpoint.json")).map_err(|e| e.to_string())?
            == assigned_bytes,
        "idempotent initialization rewrote address bytes",
    )?;
    require(
        !service
            .state
            .lock()
            .await
            .apps
            .iter()
            .any(|app| app.id == super::super::APP),
        "subnet opt-in changed legacy endpoint registration",
    )?;
    require(
        owner.caller_journal(service, false).await?.is_none(),
        "subnet opt-in allocated endpoint session intent",
    )?;
    let before = std::fs::read(directory.join("subnet.json")).map_err(|error| error.to_string())?;
    let endpoint_before =
        std::fs::read(directory.join("checkpoint.json")).map_err(|error| error.to_string())?;
    let prefix = "192.168.40.0/24".parse().map_err(|_| "prefix")?;
    require(
        controller
            .review_subnet_prefix(&remote, prefix)
            .await
            .is_err(),
        "caller prefix became authenticated advertisement",
    )?;
    require(
        controller
            .review_subnet_publication(
                &remote,
                vec![prefix],
                crate::service::unix_millis() + 60_000,
            )
            .await
            .is_err(),
        "offline peer allowed publication review",
    )?;
    let publication = Publication::advertise(
        1,
        crate::service::unix_millis() + 60_000,
        vec![prefix],
        crate::service::unix_millis(),
    )
    .map_err(|error| format!("{error:?}"))?;
    require(
        service
            .mesh
            .accept_subnet_message(
                service,
                [3; 32],
                &Target::device(hex::encode([2; 32])),
                &publication.encode().map_err(|error| format!("{error:?}"))?,
            )
            .await
            .is_err(),
        "payload with no authenticated network event was accepted",
    )?;
    require(
        std::fs::read(directory.join("subnet.json")).map_err(|error| error.to_string())? == before,
        "unauthenticated input changed high-water",
    )?;
    controller.recover_subnet_policy().await?;
    controller.clear_subnet_selection().await?;
    let status = controller.subnet_status().await?;
    require(
        status.grants.is_empty() && status.selected.is_empty(),
        "recovery restored authority",
    )?;
    require(
        std::fs::read(directory.join("subnet.json")).map_err(|error| error.to_string())? == before,
        "read/recovery reset desired bytes",
    )?;
    require(
        std::fs::read(directory.join("checkpoint.json")).map_err(|error| error.to_string())?
            == endpoint_before,
        "subnet operation altered endpoint checkpoint",
    )?;
    require(
        owner.caller_journal(service, false).await?.is_none(),
        "subnet operation altered caller journal",
    )?;
    local_withdrawal(service, &controller, &owner).await?;
    let state = service.state.lock().await;
    let slot = service.mesh.inner.lock().map_err(|_| "slot")?;
    require(
        slot.coordinators.is_empty() && slot.platform.is_none(),
        "subnet setup created packet owner",
    )?;
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    require(slot.native.is_none(), "subnet setup created native owner")?;
    require(
        slot.subnets.observations.is_empty() && slot.subnets.selected.is_empty(),
        "unauthenticated observation survived",
    )?;
    require(
        binding_locked(service, &state, &slot, [3; 32])?.book == Some(book),
        "endpoint policy changed",
    )?;
    Ok(())
}

async fn local_withdrawal(
    service: &CenteralService,
    controller: &crate::service::DeviceMeshController,
    owner: &Arc<owner::Owner>,
) -> Result<()> {
    require(
        controller.review_local_subnet_withdrawal().await?.is_none(),
        "absent publication invented a withdrawal revision",
    )?;
    // Fixture-only saved intent: intentionally expired and no network exists.
    async fn seed(
        service: &CenteralService,
        owner: &owner::Owner,
        revision: u64,
    ) -> Result<store::SubnetCheckpoint> {
        let state = service.state.lock().await;
        let previous = owner
            .subnet_checkpoint_locked(service, &state)?
            .ok_or("checkpoint absent")?;
        let publication = Publication::advertise(
            revision,
            2,
            vec![
                "192.168.30.0/24".parse().map_err(|_| "prefix")?,
                "10.0.0.0/24".parse().map_err(|_| "prefix")?,
            ],
            1,
        )
        .map_err(|e| format!("{e:?}"))?;
        let next = previous.with_publication(publication)?;
        owner.save_subnet_locked(service, &state, Some(&previous), &next)?;
        Ok(next)
    }
    let previous = seed(service, owner, 1).await?;
    let canceled = controller
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    require(
        canceled.previous()?.prefixes.len() == 2,
        "withdrawal review lost prefixes",
    )?;
    drop(canceled);
    require(
        controller
            .subnet_status()
            .await?
            .publication
            .as_ref()
            .is_some_and(|p| p.revision == 1 && !p.withdrawn),
        "read-only cancellation changed publication",
    )?;
    let stale = controller
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    seed(service, owner, 2).await?;
    require(
        matches!(
            controller.save_local_subnet_withdrawal(stale).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "changed checkpoint accepted old withdrawal",
    )?;
    let stale_epoch = controller
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    service.mesh.inner.lock().map_err(|_| "slot")?.caller_epoch += 1;
    require(
        matches!(
            controller.save_local_subnet_withdrawal(stale_epoch).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "changed epoch accepted old withdrawal",
    )?;
    let stale_registration = controller
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    {
        let mut state = service.state.lock().await;
        state.apps.retain(|app| app.id != advertisement::APP);
    }
    require(
        controller.review_local_subnet_withdrawal().await.is_err(),
        "withdrawal auto-registered missing policy",
    )?;
    require(
        matches!(
            controller
                .save_local_subnet_withdrawal(stale_registration)
                .await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "withdrawal ignored removed registration",
    )?;
    {
        let mut state = service.state.lock().await;
        state.apps.push(registration());
        state
            .devices
            .iter_mut()
            .find(|d| d.id == hex::encode([3; 32]))
            .ok_or("remote absent")?
            .revoked = true;
    }
    let review = controller
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    let expected = review.publication()?;
    let saved = controller
        .save_local_subnet_withdrawal(review.clone())
        .await
        .map_err(|e| format!("{e:?}"))?;
    require(
        saved.publication == expected && expected.withdrawn && expected.revision == 3,
        "withdrawal did not save its exact tombstone",
    )?;
    require(
        matches!(
            controller.save_local_subnet_withdrawal(review).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "consumed withdrawal replayed",
    )?;
    require(
        controller.review_local_subnet_withdrawal().await?.is_none(),
        "withdrawn state churned revision",
    )?;
    let status = controller.subnet_status().await?;
    require(
        status.checkpoint_revision == saved.checkpoint_revision
            && status.publication == Some(expected)
            && status.grants.is_empty()
            && status.selected.is_empty(),
        "withdrawal receipt differs from saved policy",
    )?;
    {
        let state = service.state.lock().await;
        let checkpoint = owner
            .subnet_checkpoint_locked(service, &state)?
            .ok_or("checkpoint absent")?;
        require(
            checkpoint.policy() == previous.policy(),
            "withdrawal changed unrelated policy",
        )?;
    }
    require(
        controller
            .send_saved_subnet_publication(&hex::encode([3; 32]), saved.publication.revision)
            .await
            .is_err(),
        "local withdrawal authorized offline send",
    )?;
    service
        .state
        .lock()
        .await
        .devices
        .iter_mut()
        .find(|d| d.id == hex::encode([3; 32]))
        .ok_or("remote absent")?
        .revoked = false;
    Ok(())
}

#[tokio::test]
#[ignore = "owned local Provider endpoint; selected runtime owner only, no native helper"]
async fn actual_subnet_opt_in_is_explicit_and_unauthenticated_payload_stays_non_admitting() {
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
        for device in [[3; 32], [4; 32]] {
            state.devices.push(DeviceRecord {
                id: hex::encode(device),
                name: "Owned offline peer".into(),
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
        root.join("subnet-owner-result.json"),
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
