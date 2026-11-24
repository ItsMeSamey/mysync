//! Actual owned pairing/Provider/session/transport path; no native IP routes or TUN.
use super::*;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use std::{io::Write, net::Ipv4Addr};

fn require(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
fn name_query(account: &[u8; 32], device: &[u8; 32]) -> Vec<u8> {
    named_query(&centeral_sdk::device_names::device_hostname(
        account, device,
    ))
}
fn alias_query(account: &[u8; 32], label: &str) -> Vec<u8> {
    named_query(&format!(
        "{label}.{}",
        centeral_sdk::device_names::zone(account)
    ))
}
fn named_query(name: &str) -> Vec<u8> {
    let mut query = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        query.push(label.len() as u8);
        query.extend_from_slice(label.as_bytes());
    }
    query.extend_from_slice(&[0, 0, 1, 0, 1]);
    query
}
// The original Provider can be briefly busy after ordinary rename/event work.
// Retry only its documented SERVFAIL, within the existing owned exercise budget;
// every other response is returned unchanged for the exact caller assertion.
async fn settled_alias_answer(
    platform: &super::super::platform_packets::PlatformPackets,
    service: &CenteralService,
    query: &[u8],
) -> Result<Vec<u8>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let answer = platform.answer_name_for_test(service, query).await?;
            if answer.get(3) == Some(&2) {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            return Ok(answer);
        }
    })
    .await
    .map_err(|_| "Original alias authority remained busy")?
}
fn name_address(response: &[u8], address: Ipv4Addr) -> bool {
    response.get(..12) == Some(&[0x12, 0x34, 0x85, 0, 0, 1, 0, 1, 0, 0, 0, 0])
        && response.ends_with(&[
            0,
            1,
            0,
            1,
            0,
            0,
            0,
            0,
            0,
            4,
            address.octets()[0],
            address.octets()[1],
            address.octets()[2],
            address.octets()[3],
        ])
}
fn operation(root: &std::path::Path, index: usize) -> Result<SessionOperationId> {
    let operation = SessionOperationId {
        namespace: hex::encode(rand::random::<[u8; 16]>()),
        sequence: 1,
    };
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join(format!("mesh-operation-{index}.json")))
        .map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(&operation).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    std::fs::File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(operation)
}
fn packet(source: Ipv4Addr, destination: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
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
    let sum = bytes[..20]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u32, |sum, pair| {
            sum + u32::from(u16::from_be_bytes([pair[0], pair[1]]))
        });
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = (sum & 0xffff) + (sum >> 16);
    bytes[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    bytes
}
async fn negotiated(actors: &[Arc<Coordinator>]) -> Result<()> {
    loop {
        let statuses = actors
            .iter()
            .map(|actor| actor.status())
            .collect::<Vec<_>>();
        if statuses
            .iter()
            .all(|status| status.phase == Phase::NegotiatedNoNative)
        {
            return Ok(());
        }
        if statuses.iter().any(|status| {
            status.operation_error.is_some()
                || matches!(status.phase, Phase::Closed | Phase::CleanupPending)
        }) {
            return Err(format!("mesh negotiation did not complete: {statuses:?}"));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
async fn receive(actor: &Coordinator, service: &CenteralService) -> Result<owner::Packet> {
    loop {
        if let Some(packet) = actor.receive_packet(service).await? {
            return Ok(packet);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn exercise(
    pair: &mut OwnedMeshPair,
    services: &mut Vec<CenteralService>,
    actors: &mut Vec<Arc<Coordinator>>,
    held: &mut Option<owner::Packet>,
    platform: &mut Option<Arc<super::super::platform_packets::PlatformPackets>>,
    platform_case: bool,
) -> Result<()> {
    pair.setup().await?;
    services.push(pair.service(0)?);
    services.push(pair.service(1)?);
    let peers = [
        crate::service::decode_public_key(&pair.pair().side(0)?.device_id)?,
        crate::service::decode_public_key(&pair.pair().side(1)?.device_id)?,
    ];
    require(
        peers[0] != peers[1],
        "fixture device identities must differ",
    )?;
    require(
        pair.pair().side(0)?.account_id == pair.pair().side(1)?.account_id,
        "actual pairing did not establish one account",
    )?;
    let app = "owned.mesh.coordinator.regression";
    for (index, service) in services.iter().enumerate().take(2) {
        let client = pair.pair().client(index, app).await?;
        client
            .register_app("Owned mesh coordinator regression", vec![PROTOCOL.into()])
            .await
            .map_err(|e| e.to_string())?;
        let owner = owner::Owner::open(service, true).await?;
        for key in peers {
            let revision = owner
                .status()
                .revision
                .ok_or("mesh store revision absent")?;
            owner.include_device(service, revision, key).await?;
        }
        let revision = owner
            .status()
            .revision
            .ok_or("mesh store revision absent")?;
        owner.save_enabled(service, revision, true).await?;
    }
    let mut reviews = Vec::new();
    for index in 0..2 {
        let revision = services[index]
            .mesh
            .status()
            .revision
            .ok_or("mesh revision absent")?;
        reviews.push(Some(
            Review::capture(
                &services[index],
                app,
                peers[1 - index],
                revision,
                operation(pair.pair().root(), index)?,
                1280,
            )
            .await?,
        ));
    }
    // Start both retained coordinators. The responder may reconcile an already
    // pending request created after its explicit Owner opt-in; no frame is injected.
    for index in 0..2 {
        actors.push(
            services[index]
                .mesh
                .start_reviewed(
                    &services[index],
                    reviews[index].take().ok_or("review consumed")?,
                )
                .await?,
        );
    }
    tokio::time::timeout(Duration::from_secs(55), negotiated(actors))
        .await
        .map_err(|_| "actual mesh session/negotiation timeout")??;
    let first = actors[0].status();
    let second = actors[1].status();
    require(
        first.session == second.session && first.session.is_some(),
        "coordinators did not bind one actual session",
    )?;
    let agreement = first.agreement.clone().ok_or("first agreement missing")?;
    require(
        second.agreement.as_ref() == Some(&agreement),
        "actual peers negotiated different agreement",
    )?;
    require(
        agreement.initiator_nonce != [0; 32]
            && agreement.responder_nonce != [0; 32]
            && agreement.initiator_nonce != agreement.responder_nonce,
        "fresh handshake nonces absent",
    )?;
    require(
        agreement.initiator == *peers.iter().min().ok_or("no peer")?,
        "deterministic session initiator mismatch",
    )?;
    for service in services.iter().take(2) {
        let state = service.state.lock().await;
        let active = state
            .sessions
            .iter()
            .filter(|session| {
                session.owner_app == app
                    && session.protocol == PROTOCOL
                    && session.status == SessionStatus::Open
            })
            .count();
        require(
            active == 1,
            "more than one active mesh session on actual Provider",
        )?;
    }
    let addresses = if peers[0] == agreement.initiator {
        [agreement.initiator_address, agreement.responder_address]
    } else {
        [agreement.responder_address, agreement.initiator_address]
    };
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    let dns_binding = if !platform_case {
        use centeral_vpn::mesh_frontend::NameAnswer;
        let binding = actors[0]
            .native_binding(&services[0])
            .await?
            .ok_or("actual DNS binding busy")?;
        // Actual captured reviews, with a bounded in-memory host queue only: no helper/TUN.
        // An intervening host must not change the exact UI-reviewed DNS choice at admission.
        for (requested, host_mode) in [(false, true), (true, false), (false, false), (true, true)] {
            let review =
                super::super::native_host::Review::capture(&services[0], actors[0].clone())
                    .await?
                    .with_exact_device_names(requested);
            super::super::native_host::tests::check_name_mode_admission(
                review,
                host_mode,
                requested == host_mode,
            )?;
        }
        // Existing scalar opt-out may still use a host whose owner already opted in.
        let legacy =
            super::super::native_host::Review::capture(&services[0], actors[0].clone()).await?;
        super::super::native_host::tests::check_name_mode_admission(legacy, true, true)?;
        require(
            super::super::native_host::current_name_answer(
                &services[0],
                &actors[0],
                &binding,
                peers[1],
            )
            .await
                == NameAnswer::Address(addresses[1]),
            "actual DNS authority did not return saved negotiated peer address",
        )?;
        require(
            super::super::native_host::current_name_answer(
                &services[0],
                &actors[0],
                &binding,
                [99; 32],
            )
            .await
                == NameAnswer::NotFound,
            "unrelated DNS identity resolved",
        )?;
        let before = centeral_vpn::mesh_frontend::device_hostname(&binding.account, &peers[1]);
        let client = pair.pair().client(0, app).await?;
        client
            .rename_device(&hex::encode(peers[1]), "Renamed DNS display device")
            .await
            .map_err(|e| e.to_string())?;
        require(
            super::super::native_host::current_name_answer(
                &services[0],
                &actors[0],
                &binding,
                peers[1],
            )
            .await
                == NameAnswer::Address(addresses[1]),
            "display rename changed DNS address authority",
        )?;
        require(
            before == centeral_vpn::mesh_frontend::device_hostname(&binding.account, &peers[1]),
            "display rename changed stable hostname",
        )?;
        Some(binding)
    } else {
        None
    };
    let a = packet(addresses[0], addresses[1], b"owned mesh packet A");
    actors[0].send_packet(&services[0], a.clone()).await?;
    let received = tokio::time::timeout(Duration::from_secs(10), receive(&actors[1], &services[1]))
        .await
        .map_err(|_| "A receive timeout")??;
    require(
        received.bytes() == a,
        "A actual encrypted peer bytes differ",
    )?;
    drop(received);
    if platform_case {
        *platform = Some(
            super::super::platform_packets::PlatformPackets::captured_for_test(
                &services[0],
                actors[0].clone(),
            )
            .await?,
        );
    }
    let dns_account = crate::service::decode_public_key(&pair.pair().side(0)?.account_id)?;
    if let Some(platform) = platform.as_ref() {
        for (device, address) in [(peers[0], addresses[0]), (peers[1], addresses[1])] {
            let answer = platform
                .answer_name_for_test(&services[0], &name_query(&dns_account, &device))
                .await?;
            require(
                name_address(&answer, address),
                "Endpoint DNS did not use the actual negotiated identity/address",
            )?;
        }
        let foreign = platform
            .answer_name_for_test(&services[0], &name_query(&[99; 32], &peers[1]))
            .await?;
        require(
            foreign.get(3) == Some(&5) && foreign.get(6..8) == Some(&[0, 0]),
            "Endpoint DNS accepted another account zone",
        )?;
        let absent = platform
            .answer_name_for_test(&services[0], &name_query(&dns_account, &[99; 32]))
            .await?;
        require(
            absent.get(3) == Some(&3) && absent.get(6..8) == Some(&[0, 0]),
            "Endpoint DNS resolved an unenrolled device",
        )?;
        let replacement = platform
            .answer_name_for_test(&services[1], &name_query(&dns_account, &peers[1]))
            .await?;
        require(
            replacement.get(3) == Some(&2) && replacement.get(6..8) == Some(&[0, 0]),
            "Another Provider supplied Endpoint DNS authority",
        )?;
        require(
            platform
                .answer_name_for_test(&services[0], &[0; 12])
                .await
                .is_err(),
            "Endpoint DNS accepted a malformed question",
        )?;
        let client = pair.pair().client(0, app).await?;
        client
            .rename_device(&hex::encode(peers[1]), "Renamed endpoint DNS peer")
            .await
            .map_err(|e| e.to_string())?;
        let renamed = platform
            .answer_name_for_test(&services[0], &name_query(&dns_account, &peers[1]))
            .await?;
        require(
            name_address(&renamed, addresses[1]),
            "Mutable display name changed Endpoint DNS authority",
        )?;
        client
            .rename_device(&hex::encode(peers[1]), "Work-Laptop")
            .await
            .map_err(|e| e.to_string())?;
        let alias = alias_query(&dns_account, "WoRk-LaPtOp");
        let answer = settled_alias_answer(platform, &services[0], &alias).await?;
        require(
            name_address(&answer, addresses[1]),
            "Unique alias did not resolve actual enrolled peer",
        )?;
        let alias_binding = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(binding) = actors[0].native_binding(&services[0]).await? {
                    match super::super::platform_packets::alias_device(
                        &services[0],
                        &binding,
                        "work-laptop",
                    ) {
                        Err(centeral_sdk::device_names::NameAnswer::Unavailable) => {}
                        selected => {
                            require(
                                selected == Ok(Some(peers[1])),
                                "Actual catalog selected a different alias identity",
                            )?;
                            return Ok::<_, String>(binding);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "Actual alias binding remained busy")??;
        let foreign_alias = settled_alias_answer(
            platform,
            &services[0],
            &alias_query(&[99; 32], "work-laptop"),
        )
        .await?;
        require(
            foreign_alias.get(3) == Some(&5) && foreign_alias.get(6..8) == Some(&[0, 0]),
            "Alias crossed original account zone",
        )?;
        let changed_provider = platform.answer_name_for_test(&services[1], &alias).await?;
        require(
            changed_provider.get(3) == Some(&2) && changed_provider.get(6..8) == Some(&[0, 0]),
            "Alias used another original Provider",
        )?;
        // A disconnected/revoked record still occupies its name. This record is
        // test-owned catalog data only; it never enrolls another device/session.
        let tombstone_id = hex::encode([99; 32]);
        {
            let mut state = services[0].state.lock().await;
            require(
                !state.devices.iter().any(|d| d.id == tombstone_id),
                "Synthetic tombstone identity already present",
            )?;
            let mut duplicate = state
                .devices
                .iter()
                .find(|d| d.id == hex::encode(peers[1]))
                .ok_or("Original alias device missing")?
                .clone();
            duplicate.id = tombstone_id.clone();
            duplicate.name = "WORK-LAPTOP".into();
            duplicate.revoked = true;
            state.devices.push(duplicate);
        }
        require(
            super::super::platform_packets::checked_alias_answer(
                &services[0],
                &alias_binding,
                "work-laptop",
                Some(peers[1]),
                centeral_sdk::device_names::NameAnswer::Address(addresses[1]),
            ) == centeral_sdk::device_names::NameAnswer::Unavailable,
            "Final alias fence retained a positive answer after duplicate insertion",
        )?;
        let ambiguous = settled_alias_answer(platform, &services[0], &alias).await?;
        require(
            ambiguous.get(3) == Some(&3) && ambiguous.get(6..8) == Some(&[0, 0]),
            "Revoked duplicate silently transferred alias",
        )?;
        {
            let mut state = services[0].state.lock().await;
            let duplicate = state
                .devices
                .iter_mut()
                .find(|d| d.id == tombstone_id)
                .ok_or("Owned tombstone missing")?;
            duplicate.name = "Unenrolled".into();
            duplicate.revoked = false;
        }
        let unenrolled = settled_alias_answer(
            platform,
            &services[0],
            &alias_query(&dns_account, "unenrolled"),
        )
        .await?;
        require(
            unenrolled.get(3) == Some(&3) && unenrolled.get(6..8) == Some(&[0, 0]),
            "Alias granted access to an unenrolled catalog device",
        )?;
        services[0]
            .state
            .lock()
            .await
            .devices
            .retain(|d| d.id != tombstone_id);
        client
            .rename_device(&hex::encode(peers[1]), "Renamed-Laptop")
            .await
            .map_err(|e| e.to_string())?;
        // Exercise the exact production non-awaiting fence against a selected
        // identity changed after an actual authority observation. This is not a
        // claim that the complete query was suspended at a forced timing hook.
        require(
            super::super::platform_packets::checked_alias_answer(
                &services[0],
                &alias_binding,
                "work-laptop",
                Some(peers[1]),
                centeral_sdk::device_names::NameAnswer::Address(addresses[1]),
            ) == centeral_sdk::device_names::NameAnswer::Unavailable,
            "Final alias fence retained an address after rename",
        )?;
        let old_alias = settled_alias_answer(platform, &services[0], &alias).await?;
        require(
            old_alias.get(3) == Some(&3) && old_alias.get(6..8) == Some(&[0, 0]),
            "Rename retained an old alias",
        )?;
        let new_alias = settled_alias_answer(
            platform,
            &services[0],
            &alias_query(&dns_account, "renamed-laptop"),
        )
        .await?;
        require(
            name_address(&new_alias, addresses[1]),
            "Renamed alias lost exact enrolled identity",
        )?;
    }
    let b = packet(addresses[1], addresses[0], b"owned mesh packet B");
    actors[1].send_packet(&services[1], b.clone()).await?;
    if let Some(platform) = platform.as_ref() {
        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(write) = platform.poll(&services[0]).await? {
                    return Ok::<_, String>(write);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "platform receive timeout")??;
        require(
            received.bytes == b,
            "platform returned different actual encrypted bytes",
        )?;
        let replay = platform
            .poll(&services[0])
            .await?
            .ok_or("retained write missing")?;
        require(
            replay.id == received.id && replay.bytes == received.bytes,
            "lost poll response did not replay exact original write",
        )?;
    } else {
        *held = Some(
            tokio::time::timeout(Duration::from_secs(10), receive(&actors[0], &services[0]))
                .await
                .map_err(|_| "B receive timeout")??,
        );
        require(
            held.as_ref().is_some_and(|packet| packet.bytes() == b),
            "B actual encrypted peer bytes differ",
        )?;
    }
    // End the actual original network generation normally. A subsequent discovery
    // replacement cannot give this coordinator or counted Packet fresh authority.
    services[0]
        .network
        .as_ref()
        .ok_or("network absent")?
        .disconnect_generation(peers[1], first.generation);
    require(
        actors[0].send_packet(&services[0], a).await.is_err(),
        "old generation accepted a new packet",
    )?;
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    if let Some(binding) = dns_binding.as_ref() {
        require(
            super::super::native_host::current_name_answer(
                &services[0],
                &actors[0],
                binding,
                peers[1],
            )
            .await
                == centeral_vpn::mesh_frontend::NameAnswer::Unavailable,
            "ended original generation still answered DNS positively",
        )?;
    }
    if let Some(platform) = platform.as_ref() {
        let retired = platform
            .answer_name_for_test(&services[0], &name_query(&dns_account, &peers[1]))
            .await?;
        require(
            retired.get(3) == Some(&2) && retired.get(6..8) == Some(&[0, 0]),
            "Retired Endpoint DNS generation returned a cached answer",
        )?;
        require(
            platform.poll(&services[0]).await.is_err(),
            "pending write replay bypassed ended original generation",
        )?;
        require(
            platform.test_unknown_pending()? == (0, true),
            "refused replay released the counted original write",
        )?;
    }
    let pending = tokio::time::timeout(
        Duration::from_millis(25),
        actors[0].stop_and_join(&services[0]),
    )
    .await;
    require(
        pending.is_err(),
        "coordinator claimed closure with counted received packet still held",
    )?;
    require(
        actors[0].status().phase != Phase::Closed,
        "counted drain incorrectly reported closed",
    )?;
    held.take();
    if let Some(platform) = platform.as_ref() {
        // This test exports no packet to a native thread/descriptor. The bounded
        // exercise is its only writer; end that ownership with an unknown receipt.
        platform.finish_test_writer().await?;
        require(
            platform.test_unknown_pending()? == (1, false),
            "unacknowledged write was reported as delivered or leaked",
        )?;
    }
    for index in 0..2 {
        tokio::time::timeout(
            Duration::from_secs(15),
            actors[index].stop_and_join(&services[index]),
        )
        .await
        .map_err(|_| "actual coordinator cleanup timeout")??;
        require(
            actors[index].status().phase == Phase::Closed,
            "coordinator did not close",
        )?;
        let state = services[index].state.lock().await;
        require(
            state.sessions.iter().any(|session| {
                Some(&session.id) == first.session.as_ref()
                    && session.status == SessionStatus::Closed
            }),
            "durable local session did not close",
        )?;
        require(
            services[index].mesh.status().in_flight == 0,
            "mesh count remained after actual join",
        )?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "owned local paired Providers; run only through selected runtime owner"]
async fn actual_paired_coordinators_negotiate_bytes_and_retire_generation_after_count_drain() {
    run_pair_case(false).await;
}
#[tokio::test]
#[ignore = "owned local paired Providers; run only through selected runtime owner"]
async fn actual_pending_platform_write_revalidates_original_generation_and_retains_count() {
    run_pair_case(true).await;
}
async fn run_pair_case(platform_case: bool) {
    let mut pair = OwnedMeshPair::new().expect("owned fixture directory");
    let root = pair.pair().root().to_path_buf();
    let mut services = Vec::new();
    let mut actors = Vec::new();
    let mut held = None;
    let mut platform = None;
    // No assertions in the bounded exercise: every ordinary failure reaches
    // retained cleanup and the kept directory is reported, never removed.
    let exercise = {
        use std::future::Future;
        let future = exercise(
            &mut pair,
            &mut services,
            &mut actors,
            &mut held,
            &mut platform,
            platform_case,
        );
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(_) => std::task::Poll::Ready(Err(
                    "mesh exercise panicked; retained cleanup follows".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(180), guarded).await
    };
    held.take();
    let cleanup = tokio::time::timeout(Duration::from_secs(45), async {
        let mut errors = Vec::new();
        if let Some(platform) = platform.as_ref()
            && let Err(error) = platform.finish_test_writer().await
        {
            errors.push(error);
        }
        for service in &services {
            if let Err(error) = service.mesh.stop_coordinators(service).await {
                errors.push(error);
            }
            let owner = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?
                .owner
                .clone();
            if let Some(owner) = owner
                && let Err(error) = owner.retire().await
            {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            actors.clear();
            services.clear();
            pair.cleanup().await?;
            Ok::<_, String>(())
        } else {
            Err(errors.join("; "))
        }
    })
    .await;
    let remaining = pair.owned_remaining();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),"remaining":remaining,"native_routes_created":false,"physical_lan_claim":false});
    let evidence = std::fs::write(
        root.join("mesh-coordinator-result.json"),
        serde_json::to_vec_pretty(&receipt).expect("receipt JSON"),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        // Retain actual original task/service/network owners on unconfirmed
        // cleanup, not merely their directory. Process exit is not a join receipt.
        std::mem::forget((pair, actors, services, held, platform));
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && evidence.is_ok(),
        "mesh fixture retained at {}: {}",
        root.display(),
        receipt
    );
}

#[tokio::test]
async fn abort_before_coordinator_poll_closes_admission_but_retains_join_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = tempfile::tempdir().unwrap();
    let service = CenteralService::open(root.path().to_path_buf()).unwrap();
    let account = hex::encode(peeroxide::KeyPair::from_seed([41; 32]).public_key);
    let local = peeroxide::KeyPair::from_seed([42; 32]).public_key;
    service.set_local_public_key(account.clone()).await.unwrap();
    service
        .set_current_device_identity(hex::encode(local))
        .await
        .unwrap();
    let owner = owner::Owner::open(&service, true).await.unwrap();
    let (stop, _) = watch::channel(false);
    // No session or transport authority is fabricated by this lifecycle case.
    // The task is aborted before it can execute any coordinator operation.
    let coordinator = Arc::new(Coordinator {
        review: Review {
            caller_epoch: None,
            account,
            local,
            remote: [43; 32],
            provider: service.persistent_forward_instance.clone(),
            revision: 1,
            generation: 1,
            app: AppRecord {
                id: "owned.mesh.abort".into(),
                display_name: "Owned abort test".into(),
                protocols: vec![PROTOCOL.into()],
            },
            operation: SessionOperationId {
                namespace: hex::encode([4; 16]),
                sequence: 1,
            },
            mtu: 1280,
        },
        owner: owner.clone(),
        stop,
        close_admission: OnceLock::new(),
        owned: AsyncMutex::new(Owned::default()),
        job: AsyncMutex::new(Job::default()),
        status: Mutex::new(Status {
            phase: Phase::WaitingSession,
            session: None,
            generation: 1,
            agreement: None,
            operation_error: None,
            cleanup_error: None,
        }),
    });
    let closed = Arc::new(AtomicBool::new(false));
    let signal = closed.clone();
    assert!(
        coordinator
            .close_admission
            .set(Arc::new(move || {
                signal.store(true, Ordering::Release);
            }))
            .is_ok()
    );
    let guard = CloseCoordinator {
        owner: coordinator.clone(),
        completed: false,
    };
    let task = tokio::spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    task.abort();
    coordinator.job.lock().await.task = Some(task);
    let dropped_before_stop = tokio::time::timeout(Duration::from_secs(1), async {
        while !closed.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let phase_before_stop = coordinator.status().phase;
    let first = coordinator.stop_and_join(&service).await.unwrap_err();
    assert!(
        dropped_before_stop.is_ok(),
        "pre-spawn guard did not close admission before explicit Stop"
    );
    assert_eq!(phase_before_stop, Phase::CleanupPending);
    assert!(closed.load(Ordering::Acquire));
    assert_eq!(coordinator.status().phase, Phase::CleanupPending);
    assert_eq!(
        coordinator.stop_and_join(&service).await.unwrap_err(),
        first
    );
    assert!(coordinator.job.lock().await.joined);
    assert!(coordinator.job.lock().await.task.is_none());
    owner.retire().await.unwrap();
}
