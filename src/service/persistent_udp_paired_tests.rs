//! Real encrypted owned-pair UDP forwarding; not a physical-LAN measurement.
//! Nested under the existing TCP fixture only to reuse its retained controls.
use super::*;
use centeral_sdk::protocol::{
    Event, SessionRecord, SessionStatus, SessionTransport, UdpRemoteSocketJoin,
};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use tokio::net::UdpSocket;

const UDP_APP: &str = "owned.forward.udp";
const UDP_TUNNEL: &str = "owned-udp-echo";

fn payload(tag: u8, length: usize) -> Vec<u8> {
    (0..length)
        .map(|offset| tag.wrapping_add((offset % 251) as u8))
        .collect()
}

async fn receive_exact(socket: &UdpSocket, expected: &[u8]) -> Result<String, String> {
    let mut bytes = vec![0u8; expected.len() + 1];
    let length = socket
        .recv(&mut bytes)
        .await
        .map_err(|error| error.to_string())?;
    if &bytes[..length] != expected {
        return Err(
            "UDP local client received another client's data or a truncated datagram".into(),
        );
    }
    Ok(hex::encode(Sha256::digest(&bytes[..length])))
}

async fn round(
    destination: &UdpSocket,
    clients: &[UdpSocket; 2],
    tag: u8,
) -> Result<([SocketAddr; 2], [String; 2]), String> {
    let requests = [payload(tag, 257), payload(tag.wrapping_add(71), 1031)];
    let lengths = tokio::try_join!(clients[0].send(&requests[0]), clients[1].send(&requests[1]))
        .map_err(|error| error.to_string())?;
    if lengths != (requests[0].len(), requests[1].len()) {
        return Err("source datagram was not sent whole".into());
    }
    let echo = async {
        let mut addresses = [None, None];
        let mut buffer = vec![0u8; 1032];
        for _ in 0..2 {
            let (length, address) = destination
                .recv_from(&mut buffer)
                .await
                .map_err(|error| error.to_string())?;
            if !address.ip().is_loopback() {
                return Err("owned UDP destination received a non-loopback sender".into());
            }
            let index = requests
                .iter()
                .position(|request| request.as_slice() == &buffer[..length])
                .ok_or("destination received wrong or truncated UDP bytes")?;
            if addresses[index].replace(address).is_some() {
                return Err(
                    "destination received a duplicate instead of the other client's datagram"
                        .into(),
                );
            }
        }
        let addresses = [
            addresses[0].ok_or("first remote association missing")?,
            addresses[1].ok_or("second remote association missing")?,
        ];
        if addresses[0] == addresses[1] {
            return Err("two local clients shared one remote UDP association".into());
        }
        // Reverse response order so FIFO delivery cannot masquerade as routing.
        for index in [1usize, 0] {
            let length = destination
                .send_to(&requests[index], addresses[index])
                .await
                .map_err(|error| error.to_string())?;
            if length != requests[index].len() {
                return Err("echo datagram was not sent whole".into());
            }
        }
        Ok::<_, String>(addresses)
    };
    // All three futures belong to this bounded scope; no echo task is detached.
    let (first, second, echoed) = tokio::join!(
        receive_exact(&clients[0], &requests[0]),
        receive_exact(&clients[1], &requests[1]),
        echo
    );
    Ok((echoed?, [first?, second?]))
}

