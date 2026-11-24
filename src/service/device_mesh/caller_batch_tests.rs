//! Opt-in real same-account three-Provider enrollment and fixed packet-set routing.
//! No TUN, helper, Android service, external bootstrap or physical-LAN assertion.
//! Included as a child of caller::batch; fixture ownership remains explicit.
use super::*;
use crate::service::DeviceMeshPacketLease;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use std::{future::Future, net::Ipv4Addr, time::Duration};

fn require(value: bool, detail: &str) -> Result<()> {
    if value { Ok(()) } else { Err(detail.into()) }
}
fn ipv4(source: Ipv4Addr, destination: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 28 + payload.len()];
    bytes[0] = 0x45;
    let length = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&length.to_be_bytes());
    bytes[8] = 64;
    bytes[9] = 17;
    bytes[12..16].copy_from_slice(&source.octets());
    bytes[16..20].copy_from_slice(&destination.octets());
    bytes[20..22].copy_from_slice(&30000u16.to_be_bytes());
    bytes[22..24].copy_from_slice(&30001u16.to_be_bytes());
    bytes[24..26].copy_from_slice(&(8u16 + payload.len() as u16).to_be_bytes());
    bytes[28..].copy_from_slice(payload);
    let sum = bytes[..20].as_chunks::<2>().0.iter().fold(0u32, |sum, p| {
        sum + u32::from(u16::from_be_bytes([p[0], p[1]]))
    });
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = (sum & 0xffff) + (sum >> 16);
    bytes[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    bytes
}
async fn received(lease: &DeviceMeshPacketLease) -> Result<crate::service::DeviceMeshTunWrite> {
    loop {
        if let Some(write) = lease.poll().await? {
            return Ok(write);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
async fn admitted(lease: &DeviceMeshPacketLease, bytes: &[u8]) -> Result<()> {
    loop {
        if lease.send(bytes.to_vec()).await? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn name_queries_during_runtime_retirement(
    controller: &DeviceMeshController,
    service: &CenteralService,
    leases: &[DeviceMeshPacketLease],
    account: &[u8; 32],
    peer: &[u8; 32],
    address: Ipv4Addr,
) -> Result<()> {
    use std::task::Poll;
    let lease = leases
        .first()
        .ok_or("Original public packet lease absent")?;
    let mut question = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in centeral_sdk::device_names::device_hostname(account, peer).split('.') {
        question.push(label.len() as u8);
        question.extend_from_slice(label.as_bytes());
    }
    question.extend_from_slice(&[0, 0, 1, 0, 1]);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let answer = lease.answer_name(&question).await?;
            if answer.get(3) == Some(&2) {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            return require(
                answer.get(..12) == Some(&[0x12, 0x34, 0x85, 0, 0, 1, 0, 1, 0, 0, 0, 0])
                    && answer.ends_with(&address.octets()),
                "Public Endpoint query did not resolve its actual negotiated peer",
            );
        }
    })
    .await
    .map_err(|_| "Public Endpoint query remained busy")??;

    require(
        matches!(
            service
                .handle(
                    APP,
                    Request::RenameDevice {
                        device_id: hex::encode(peer),
                        name: "Queued-Alias-Peer".into(),
                    }
                )
                .await,
            Response::Applied
        ),
        "Owned alias rename did not complete",
    )?;
    let mut alias_question = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in format!(
        "queued-alias-peer.{}",
        centeral_sdk::device_names::zone(account)
    )
    .split('.')
    {
        alias_question.push(label.len() as u8);
        alias_question.extend_from_slice(label.as_bytes());
    }
    alias_question.extend_from_slice(&[0, 0, 1, 0, 1]);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let answer = lease.answer_name(&alias_question).await?;
            if answer.get(3) == Some(&2) {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            return require(
                answer.get(6..8) == Some(&[0, 1]) && answer.ends_with(&address.octets()),
                "Public original lease did not resolve its enrolled alias before retirement",
            );
        }
    })
    .await
    .map_err(|_| "Public original alias authority remained busy")??;

    let dns_address = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match lease.name_address(None).await {
                Err(error) if error == "Original DNS address authority is busy" => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(address) => match lease.name_address(Some(address)).await {
                    Err(error) if error == "Original DNS address authority is busy" => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(validated) => {
                        require(
                            validated == address,
                            "Original DNS address validation silently relocated the frontend",
                        )?;
                        return Ok(address);
                    }
                    Err(error) => return Err(error),
                },
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| "Public DNS address authority remained busy")??;
    require(
        leases
            .iter()
            .all(|original| original.plan().local_address != dns_address),
        "Selected local DNS address collided with an actual device",
    )?;

    // try_lock succeeds only without an earlier queued owner. Acquiring with
    // lock().await could leave existing FIFO waiters ahead of our deliberate query.
    let state = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(state) = service.state.try_lock() {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .map_err(|_| "Original Provider state did not reach the query setup point")?;

    // This finite phase has no packet thread or OS write. Disable only Tokio's
    // cooperative budget here, so Pending means the held state/IO barriers and
    // the original writer joins cannot yield to retirement before they finish.
    // Real contended locks remain ordinary awaits; there is no polling loop.
    tokio::task::unconstrained(async {
        let (first_pending, second_pending, retiring, first_rejected, second_rejected) = {
            let first = lease.answer_name(&question);
            tokio::pin!(first);
            let first_pending = std::future::poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx).is_pending())).await;
            // Canonical first query retains io; the original alias queues behind
            // it and must reject before touching its catalog after retirement.
            let second = lease.answer_name(&alias_question);
            tokio::pin!(second);
            let second_pending = std::future::poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await;
            controller.runtime.retirement.request();
            let retiring = controller.runtime.retirement_status() == RetirementStatus::Retiring;
            drop(state);
            let first_rejected = first_pending && std::future::poll_fn(|cx| Poll::Ready(matches!(
                first.as_mut().poll(cx), Poll::Ready(Err(ref error))
                    if error == "Original Provider is no longer available for this action"
            ))).await;
            // A missing pre-authority runtime check would block the queued query
            // on this state lock instead of rejecting before it reads authority.
            let second_rejected = if let (true, Ok(_state)) = (second_pending, service.state.try_lock()) {
                std::future::poll_fn(|cx| Poll::Ready(matches!(
                    second.as_mut().poll(cx), Poll::Ready(Err(ref error))
                        if error == "Original Provider is no longer available for this action"
                ))).await
            } else { false };
            (first_pending, second_pending, retiring, first_rejected, second_rejected)
        };
        let address_rejected = {
            let address = lease.name_address(Some(dns_address));
            tokio::pin!(address);
            std::future::poll_fn(|cx| Poll::Ready(matches!(address.as_mut().poll(cx),
                Poll::Ready(Err(ref error)) if error == "Original Provider is no longer available for this action"))).await
        };
        for lease in leases { lease.request_stop(); lease.writer_joined().await?; }
        require(first_pending && second_pending, "Actual name queries did not reach both original barriers")?;
        require(address_rejected, "Local DNS address validation bypassed original runtime retirement")?;
        require(retiring && first_rejected && second_rejected, "Public name query bypassed original runtime retirement around an await")
    }).await
}

