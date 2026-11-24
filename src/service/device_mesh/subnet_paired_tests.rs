//! Actual owned linked Providers and Message transport; no transit or native interface.
use super::*;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use crate::service::{Handler, Request, Response};
use std::{future::Future, time::Duration};
fn require(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
async fn observed(service: &CenteralService, router: [u8; 32], revision: u64) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let found = {
                let state = service.state.lock().await;
                let slot = service.mesh.inner.lock().map_err(|_| "Slot poisoned")?;
                let saved = slot
                    .owner
                    .as_ref()
                    .ok_or("Owner absent")?
                    .subnet_checkpoint_locked(service, &state)?
                    .ok_or("Checkpoint absent")?;
                saved
                    .observations()
                    .any(|(key, value)| *key == router && value.revision() == revision)
            };
            if found {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "Actual authenticated publication timed out")?
}
async fn actual_publication(
    pair: &OwnedMeshPair,
    router: usize,
    consumer: usize,
    prefixes: Vec<centeral_sdk::subnet::Ipv4Prefix>,
    expiry: u64,
) -> Result<u64> {
    let controller = pair.controller(router)?;
    let remote = &pair.pair().side(consumer)?.device_id;
    let review = controller
        .review_subnet_publication(remote, prefixes, expiry)
        .await?;
    controller.save_subnet_publication(review).await?;
    let revision = controller
        .subnet_status()
        .await?
        .publication
        .ok_or("saved publication projection absent")?
        .revision;
    controller
        .send_saved_subnet_publication(remote, revision)
        .await?;
    observed(
        &pair.service(consumer)?,
        crate::service::decode_public_key(&pair.pair().side(router)?.device_id)?,
        revision,
    )
    .await?;
    Ok(revision)
}
async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
    pair.setup_three().await?;
    let mut original_endpoint = Vec::new();
    for index in 0..3 {
        let controller = pair.controller(index)?;
        let remote = pair
            .pair()
            .side(if index == 0 { 1 } else { 0 })?
            .device_id
            .clone();
        let review = controller.review_subnet_setup(&remote).await?;
        controller.enable_subnet_setup(review).await?;
        let service = pair.service(index)?;
        let dir = service.base_path.join(store::DIRECTORY);
        original_endpoint
            .push(std::fs::read(dir.join("checkpoint.json")).map_err(|error| error.to_string())?);
        require(
            !dir.join("caller.json").exists(),
            "subnet setup allocated endpoint operation",
        )?;
    }
    let consumer = pair.controller(0)?;
    let router1 = pair.pair().side(1)?.device_id.clone();
    let router2 = pair.pair().side(2)?.device_id.clone();
    let prefix = "192.168.40.0/24".parse().map_err(|_| "prefix")?;
    let overlapping = "192.168.40.128/25".parse().map_err(|_| "prefix")?;
    let expiry = crate::service::unix_millis() + 60_000;
    require(
        actual_publication(pair, 1, 0, vec![prefix], expiry).await? == 1,
        "initial router revision differs",
    )?;
    require(
        consumer.subnet_status().await?.grants.is_empty(),
        "metadata receipt granted permission",
    )?;
    let review = consumer.review_subnet_prefix(&router1, prefix).await?;
    let replay = review.clone();
    let first = consumer
        .approve_subnet_prefix(review)
        .await?
        .grant_revision
        .ok_or("grant revision")?;
    require(
        consumer.approve_subnet_prefix(replay).await.is_err(),
        "consumed review replayed",
    )?;
    actual_publication(pair, 2, 0, vec![overlapping], expiry).await?;
    let second = consumer
        .approve_subnet_prefix(consumer.review_subnet_prefix(&router2, overlapping).await?)
        .await?
        .grant_revision
        .ok_or("grant revision")?;
    let checkpoint = consumer.subnet_status().await?.checkpoint_revision;
    let selected = consumer
        .select_subnet_grants(&router1, &[first], checkpoint)
        .await?;
    require(
        selected.selected == vec![prefix] && selected.transit == DeviceSubnetTransit::Unsupported,
        "selection implies operational transit",
    )?;
    require(
        consumer
            .select_subnet_grants(&router2, &[second], checkpoint)
            .await
            .is_err(),
        "overlapping second router accepted",
    )?;
    require(
        consumer.subnet_status().await?.selected == vec![prefix],
        "failed overlapping selection replaced previous intent",
    )?;
    let stale = consumer.review_subnet_prefix(&router1, prefix).await?;
    require(
        actual_publication(pair, 1, 0, Vec::new(), 0).await? == 2,
        "withdraw revision differs",
    )?;
    require(
        consumer.subnet_status().await?.selected.is_empty(),
        "withdrawal left selection usable",
    )?;
    require(
        consumer.approve_subnet_prefix(stale).await.is_err(),
        "withdrawal failed to invalidate prior review",
    )?;
    require(
        actual_publication(
            pair,
            1,
            0,
            vec![prefix],
            crate::service::unix_millis() + 60_000,
        )
        .await?
            == 3,
        "renewal revision differs",
    )?;
    let renewed = consumer
        .approve_subnet_prefix(consumer.review_subnet_prefix(&router1, prefix).await?)
        .await?
        .grant_revision
        .ok_or("renewal")?;
    let current = consumer.subnet_status().await?;
    require(
        current
            .grants
            .iter()
            .any(|grant| grant.revision == first && grant.revoked),
        "renewal did not tombstone older grant",
    )?;
    consumer
        .select_subnet_grants(&router1, &[renewed], current.checkpoint_revision)
        .await?;
    consumer
        .revoke_subnet_grant(&router1, renewed, current.checkpoint_revision)
        .await?;
    let revoked = consumer.subnet_status().await?;
    require(revoked.selected.is_empty(), "revocation left selection")?;
    require(
        consumer
            .select_subnet_grants(&router1, &[first], revoked.checkpoint_revision)
            .await
            .is_err(),
        "revoked renewal exposed old fallback",
    )?;

    // This is a real ordinary Message from the already authenticated linked
    // router. Its expired higher revision must still replace high-water; the
    // test never inserts a proof, event generation or live observation.
    let expired =
        Publication::advertise(4, 50, vec![prefix], 1).map_err(|error| format!("{error:?}"))?;
    pair.pair()
        .client(1, advertisement::APP)
        .await?
        .send_message(
            Target::device(pair.pair().side(0)?.device_id.clone()),
            advertisement::PROTOCOL,
            expired.encode().map_err(|error| format!("{error:?}"))?,
        )
        .await
        .map_err(|error| error.to_string())?;
    let service0 = pair.service(0)?;
    observed(&service0, crate::service::decode_public_key(&router1)?, 4).await?;
    require(
        consumer
            .review_subnet_prefix(&router1, prefix)
            .await
            .is_err(),
        "expired newer publication left old live observation",
    )?;
    pair.controller(1)?
        .send_saved_subnet_publication(&pair.pair().side(0)?.device_id, 3)
        .await?;
    // Send a valid later withdrawal as a processing barrier. The same stream
    // cannot restore rev3 while rev5 is eventually observed as withdrawn.
    pair.pair()
        .client(1, advertisement::APP)
        .await?
        .send_message(
            Target::device(pair.pair().side(0)?.device_id.clone()),
            advertisement::PROTOCOL,
            Publication::withdraw(5)
                .map_err(|error| format!("{error:?}"))?
                .encode()
                .map_err(|error| format!("{error:?}"))?,
        )
        .await
        .map_err(|error| error.to_string())?;
    observed(&service0, crate::service::decode_public_key(&router1)?, 5).await?;
    require(
        consumer
            .review_subnet_prefix(&router1, prefix)
            .await
            .is_err(),
        "withdrawn high-water became live",
    )?;
    consumer.recover_subnet_policy().await?;
    require(
        consumer.subnet_status().await?.selected.is_empty(),
        "durability recovery restored selection",
    )?;

    // The real ordinary Stop must finish while a new publication is still
    // blocked on serialization admission. No permit release or timer drives Stop.
    {
        let sender = pair.service(2)?;
        let controller = pair.controller(2)?;
        let destination = pair.pair().side(0)?.device_id.clone();
        let review = controller
            .review_subnet_publication(
                &destination,
                vec![overlapping],
                crate::service::unix_millis() + 60_000,
            )
            .await?;
        require(
            review.publication()?.revision == 2,
            "second publication revision differs",
        )?;
        controller.save_subnet_publication(review).await?;
        let permits = sender.peer_frame_serialization_bytes.available_permits() as u32;
        require(permits > 0, "serialization budget unexpectedly occupied")?;
        let hold = sender
            .peer_frame_serialization_bytes
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|error| error.to_string())?;
        let send = controller.send_saved_subnet_publication(&destination, 2);
        tokio::pin!(send);
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(require(
                send.as_mut().poll(cx).is_pending(),
                "send did not pause before commit",
            ))
        })
        .await?;
        tokio::time::timeout(Duration::from_secs(5), controller.stop())
            .await
            .map_err(|_| "ordinary Stop waited on publication admission")??;
        require(
            sender.peer_frame_serialization_bytes.available_permits() == 0,
            "Stop test released the held budget",
        )?;
        drop(hold);
        require(
            tokio::time::timeout(Duration::from_secs(10), send)
                .await
                .map_err(|_| "stale sender did not settle")?
                .is_err(),
            "publication survived original Stop epoch",
        )?;
        {
            let state = service0.state.lock().await;
            let slot = service0.mesh.inner.lock().map_err(|_| "slot")?;
            let saved = slot
                .owner
                .as_ref()
                .ok_or("owner")?
                .subnet_checkpoint_locked(&service0, &state)?
                .ok_or("checkpoint")?;
            let router = crate::service::decode_public_key(&router2)?;
            require(
                saved
                    .observations()
                    .any(|(key, value)| *key == router && value.revision() == 1),
                "stale send changed receiver high-water",
            )?;
        }
        // A distinct explicit invocation can send retained bytes under the new
        // caller epoch; the cancelled invocation itself is never replayed.
        controller
            .send_saved_subnet_publication(&destination, 2)
            .await?;
        observed(&service0, crate::service::decode_public_key(&router2)?, 2).await?;
    }

    // Pause the actual send at the existing serialization budget, then use the
    // ordinary registration-removal path. No fake sender/admission hook.
    let sender = pair.service(2)?;
    let held_count = sender.peer_frame_serialization_bytes.available_permits() as u32;
    require(held_count > 0, "serialization budget unexpectedly occupied")?;
    let hold = sender
        .peer_frame_serialization_bytes
        .clone()
        .acquire_many_owned(held_count)
        .await
        .map_err(|error| error.to_string())?;
    let sender_controller = pair.controller(2)?;
    let destination = pair.pair().side(0)?.device_id.clone();
    let send = sender_controller.send_saved_subnet_publication(&destination, 2);
    tokio::pin!(send);
    std::future::poll_fn(|cx| {
        let pending = send.as_mut().poll(cx).is_pending();
        std::task::Poll::Ready(require(pending, "send did not wait for budget"))
    })
    .await?;
    let remove = sender.handle(advertisement::APP, Request::UnregisterApp);
    tokio::pin!(remove);
    // Removal may itself wait to broadcast after the durable transition.
    let mut removal_response = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if removal_response.is_none() {
                let poll =
                    std::future::poll_fn(|cx| std::task::Poll::Ready(remove.as_mut().poll(cx)))
                        .await;
                if let std::task::Poll::Ready(response) = poll {
                    removal_response = Some(response);
                }
            }
            if !sender
                .state
                .lock()
                .await
                .apps
                .iter()
                .any(|app| app.id == advertisement::APP)
            {
                return Ok::<_, String>(());
            }
            if removal_response.is_some() {
                return Err("ordinary removal completed without removing registration".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "ordinary removal did not reach durable state before broadcast")??;
    drop(hold);
    let removal = match removal_response {
        Some(value) => value,
        None => remove.await,
    };
    require(
        matches!(removal, Response::Applied),
        "ordinary own registration removal failed",
    )?;
    require(
        send.await.is_err(),
        "queued publication survived registration removal",
    )?;
    for (index, before) in original_endpoint.iter().enumerate() {
        let service = pair.service(index)?;
        let dir = service.base_path.join(store::DIRECTORY);
        require(
            std::fs::read(dir.join("checkpoint.json")).map_err(|error| error.to_string())?
                == *before,
            "subnet lifecycle changed endpoint policy",
        )?;
        require(
            !dir.join("caller.json").exists(),
            "subnet lifecycle created endpoint operation",
        )?;
        let slot = service.mesh.inner.lock().map_err(|_| "slot")?;
        require(
            slot.coordinators.is_empty() && slot.platform.is_none(),
            "subnet lifecycle started packet transport",
        )?;
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        require(
            slot.native.is_none(),
            "subnet lifecycle created native interface",
        )?;
    }
    Ok(())
}
#[tokio::test]
#[ignore = "three owned linked Providers and ordinary Message transport; selected sole runtime owner only"]
async fn actual_subnet_messages_bind_policy_withdrawal_and_queued_send_to_original_owners() {
    let mut pair = OwnedMeshPair::new().expect("owned fixture directory");
    let root = pair.pair().root().to_path_buf();
    let exercise = {
        let future = exercise(&mut pair);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(_) => std::task::Poll::Ready(Err(
                    "subnet exercise panicked; original owners retained for cleanup".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(240), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        let mut errors = Vec::new();
        for index in 0..3 {
            if let Ok(controller) = pair.controller(index)
                && let Err(error) = controller.stop().await
            {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        pair.cleanup().await
    })
    .await;
    let remaining = pair.owned_remaining();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),"remaining":remaining,"native_routes":false,"physical_lan":false,"transit_supported":false});
    let saved = std::fs::write(
        root.join("subnet-owner-message-result.json"),
        serde_json::to_vec_pretty(&receipt).expect("receipt JSON"),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && saved.is_ok(),
        "subnet fixture retained at {}: {}",
        root.display(),
        receipt
    );
}
