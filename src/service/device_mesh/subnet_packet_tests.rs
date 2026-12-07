//! Real Provider/session/transport tests. No TUN, forwarding or native routes.
use super::*;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use crate::service::{Handler, Request, Response, SessionRoute};
use centeral_sdk::protocol::{AppRegistration, SessionOperationId};
use std::{collections::BTreeMap, future::Future, net::Ipv4Addr};

#[path = "subnet_withdrawal_packet_tests.rs"]
mod withdrawal;

fn require(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
#[test]
fn endpoint_protocol_or_ambiguous_session_is_not_subnet_capability() {
    let binding = Binding {
        account: [1; 32],
        local: [2; 32],
        remote: [3; 32],
        provider: "fixture".into(),
        epoch: 1,
        book: None,
        app: None,
        generation: Some(1),
        owned: Vec::new(),
    };
    let mut state = ServiceState::default();
    state.apps.push(registration());
    state.sessions.push(SessionRecord {
        id: "exact-session".into(),
        owner_app: codec::APP.into(),
        target: Target::device(hex::encode([3; 32])),
        protocol: codec::PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Open,
        metadata: BTreeMap::new(),
        created_at: 1,
    });
    let route = SessionRoute {
        controlled: None,
        account_public_key: hex::encode([1; 32]),
        device_id: Some(hex::encode([3; 32])),
        initiated_by_local: true,
        status: SessionStatus::Open,
    };
    state
        .session_routes
        .insert("exact-session".into(), vec![route.clone()]);
    assert!(session_current(&state, &binding, "exact-session").is_ok());
    let mut old = state.clone();
    old.sessions[0].protocol = "centeral.mesh.ip.v1".into();
    assert!(session_current(&old, &binding, "exact-session").is_err());
    old = state.clone();
    old.apps.clear();
    assert!(session_current(&old, &binding, "exact-session").is_err());
    old = state.clone();
    old.session_routes
        .get_mut("exact-session")
        .unwrap()
        .push(route);
    assert!(session_current(&old, &binding, "exact-session").is_err());
    old = state.clone();
    old.session_routes.get_mut("exact-session").unwrap()[0].device_id = Some(hex::encode([4; 32]));
    assert!(session_current(&old, &binding, "exact-session").is_err());
    old = state.clone();
    old.sessions[0].status = SessionStatus::Closed;
    assert!(session_current(&old, &binding, "exact-session").is_err());
    let original = &state.sessions[0];
    assert!(!terminal_same(original, Some(original)));
    assert!(!terminal_same(original, None));
    let mut terminal = original.clone();
    terminal.status = SessionStatus::Closed;
    assert!(terminal_same(original, Some(&terminal)));
    terminal.created_at += 1;
    assert!(!terminal_same(original, Some(&terminal)));
    old = state;
    old.sessions[0].target = Target::account_device(hex::encode([9; 32]), hex::encode([3; 32]));
    assert!(session_current(&old, &binding, "exact-session").is_err());
}
fn packet(source: Ipv4Addr, destination: Ipv4Addr) -> Vec<u8> {
    let mut bytes = vec![0; 28];
    bytes[0] = 0x45;
    bytes[2..4].copy_from_slice(&28u16.to_be_bytes());
    bytes[8] = 64;
    bytes[9] = 17;
    bytes[12..16].copy_from_slice(&source.octets());
    bytes[16..20].copy_from_slice(&destination.octets());
    bytes[20..28].copy_from_slice(&[0x23, 0x45, 0x34, 0x56, 0, 8, 0, 0]);
    let mut sum = 0u32;
    for part in bytes[..20].as_chunks::<2>().0 {
        sum += u32::from(u16::from_be_bytes([part[0], part[1]]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    bytes[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    bytes
}
async fn wait_ready(a: &DeviceSubnetPacketLease, b: &DeviceSubnetPacketLease) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if a.status()?.negotiated && b.status()?.negotiated {
                return Ok::<_, String>(());
            }
            if let Some(error) = a.status()?.error.or(b.status()?.error) {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "Actual distinct subnet negotiation timed out")?
}
async fn receive(lease: &DeviceSubnetPacketLease) -> Result<DeviceSubnetPacket> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(packet) = lease.receive_packet().await? {
                return Ok::<_, String>(packet);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| "Actual subnet packet not received")?
}
async fn open_session(
    pair: &OwnedMeshPair,
    (c, r): (
        &super::super::super::DeviceMeshController,
        &super::super::super::DeviceMeshController,
    ),
    (cs, rs): (&CenteralService, &CenteralService),
    (cid, rid): (&str, &str),
    prefix: Ipv4Prefix,
    grant: u64,
    operation: SessionOperationId,
) -> Result<SessionRecord> {
    let sequence = operation.sequence;
    std::fs::write(
        pair.pair().root().join("subnet-packet-operation.json"),
        serde_json::to_vec(&operation).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let response = cs
        .handle(
            codec::APP,
            Request::OpenSessionIdempotent {
                operation,
                target: Target::device(rid.to_owned()),
                protocol: codec::PROTOCOL.into(),
                transport: SessionTransport::Datagram,
                metadata: BTreeMap::new(),
            },
        )
        .await;
    let session = match response {
        Response::Session(session) => session,
        Response::Error { code, .. } => {
            let code: String = code.chars().take(128).collect();
            return Err(format!(
                "Actual subnet session open failed; operation sequence={sequence}, error_code={code:?}; original operation retained"
            ));
        }
        other => {
            return Err(format!(
                "Actual subnet session open failed; operation sequence={sequence}, unexpected variant={:?}; original operation retained",
                std::mem::discriminant(&other)
            ));
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if rs.state.lock().await.sessions.iter().any(|row| {
                row.id == session.id
                    && row.owner_app == codec::APP
                    && row.status == SessionStatus::Requested
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "Exact incoming session request absent")?;
    require(
        matches!(
            rs.handle(
                codec::APP,
                Request::AcceptSession {
                    session_id: session.id.clone()
                }
            )
            .await,
            Response::Applied
        ),
        "ordinary exact subnet session acceptance failed",
    )?;
    let mut last_router = None;
    let mut last_consumer = None;
    let ready = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let router = r
                .review_subnet_packet_session(cid, &session.id, prefix, grant, false)
                .await;
            let consumer = c
                .review_subnet_packet_session(rid, &session.id, prefix, grant, true)
                .await;
            let ready = router.is_ok() && consumer.is_ok();
            last_router = router
                .err()
                .map(|e| e.chars().take(512).collect::<String>());
            last_consumer = consumer
                .err()
                .map(|e| e.chars().take(512).collect::<String>());
            if ready {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    ready.map_err(|_| format!("Original subnet session not mutually open; router={last_router:?}; consumer={last_consumer:?}"))??;
    require(
        c.review_subnet_packet_session(rid, &session.id, prefix, grant, false)
            .await
            .is_err(),
        "consumer accepted router role without own publication",
    )?;
    Ok(session)
}
async fn exercise_native_ledger(
    client: DeviceSubnetPacketLease,
    router: &DeviceSubnetPacketLease,
    controller: &super::super::super::DeviceMeshController,
    router_id: &str,
    grant: u64,
) -> Result<()> {
    let (native, cleanup) = client.into_native_writer().await?.activate().await?;
    let mut retained_native = Some(native);
    // This fixture owns no descriptor or helper; its one native writer is this function.
    // Retain the handle outside the guarded future so any assertion/error can settle it.
    let exercise = {
        let future = async {
            let native = retained_native
                .as_ref()
                .ok_or("native data handle absent")?;
            let plan = native.plan();
            require(
                plan.role == DeviceSubnetNativeRole::Consumer && plan.grant_revision == grant,
                "native plan changed original role/grant",
            )?;
            require(
                plan.remote_device == router_id && plan.local_address == plan.consumer_address,
                "native plan changed original peer/address",
            )?;
            require(
                plan.mtu == 1280 && native.status()?.transit == DeviceSubnetTransit::Unsupported,
                "native comparison plan claimed route readiness",
            )?;
            native.validate_current().await?;
            router
                .send_packet(packet(
                    "192.168.40.7".parse().unwrap(),
                    plan.consumer_address,
                ))
                .await?;
            let write = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(write) = native.poll().await? {
                        return Ok::<_, String>(write);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .map_err(|_| "native packet poll")??;
            require(
                native.poll().await? == Some(write.clone()),
                "lost native poll did not replay exact ID/bytes",
            )?;
            let clear = controller.clear_subnet_selection();
            tokio::pin!(clear);
            require(
                tokio::time::timeout(Duration::from_millis(20), &mut clear)
                    .await
                    .is_err(),
                "selection clear passed before original native writer settled",
            )?;
            require(
                native.validate_current().await.is_err() && native.poll().await.is_err(),
                "native writer survived original authority revocation",
            )?;
            require(
                cleanup.stop().await.is_err(),
                "native Stop accepted an unjoined writer",
            )?;
            require(
                native.status()?.pending_write && native.status()?.written == 0,
                "revocation invented native write delivery",
            )?;
            // Losing the data handle must close admission without losing cleanup ownership.
            drop(retained_native.take());
            require(
                cleanup.status()?.pending_write,
                "data Drop lost the original counted write",
            )?;
            let joined = cleanup.writer_joined().await?;
            require(
                joined.writer_joined && joined.unknown_delivery == 1 && !joined.pending_write,
                "missing native reply was not retained as unknown after join",
            )?;
            tokio::time::timeout(Duration::from_secs(5), &mut clear)
                .await
                .map_err(|_| "native writer selection drain")??;
            Ok::<_, String>(())
        };
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err("native ledger fixture panicked".into())),
            }
        });
        tokio::time::timeout(Duration::from_secs(15), guarded).await
    };
    // No OS resource was ever started; the fixture's synchronous writer has now ended.
    drop(retained_native.take());
    let joined = cleanup.writer_joined().await;
    let stopped = tokio::time::timeout(Duration::from_secs(5), cleanup.stop()).await;
    exercise.map_err(|_| "native ledger fixture deadline")??;
    joined?;
    stopped.map_err(|_| "native ledger fixture cleanup")??;
    controller
        .select_subnet_grants(
            router_id,
            &[grant],
            controller.subnet_status().await?.checkpoint_revision,
        )
        .await?;
    Ok(())
}

async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
    pair.setup_runtime_pair().await?;
    let c = pair.controller(0)?;
    let r = pair.controller(1)?;
    let cs = pair.service(0)?;
    let rs = pair.service(1)?;
    let cid = pair.pair().side(0)?.device_id.clone();
    let rid = pair.pair().side(1)?.device_id.clone();
    for (controller, service, remote) in [(&c, &cs, &rid), (&r, &rs, &cid)] {
        controller
            .enable_subnet_setup(controller.review_subnet_setup(remote).await?)
            .await?;
        let addresses = controller.review_subnet_packet_addresses(remote).await?;
        controller
            .initialize_subnet_packet_addresses(addresses)
            .await?;
        let app = controller.subnet_packet_registration();
        require(
            matches!(
                service
                    .handle(
                        &app.id,
                        Request::RegisterApp(AppRegistration {
                            display_name: app.display_name,
                            protocols: app.protocols
                        })
                    )
                    .await,
                Response::App(_)
            ),
            "normal explicit packet registration failed",
        )?;
    }
    let prefix: Ipv4Prefix = "192.168.40.0/24".parse().map_err(|_| "prefix")?;
    let expiry = crate::service::unix_millis() + 600_000;
    r.save_subnet_publication(
        r.review_subnet_publication(&cid, vec![prefix], expiry)
            .await?,
    )
    .await?;
    r.send_saved_subnet_publication(&cid, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if c.review_subnet_prefix(&rid, prefix).await.is_ok() {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "Actual advertisement not observed")??;
    let grant = c
        .approve_subnet_prefix(c.review_subnet_prefix(&rid, prefix).await?)
        .await?
        .grant_revision
        .ok_or("grant")?;
    let revision = c.subnet_status().await?.checkpoint_revision;
    c.select_subnet_grants(&rid, &[grant], revision).await?;
    // One caller namespace survives the exercise; each Open has a fresh sequence.
    // Namespace watermarks are intentionally retained by the ordinary service.
    let namespace = hex::encode(rand::random::<[u8; 16]>());
    // More than the concurrent-owner bound must remain usable after exact,
    // ordinarily closed sessions. The same still-open consumed ID stays denied.
    for index in 0..65 {
        let operation = SessionOperationId {
            namespace: namespace.clone(),
            sequence: index + 1,
        };
        let session = open_session(
            pair,
            (&c, &r),
            (&cs, &rs),
            (&cid, &rid),
            prefix,
            grant,
            operation,
        )
        .await?;
        let router = r
            .start_subnet_packet_session(
                r.review_subnet_packet_session(&cid, &session.id, prefix, grant, false)
                    .await?,
            )
            .await?;
        let client = c
            .start_subnet_packet_session(
                c.review_subnet_packet_session(&rid, &session.id, prefix, grant, true)
                    .await?,
            )
            .await?;
        wait_ready(&client, &router).await?;
        if index == 1 {
            let owner = cs.mesh.caller_owner()?.ok_or("original owner")?;
            owner.caller_journal(&cs, true).await?;
            require(
                client
                    .send_packet(packet(
                        client.peer.reviewed.terms.consumer_address,
                        "192.168.40.7".parse().unwrap(),
                    ))
                    .await
                    .is_err(),
                "caller recovery retained old packet checkpoint authority",
            )?;
        }
        if index == 2 {
            let endpoint = super::super::endpoint_registration();
            require(
                matches!(
                    cs.handle(
                        &endpoint.id,
                        Request::RegisterApp(AppRegistration {
                            display_name: endpoint.display_name,
                            protocols: endpoint.protocols,
                        })
                    )
                    .await,
                    Response::App(_)
                ),
                "explicit endpoint registration",
            )?;
            require(
                client
                    .send_packet(packet(
                        client.peer.reviewed.terms.consumer_address,
                        "192.168.40.7".parse().unwrap(),
                    ))
                    .await
                    .is_err(),
                "endpoint registration replacement retained old packet authority",
            )?;
            c.select_subnet_grants(&rid, &[grant], c.subnet_status().await?.checkpoint_revision)
                .await?;
        }
        if index == 3 {
            // Remove only the real owned fixture's authenticated proof. Restore it
            // before asserting/cleanup; this is an admission test, not a claim that
            // a new proof was authenticated over the transport.
            let peer = crate::service::decode_public_key(&cid)?;
            let proof = rs
                .peer_accounts
                .write()
                .map_err(|_| "proof lock")?
                .remove(&peer)
                .ok_or("original proof")?;
            let result = router
                .send_packet(packet(
                    "192.168.40.7".parse().unwrap(),
                    client.peer.reviewed.terms.consumer_address,
                ))
                .await;
            rs.peer_accounts
                .write()
                .map_err(|_| "proof lock")?
                .insert(peer, proof);
            require(
                result.is_err(),
                "router admitted packet without current authenticated account proof",
            )?;
        }
        if index == 0 {
            router
                .send_packet(packet(
                    "192.168.40.7".parse().unwrap(),
                    client.peer.reviewed.terms.consumer_address,
                ))
                .await?;
            let retained = receive(&client).await?;
            let clear = c.clear_subnet_selection();
            tokio::pin!(clear);
            require(
                tokio::time::timeout(Duration::from_millis(20), &mut clear)
                    .await
                    .is_err(),
                "public clear-selection reported success before packet drain",
            )?;
            require(
                client
                    .send_packet(packet(
                        client.peer.reviewed.terms.consumer_address,
                        "192.168.40.7".parse().unwrap(),
                    ))
                    .await
                    .is_err(),
                "clear-selection admitted new packet",
            )?;
            drop(retained);
            tokio::time::timeout(Duration::from_secs(5), &mut clear)
                .await
                .map_err(|_| "public clear-selection drain")??;
            let revision = c.subnet_status().await?.checkpoint_revision;
            c.select_subnet_grants(&rid, &[grant], revision).await?;
        }
        if (9..=11).contains(&index) {
            let peer = router.peer.clone();
            let prepared = router.into_native_writer().await?;
            require(
                prepared.plan().role == native::DeviceSubnetNativeRole::Router,
                "actual incoming enrollment lost its Router role",
            )?;
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            match index {
                9 => native::test_stop_while_original_state_is_held(prepared, &rs).await?,
                10 => require(
                    prepared.start_linux_consumer().is_err(),
                    "Consumer-only public entry accepted an actual Router preparation",
                )?,
                11 => {
                    peer.close();
                    require(
                        prepared.start_linux_native().is_err(),
                        "stopped Router enrollment admitted an ordinary helper launch",
                    )?;
                }
                _ => unreachable!(),
            }
            #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
            drop(prepared);
            tokio::time::timeout(Duration::from_secs(5), peer.join())
                .await
                .map_err(|_| "actual Router preparation cleanup deadline")??;
            require(
                peer.native_settled(),
                "Router preparation retained phantom native ownership",
            )?;
            client.stop().await?;
        } else {
            if index == 4 {
                exercise_native_ledger(client, &router, &c, &rid, grant).await?;
            } else if index == 8 {
                let peer = client.peer.clone();
                let prepared = client.into_native_writer().await?;
                #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
                native::test_stop_while_original_state_is_held(prepared, &cs).await?;
                #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
                drop(prepared);
                tokio::time::timeout(Duration::from_secs(5), peer.join())
                    .await
                    .map_err(|_| "actual stopped consumer enrollment cleanup deadline")??;
            } else if index == 7 {
                let peer = client.peer.clone();
                let prepared = client.into_native_writer().await?;
                peer.close();
                #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
                require(
                    prepared.start_linux_consumer().is_err(),
                    "stopped actual enrollment admitted an ordinary helper launch",
                )?;
                #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
                drop(prepared);
                tokio::time::timeout(Duration::from_secs(5), peer.join())
                    .await
                    .map_err(
                        |_| "stopped consumer preparation blocked actual enrollment cleanup",
                    )??;
                require(
                    peer.native_settled(),
                    "stopped consumer retained phantom native ownership",
                )?;
            } else if index == 5 || index == 6 {
                let peer = client.peer.clone();
                let prepared = client.into_native_writer().await?;
                let mut prepared = Some(prepared);
                if index == 6 {
                    peer.close();
                } else {
                    drop(prepared.take());
                }
                // Exercise the real Enrollment.join path with no native task ever started.
                tokio::time::timeout(Duration::from_secs(5), peer.join())
                    .await
                    .map_err(|_| "abandoned native preparation blocked enrollment cleanup")??;
                if let Some(prepared) = prepared.take() {
                    require(
                        prepared.activate().await.is_err(),
                        "retained preparation activated after owner Stop",
                    )?;
                }
                require(
                    peer.native_writer
                        .lock()
                        .map_err(|_| "native fixture poisoned")?
                        .as_ref()
                        .is_some_and(|writer| writer.settled()),
                    "abandoned native preparation retained phantom debt",
                )?;
            } else {
                client.stop().await?;
            }
            router.stop().await?;
        }
        require(
            c.review_subnet_packet_session(&rid, &session.id, prefix, grant, true)
                .await
                .is_err(),
            "still-open consumed session re-enrolled",
        )?;
        require(
            matches!(
                cs.handle(
                    codec::APP,
                    Request::CloseSession {
                        session_id: session.id.clone()
                    }
                )
                .await,
                Response::Applied
            ),
            "ordinary session close failed",
        )?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let closed = rs
                    .state
                    .lock()
                    .await
                    .sessions
                    .iter()
                    .any(|row| row.id == session.id && row.status == SessionStatus::Closed);
                if closed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "original remote session close not observed")?;
    }
    // Retain an ordinary endpoint caller intent before its Open dispatch. Stop
    // must durably retire this real operation even while a subnet packet is held.
    let endpoint = super::super::endpoint_registration();
    require(
        matches!(
            cs.handle(
                &endpoint.id,
                Request::RegisterApp(AppRegistration {
                    display_name: endpoint.display_name,
                    protocols: endpoint.protocols,
                })
            )
            .await,
            Response::App(_)
        ),
        "endpoint registration",
    )?;
    let endpoint_owner = cs.mesh.caller_owner()?.ok_or("endpoint owner")?;
    let prior = endpoint_owner.caller_journal(&cs, false).await?;
    let account = crate::service::decode_public_key(&cs.state.lock().await.local_public_key)?;
    let mut journal = prior.clone().unwrap_or_else(|| {
        store::Journal::new(account, crate::service::decode_public_key(&cid).unwrap())
    });
    journal.allocate(
        crate::service::decode_public_key(&rid)?,
        cs.persistent_forward_instance.clone(),
        endpoint_owner.caller_book(&cs).await?.revision(),
        1280,
    )?;
    endpoint_owner
        .save_caller(&cs, prior.as_ref(), &journal)
        .await?;
    c.select_subnet_grants(&rid, &[grant], c.subnet_status().await?.checkpoint_revision)
        .await?;
    let operation = SessionOperationId {
        namespace,
        sequence: 66,
    };
    let session = open_session(
        pair,
        (&c, &r),
        (&cs, &rs),
        (&cid, &rid),
        prefix,
        grant,
        operation,
    )
    .await?;
    let client = c
        .start_subnet_packet_session(
            c.review_subnet_packet_session(&rid, &session.id, prefix, grant, true)
                .await?,
        )
        .await?;
    let address = client.peer.reviewed.terms.consumer_address;
    let outgoing = packet(address, "192.168.40.7".parse().unwrap());
    require(
        client.send_packet(outgoing.clone()).await.is_err(),
        "one-sided enrollment admitted packets",
    )?;
    let router = r
        .start_subnet_packet_session(
            r.review_subnet_packet_session(&cid, &session.id, prefix, grant, false)
                .await?,
        )
        .await?;
    wait_ready(&client, &router).await?;
    require(
        client.status()?.transit == DeviceSubnetTransit::Unsupported,
        "packet negotiation claimed native routing",
    )?;
    require(
        client
            .send_packet(packet(address, "192.168.41.7".parse().unwrap()))
            .await
            .is_err(),
        "neighbor subnet admitted",
    )?;
    client.send_packet(outgoing.clone()).await?;
    let received = receive(&router).await?;
    require(
        received.bytes() == outgoing,
        "actual forward payload differs",
    )?;
    drop(received);
    let reply = packet("192.168.40.7".parse().unwrap(), address);
    router.send_packet(reply.clone()).await?;
    let retained = receive(&client).await?;
    require(retained.bytes() == reply, "actual inverse payload differs")?;
    // Reserve every existing connection queue slot without committing any bytes.
    // This is the real network admission boundary, not a fake sender or flag.
    let network = cs.network.as_ref().ok_or("network")?;
    let key = crate::service::decode_public_key(&rid)?;
    let generation = client.peer.reviewed.binding.generation;
    let mut reservations = Vec::new();
    let byte: Arc<[u8]> = Arc::from([0u8]);
    for _ in 0..256 {
        reservations.push(
            tokio::time::timeout(
                Duration::from_secs(5),
                network.reserve_shared(key, generation, byte.clone()),
            )
            .await
            .map_err(|_| "Could not hold actual idle connection queue")??,
        );
    }
    client.send_packet(outgoing).await?;
    let revision = c.subnet_status().await?.checkpoint_revision;
    let revoke = c.revoke_subnet_grant(&rid, grant, revision);
    tokio::pin!(revoke);
    require(
        tokio::time::timeout(Duration::from_millis(20), &mut revoke)
            .await
            .is_err(),
        "public revoke claimed completion before actual packet drain",
    )?;
    require(
        client
            .send_packet(packet(address, "192.168.40.8".parse().unwrap()))
            .await
            .is_err(),
        "revoked grant admitted another packet",
    )?;
    require(
        tokio::time::timeout(Duration::from_millis(20), client.stop())
            .await
            .is_err(),
        "Stop claimed drain while actual packet retained",
    )?;
    let ordinary_stop = c.stop();
    tokio::pin!(ordinary_stop);
    // Poll the actual public Stop until the endpoint journal's durable retirement
    // is acknowledged. The same future must still be pending on retained subnet
    // work; this catches serial endpoint-after-subnet cleanup.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                result = &mut ordinary_stop => return Err(format!("Stop completed before held packet: {result:?}")),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
            if endpoint_owner.caller_journal(&cs, false).await?.is_some_and(|journal| journal.records().next().is_none()) {
                return Ok::<_, String>(());
            }
        }
    }).await.map_err(|_| "endpoint operation cleanup blocked behind subnet packet")??;
    drop(retained);
    tokio::time::timeout(Duration::from_secs(5), &mut ordinary_stop)
        .await
        .map_err(|_| "ordinary Stop did not drain")??;
    tokio::time::timeout(Duration::from_secs(5), &mut revoke)
        .await
        .map_err(|_| "public revoke waited on uncommitted network queue")??;
    tokio::time::timeout(Duration::from_secs(5), client.stop())
        .await
        .map_err(|_| "Stop waited on uncommitted network queue")??;
    require(
        reservations.len() == 256,
        "held network queue released early",
    )?;
    drop(reservations);
    require(
        router.receive_packet().await?.is_none(),
        "queued packet survived revoked sender join",
    )?;
    require(
        client.receive_packet().await.is_err(),
        "closed original lease reopened",
    )?;
    require(
        c.review_subnet_packet_session(&rid, &session.id, prefix, grant, true)
            .await
            .is_err(),
        "consumed session re-enrolled after revocation",
    )?;
    let router_generation = router
        .peer
        .reviewed
        .binding
        .generation
        .ok_or("router generation")?;
    require(
        rs.network
            .as_ref()
            .ok_or("router network")?
            .disconnect_generation(crate::service::decode_public_key(&cid)?, router_generation),
        "original owned router generation was not closed",
    )?;
    require(
        router
            .send_packet(packet("192.168.40.7".parse().unwrap(), address))
            .await
            .is_err(),
        "old router lease survived its actual transport generation close",
    )?;
    tokio::time::timeout(Duration::from_secs(5), router.stop())
        .await
        .map_err(|_| "router Stop")??;
    for service in [&cs, &rs] {
        let slot = service.mesh.inner.lock().map_err(|_| "slot")?;
        require(
            slot.platform.is_none(),
            "packet test created native platform writer",
        )?;
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        require(slot.native.is_none(), "packet test created native helper")?;
    }
    Ok(())
}
#[tokio::test]
#[ignore = "owned linked Providers and distinct packet Datagram session; sole selected runtime only"]
async fn actual_subnet_packets_require_bilateral_enrollment_and_revocation_drains_original_counts()
{
    let mut pair = OwnedMeshPair::new().expect("owned fixture");
    let root = pair.pair().root().to_path_buf();
    let exercise = {
        let future = exercise(&mut pair);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => {
                    std::task::Poll::Ready(Err("packet fixture panicked; owners retained".into()))
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(240), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        let first = pair.controller(0);
        let second = pair.controller(1);
        let (first, second) = tokio::join!(
            async {
                match first {
                    Ok(owner) => owner.stop().await,
                    Err(error) => Err(error),
                }
            },
            async {
                match second {
                    Ok(owner) => owner.stop().await,
                    Err(error) => Err(error),
                }
            },
        );
        let fixture = pair.cleanup().await;
        let errors: Vec<_> = [first, second, fixture]
            .into_iter()
            .filter_map(Result::err)
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    })
    .await;
    let remaining = pair.owned_remaining();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),"remaining":remaining,"native_routes":false,"physical_lan":false,"transit_supported":false});
    let saved = std::fs::write(
        root.join("subnet-packet-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && saved.is_ok(),
        "owned subnet fixture {}: {receipt}",
        root.display()
    );
}