async fn partial_start_then_stop(pair: &OwnedMeshPair, selected: &[String]) -> Result<()> {
    let mut controller = pair.controller(0)?;
    let service = pair.service(0)?;
    let review = controller.review_devices(selected).await?;
    let (checkpoint, reached, release) = BatchCheckpoint::new(BatchPoint::Started(1));
    controller.batch_checkpoint = Some(checkpoint);
    let start = controller.enable_devices_reviewed(review);
    tokio::pin!(start);
    tokio::select! {
        reached = reached => { reached.map_err(|_| "partial-start checkpoint disappeared")?; }
        result = &mut start => { return Err(format!("batch ended before first actual start checkpoint: {result:?}")); }
    }
    let owner = service
        .mesh
        .caller_owner()?
        .ok_or("partial-start owner absent")?;
    let records: Vec<_> = owner
        .caller_journal(&service, false)
        .await?
        .ok_or("partial-start journal absent")?
        .records()
        .cloned()
        .collect();
    require(
        records.len() == 2,
        "actual first coordinator started before both intents were durable",
    )?;
    require(
        service
            .mesh
            .inner
            .lock()
            .map_err(|_| "slot poisoned")?
            .coordinators
            .len()
            == 1,
        "checkpoint did not retain exactly the actual first coordinator",
    )?;
    require(
        records
            .iter()
            .map(|record| hex::encode(record.device))
            .collect::<Vec<_>>()
            == selected,
        "partial start retained a different selected set",
    )?;
    require(
        records[0].revision == records[1].revision,
        "partial start mixed policy revisions",
    )?;
    controller.request_stop()?;
    drop(release);
    require(
        start.await.is_err(),
        "batch resumed second coordinator after actual Stop",
    )?;
    require(
        service
            .mesh
            .inner
            .lock()
            .map_err(|_| "slot poisoned")?
            .coordinators
            .len()
            == 1,
        "Stop allowed second coordinator enrollment",
    )?;
    for index in 0..3 {
        pair.controller(index)?.stop().await?;
    }
    require(
        owner
            .caller_journal(&service, false)
            .await?
            .ok_or("partial-start retired journal absent")?
            .records()
            .next()
            .is_none(),
        "partial-start Stop lost or retained an unresolved selected intent",
    )?;
    Ok(())
}