async fn observe_sessions(
    client: &Client,
    target: &Target,
    after: &mut u64,
    sessions: &mut BTreeMap<String, SessionRecord>,
) -> Result<(), String> {
    for record in client
        .wait_events(*after, 128, Duration::from_millis(100))
        .await
        .map_err(|error| error.to_string())?
    {
        *after = (*after).max(record.sequence);
        if let Event::SessionRequested(session) | Event::SessionChanged(session) = record.event
            && session.owner_app == UDP_APP
            && session.protocol == "centeral.tunnel.udp"
            && session.metadata.get("tunnel_id").map(String::as_str) == Some(UDP_TUNNEL)
        {
            if session.target != *target || session.transport != SessionTransport::Datagram {
                return Err("UDP session changed its exact target or transport".into());
            }
            sessions.insert(session.id.clone(), session);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned encrypted-loopback UDP forwarding; root schedules resource admission"]
async fn sdk_persistent_udp_two_clients_acl_revoke_and_stop() {
    let mut fixture = OwnedGoodputPair::new().expect("create retained owned fixture");
    eprintln!("owned UDP forwarding fixture: {}", fixture.root().display());
    let mut errors: Vec<String> = bounded_stage(Duration::from_secs(90), "setup", fixture.setup())
        .await
        .into_iter()
        .collect();
    let mut cleanup_errors = Vec::new();
    let mut source = None;
    let mut operation = None;
    let mut evidence = serde_json::json!({});
    let mut closed_receipt = None;
    let mut udp_runtime_cleanup = Vec::new();
    if errors.is_empty() {
        let exercise = bounded_stage(Duration::from_secs(120), "UDP forwarding", async {
            let source_client = fixture.client(0, UDP_APP).await?;
            let remote_client = fixture.client(1, UDP_APP).await?;
            for client in [&source_client, &remote_client] {
                client.register_app("Owned UDP forwarding test", vec!["centeral.tunnel.udp".into()]).await.map_err(|error| error.to_string())?;
            }
            source = Some(source_client);
            let source_client = source.as_ref().ok_or("source client missing")?;
            let destination = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|error| error.to_string())?;
            remote_client.register_tunnel(UDP_TUNNEL, "Owned UDP echo", TunnelTransport::Udp, "127.0.0.1",
                destination.local_addr().map_err(|error| error.to_string())?.port()).await.map_err(|error| error.to_string())?;
            let local = fixture.side(0)?;
            let remote = fixture.side(1)?;
            let allowed = Target::Account { public_key: local.account_id.clone() };
            remote_client.set_tunnel_access(UDP_TUNNEL, allowed.clone(), true).await.map_err(|error| error.to_string())?;
            let target = Target::account_device(remote.account_id, remote.device_id);
            let id = SessionOperationId { namespace: hex::encode(rand::random::<[u8; 16]>()), sequence: 1 };
            save_intent(&fixture.root().join("udp-operation-intent.json"), &serde_json::json!({
                "operation_id":id,"expected_account":local.account_id,"target":target,"tunnel_id":UDP_TUNNEL,"local_port":0,"transport":"udp"
            }))?;
            operation = Some(id.clone());
            let opened = source_client.open_persistent_forward_operation(id.clone(), &local.account_id, target.clone(), UDP_TUNNEL, 0, TunnelTransport::Udp)
                .await.map_err(|error| error.to_string())?;
            if opened.transport != TunnelTransport::Udp || !opened.operation.provider_current
                || opened.operation.phase != PersistentForwardOperationPhase::Open || opened.operation.close.is_some() || opened.udp_close.is_some() {
                return Err("UDP listener did not return an original open transport-specific receipt".into());
            }
            let forward = opened.operation.forward.ok_or("open UDP listener missing")?;
            if forward.target != target || forward.host != "127.0.0.1" || forward.port == 0 { return Err("UDP listener binding or exact target changed".into()); }
            let clients = [UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|error| error.to_string())?,
                UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|error| error.to_string())?];
            for client in &clients { client.connect((Ipv4Addr::LOCALHOST, forward.port)).await.map_err(|error| error.to_string())?; }
            if clients[0].local_addr().map_err(|error| error.to_string())? == clients[1].local_addr().map_err(|error| error.to_string())? {
                return Err("local UDP client endpoints are not distinct".into());
            }
            let first = round(&destination, &clients, 9).await?;
            let second = round(&destination, &clients, 183).await?;
            if first.0 != second.0 { return Err("active UDP clients changed their remote association".into()); }
            evidence["rounds"] = serde_json::json!([
                {"remote_sources":first.0,"received_sha256":first.1},
                {"remote_sources":second.0,"received_sha256":second.1}
            ]);
            let mut cursor = 0;
            let mut sessions = BTreeMap::new();
            loop {
                observe_sessions(source_client, &target, &mut cursor, &mut sessions).await?;
                if sessions.len() == 2 && sessions.values().all(|session| session.status == SessionStatus::Open) { break; }
                fixture.check_drivers()?;
            }
            let admitted_ids: Vec<_> = sessions.keys().cloned().collect();
            remote_client.set_tunnel_access(UDP_TUNNEL, allowed, false).await.map_err(|error| error.to_string())?;
            loop {
                observe_sessions(source_client, &target, &mut cursor, &mut sessions).await?;
                if admitted_ids.iter().all(|id| sessions.get(id).is_some_and(|session| session.status == SessionStatus::Closed)) { break; }
                fixture.check_drivers()?;
            }
            evidence["revoked_original_sessions"] = serde_json::json!(admitted_ids);
            let denied = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|error| error.to_string())?;
            denied.connect((Ipv4Addr::LOCALHOST, forward.port)).await.map_err(|error| error.to_string())?;
            let probe = payload(37, 113);
            if denied.send(&probe).await.map_err(|error| error.to_string())? != probe.len() { return Err("denied probe send was partial".into()); }
            let rejected_id = loop {
                observe_sessions(source_client, &target, &mut cursor, &mut sessions).await?;
                if let Some(session) = sessions.values().find(|session| !admitted_ids.contains(&session.id) && session.status == SessionStatus::Rejected) {
                    break session.id.clone();
                }
                fixture.check_drivers()?;
            };
            match destination.try_recv_from(&mut [0u8; 114]) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {},
                Ok(_) => return Err("revoked tunnel delivered a datagram to the destination".into()),
                Err(error) => return Err(format!("destination observation failed: {error}")),
            }
            evidence["rejected_new_session"] = serde_json::json!(rejected_id);
            evidence["no_destination_datagram_queued_after_rejection"] = serde_json::json!(true);
            evidence["listener_port"] = serde_json::json!(forward.port);
            Ok::<(), String>(())
        }).await;
        if let Some(error) = exercise {
            errors.push(error);
        }
    }
    // Original same-ID Stop is required even if Open's receipt was uncertain.
    // Keep peer consumers/SDK endpoints alive until owned local cleanup settles.
    if let (Some(source), Some(id)) = (source.as_ref(), operation.as_ref()) {
        let close = bounded_stage(Duration::from_secs(30), "UDP operation Stop", async {
            loop {
                let record = source
                    .close_persistent_forward_operation(
                        id.clone(),
                        &fixture.side(0)?.account_id,
                        TunnelTransport::Udp,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let complete = record.operation.phase == PersistentForwardOperationPhase::Closed
                    && record.operation.close.is_none()
                    && record.udp_close.as_ref().is_some_and(|close| {
                        close.is_locally_closed()
                            && close.remote_socket_join == UdpRemoteSocketJoin::NotObserved
                    });
                let never_admitted = matches!(
                    record.operation.phase,
                    PersistentForwardOperationPhase::Cancelled
                        | PersistentForwardOperationPhase::Failed
                ) && record.operation.forward.is_none()
                    && record.operation.close.is_none()
                    && record.udp_close.is_none();
                closed_receipt = Some(record);
                if complete || never_admitted {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if errors.is_empty() {
                let close = closed_receipt
                    .as_ref()
                    .and_then(|record| record.udp_close.as_ref())
                    .ok_or("UDP terminal outcome missing")?;
                if close.rejected_admissions != 1 {
                    return Err(
                        "Stop did not preserve exactly one positively rejected admission".into(),
                    );
                }
                let port = evidence["listener_port"]
                    .as_u64()
                    .and_then(|port| u16::try_from(port).ok())
                    .ok_or("listener port evidence missing")?;
                let rebound =
                    UdpSocket::bind((Ipv4Addr::LOCALHOST, port))
                        .await
                        .map_err(|error| {
                            format!("original UDP listener still owns its port: {error}")
                        })?;
                drop(rebound);
                evidence["original_port_rebound_after_joined_stop"] = serde_json::json!(true);
            }
            Ok::<(), String>(())
        })
        .await;
        if let Some(error) = close {
            cleanup_errors.push(error);
        }
    }
    let cleanup = bounded_stage(
        Duration::from_secs(45),
        "owned UDP and pair cleanup",
        async {
            // Extend this particular fixture's cleanup before its existing TCP/network
            // teardown. Known unresolved local UDP work is not erased by dropping it.
            for service in &fixture.services {
                service.persistent_udp.stop_all();
            }
            for (side, service) in fixture.services.iter().enumerate() {
                let outcomes = service.persistent_udp.join_all().await;
                udp_runtime_cleanup.push(serde_json::json!({"side":side,"outcomes":outcomes}));
                service
                    .settle_persistent_udp_forward_operations(&outcomes)
                    .await?;
                if outcomes.iter().any(|outcome| !outcome.is_locally_closed()) {
                    return Err(
                        "UDP listener cleanup remains pending; original owners retained".into(),
                    );
                }
                service.persistent_udp.release_after_shutdown()?;
            }
            fixture.cleanup().await
        },
    )
    .await;
    if let Some(error) = cleanup {
        cleanup_errors.push(error);
    }
    let remaining = fixture.owned_remaining();
    let output = fixture.root().join("udp-forwarding-result.json");
    save_intent(&output, &serde_json::json!({
        "status": if !cleanup_errors.is_empty() || !remaining.is_empty() {"FAILED_UNJOINED"} else if errors.is_empty() {"PASSED"} else {"FAILED_WITH_JOINED_FIXTURE"},
        "scope":"real owned encrypted loopback Providers; generic SDK UDP listener; two local sources; tunnel ACL revoke; positive rejection; original Stop",
        "evidence": evidence,"closed_receipt":closed_receipt,"udp_runtime_cleanup":udp_runtime_cleanup,"errors":errors,"cleanup_errors":cleanup_errors,"owned_remaining":remaining,
        "physical_lan_test":false,"throughput_or_latency_acceptance":false,"remote_socket_join_observed":false,
        "failure_containment":"Later test-runtime/process teardown is not normal worker join evidence"
    })).expect("durably retain UDP result");
    eprintln!("owned UDP forwarding receipt: {}", output.display());
    assert!(
        errors.is_empty() && cleanup_errors.is_empty() && remaining.is_empty(),
        "owned UDP forwarding incomplete; see {}",
        output.display()
    );
}