async fn replace_addressed_disjoint_selection(
    pair: &OwnedMeshPair,
    selected: &[String],
) -> Result<()> {
    let controller = pair.controller(0)?;
    let service = pair.service(0)?;
    let owner = service
        .mesh
        .caller_owner()?
        .ok_or("prewarmed owner absent")?;
    let book = owner.caller_book(&service).await?;
    require(
        book.enabled(),
        "replacement fixture policy was not already enabled",
    )?;
    for device in selected {
        book.address(crate::service::decode_public_key(device)?)
            .map_err(|error| format!("{error:?}"))?;
    }
    let revision = book.revision();
    controller
        .enable_reviewed(controller.review_device(&selected[0]).await?)
        .await?;
    let old_actor = service
        .mesh
        .inner
        .lock()
        .map_err(|_| "slot poisoned")?
        .coordinators
        .get(&crate::service::decode_public_key(&selected[0])?)
        .cloned()
        .ok_or("actual original A coordinator absent")?;
    let old_journal = owner
        .caller_journal(&service, false)
        .await?
        .ok_or("A journal absent")?;
    let old_intent = old_journal
        .records()
        .next()
        .cloned()
        .ok_or("A original intent absent")?;
    require(
        old_journal.records().count() == 1 && hex::encode(old_intent.device) == selected[0],
        "A enrollment created a different original set",
    )?;
    let next = vec![selected[1].clone()];
    let review = controller.review_devices(&next).await?;
    require(
        review.devices() == next.as_slice(),
        "replacement review changed selected B",
    )?;
    require(
        review.stops_devices() == &selected[..1],
        "addressed disjoint replacement failed to disclose original A",
    )?;
    controller.enable_devices_reviewed(review).await?;
    require(
        old_actor.status().phase == coordinator::Phase::Closed,
        "replacement returned before original A coordinator joined",
    )?;
    let keys: Vec<_> = service
        .mesh
        .inner
        .lock()
        .map_err(|_| "slot poisoned")?
        .coordinators
        .keys()
        .map(hex::encode)
        .collect();
    require(
        keys == next,
        "replacement left original A or another coordinator enrolled",
    )?;
    let saved = owner
        .caller_journal(&service, false)
        .await?
        .ok_or("replacement journal absent")?;
    let rows: Vec<_> = saved.records().cloned().collect();
    require(
        rows.len() == 1 && hex::encode(rows[0].device) == selected[1],
        "replacement retained a mixed selected operation set",
    )?;
    require(
        rows[0].revision == revision && owner.caller_book(&service).await?.revision() == revision,
        "replacement only passed by changing the prewarmed policy",
    )?;
    require(
        rows[0].operation.namespace == old_intent.operation.namespace
            && rows[0].operation.sequence > old_intent.operation.sequence,
        "replacement reused original A operation identity",
    )?;
    let replay = service
        .handle(
            APP,
            Request::OpenSessionIdempotent {
                operation: old_intent.operation,
                target: Target::Device {
                    device_id: selected[0].clone(),
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::Datagram,
                metadata: std::collections::BTreeMap::from([(
                    "centeral.mesh.coordinator".into(),
                    "1".into(),
                )]),
            },
        )
        .await;
    require(
        matches!(replay, Response::Error { ref code, .. } if code == "operation_retired"),
        "replacement did not durably fence the original A operation",
    )?;
    for index in 0..3 {
        pair.controller(index)?.stop().await?;
    }
    Ok(())
}

async fn exercise_three(
    pair: &mut OwnedMeshPair,
    leases: &mut Vec<DeviceMeshPacketLease>,
) -> Result<()> {
    pair.setup_three().await?;
    let devices = (0..3)
        .map(|index| Ok(pair.pair().side(index)?.device_id.clone()))
        .collect::<Result<Vec<_>>>()?;
    let mut selected = devices[1..].to_vec();
    selected.sort();
    let central = pair.controller(0)?;
    // Real remote reviews/enrollment; neither SessionRecord nor account proof is injected.
    for index in 1..3 {
        let remote = pair.controller(index)?;
        remote
            .enable_reviewed(remote.review_device(&devices[0]).await?)
            .await?;
    }
    partial_start_then_stop(pair, &selected).await?;
    // Explicit fresh reviews after real Stop/join; no restored auto-activation.
    for index in 1..3 {
        let remote = pair.controller(index)?;
        remote
            .enable_reviewed(remote.review_device(&devices[0]).await?)
            .await?;
    }
    replace_addressed_disjoint_selection(pair, &selected).await?;
    // Selection replacement completed its original joins. The final full-set
    // traffic phase uses another explicit review on all three original Providers.
    for index in 1..3 {
        let remote = pair.controller(index)?;
        remote
            .enable_reviewed(remote.review_device(&devices[0]).await?)
            .await?;
    }
    let review = central.review_devices(&selected).await?;
    require(
        review.devices() == selected.as_slice(),
        "review changed the exact selected set",
    )?;
    require(
        review.stops_devices().is_empty(),
        "new set disclosed unrelated existing work",
    )?;
    central.enable_devices_reviewed(review).await?;
    let service = pair.service(0)?;
    let owner = service
        .mesh
        .caller_owner()?
        .ok_or("central mesh owner missing")?;
    let book = owner.caller_book(&service).await?;
    let journal = owner
        .caller_journal(&service, false)
        .await?
        .ok_or("central journal missing")?;
    let intents: Vec<_> = journal.records().cloned().collect();
    require(
        intents.len() == 2,
        "batch did not retain exactly both original operations",
    )?;
    require(
        intents
            .iter()
            .all(|intent| intent.revision == book.revision()),
        "selected peers captured different policy revisions",
    )?;
    require(
        intents
            .iter()
            .map(|intent| hex::encode(intent.device))
            .collect::<Vec<_>>()
            == selected,
        "journal selected set differs",
    )?;
    require(
        intents[0].operation.namespace == intents[1].operation.namespace
            && intents[0].operation.sequence + 1 == intents[1].operation.sequence,
        "batch operation identities are not a contiguous original suffix",
    )?;
    loop {
        let snapshots = central.snapshots(&selected).await?;
        if snapshots
            .iter()
            .all(|row| row.phase == DeviceMeshPhase::NegotiatedNoNative)
        {
            let mut remotes_ready = true;
            for index in 1..3 {
                remotes_ready &= pair.controller(index)?.snapshot(&devices[0]).await?.phase
                    == DeviceMeshPhase::NegotiatedNoNative;
            }
            if remotes_ready {
                break;
            }
        }
        require(
            !snapshots.iter().any(|row| {
                row.error.is_some()
                    || matches!(
                        row.phase,
                        DeviceMeshPhase::Closed | DeviceMeshPhase::CleanupPending
                    )
            }),
            "batch coordinator entered failure while negotiating",
        )?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // One actual central platform capability contains both peers. This test owns
    // the only synchronous byte consumer; it creates no platform writer thread.
    leases.push(central.packet_lease(&selected).await?);
    for index in 1..3 {
        leases.push(
            pair.controller(index)?
                .packet_lease(&[devices[0].clone()])
                .await?,
        );
    }
    require(
        leases[0].plan().peer_addresses.len() == 2,
        "central lease omitted a selected peer",
    )?;
    for index in 1..3 {
        let local = leases[0].plan().local_address;
        let remote = leases[index].plan().local_address;
        require(
            leases[0]
                .plan()
                .peer_addresses
                .iter()
                .any(|(device, address)| device == &devices[index] && *address == remote),
            "actual negotiated route does not bind selected peer",
        )?;
        let outbound = ipv4(
            local,
            remote,
            format!("central to selected {index}").as_bytes(),
        );
        admitted(&leases[0], &outbound).await?;
        let write = received(&leases[index]).await?;
        require(write.bytes == outbound, "remote decoded bytes differ")?;
        // No OS write was attempted; settle as not-written after inspecting bytes.
        leases[index].settle_write(write.id, false)?;
        let inbound = ipv4(
            remote,
            local,
            format!("selected {index} to central").as_bytes(),
        );
        admitted(&leases[index], &inbound).await?;
        let write = received(&leases[0]).await?;
        require(write.bytes == inbound, "central decoded bytes differ")?;
        let replay = leases[0]
            .poll()
            .await?
            .ok_or("original pending central write disappeared")?;
        require(
            replay.id == write.id && replay.bytes == write.bytes,
            "pending write replay changed identity or bytes",
        )?;
        leases[0].settle_write(write.id, false)?;
    }
    name_queries_during_runtime_retirement(
        &central,
        &service,
        leases,
        &crate::service::decode_public_key(&pair.pair().side(0)?.account_id)?,
        &crate::service::decode_public_key(&devices[1])?,
        leases[1].plan().local_address,
    )
    .await?;
    leases.clear();
    for index in 0..3 {
        pair.controller(index)?.stop().await?;
    }
    let empty = owner
        .caller_journal(&service, false)
        .await?
        .ok_or("retired journal missing")?;
    require(
        empty.records().next().is_none(),
        "batch stop left an original operation unretired",
    )?;
    for index in 0..3 {
        require(
            pair.service(index)?.mesh.status().in_flight == 0,
            "packet count remained after actual stop",
        )?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "three owned paired Providers; selected runtime owner only; no native interface"]
async fn actual_batch_two_remote_devices_share_revision_and_exchange_encrypted_packets() {
    let mut pair = OwnedMeshPair::new().expect("owned fixture directory");
    let (retirement_release, retired_gate) = tokio::sync::watch::channel(false);
    let barrier: crate::service::runtime_retirement::Cleanup = Arc::new(move || {
        let mut gate = retired_gate.clone();
        Box::pin(async move {
            while !*gate.borrow_and_update() {
                gate.changed()
                    .await
                    .map_err(|_| "Original name-query test barrier lost its owner")?;
            }
            Ok(())
        })
    });
    pair.set_first_runtime_retirement_barrier(barrier)
        .expect("original runtime barrier selection");
    let root = pair.pair().root().to_path_buf();
    let mut leases = Vec::new();
    let exercise = {
        let future = exercise_three(&mut pair, &mut leases);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(_) => std::task::Poll::Ready(Err(
                    "batch exercise panicked; original owners retained for cleanup".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(240), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        let mut errors = Vec::new();
        for lease in &leases {
            lease.request_stop();
            if let Err(error) = lease.writer_joined().await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            leases.clear();
        }
        for index in 0..3 {
            if let Ok(controller) = pair.controller(index)
                && let Err(error) = controller.stop().await
            {
                errors.push(error);
            }
        }
        retirement_release.send_replace(true);
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        pair.cleanup().await
    })
    .await;
    let remaining = pair.owned_remaining();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),"remaining":remaining,"native_tun":false,"physical_lan":false});
    let saved = std::fs::write(
        root.join("mesh-batch-result.json"),
        serde_json::to_vec_pretty(&receipt).expect("receipt JSON"),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget((pair, leases));
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && saved.is_ok(),
        "batch fixture retained at {}: {}",
        root.display(),
        receipt
    );
}
