//! PRIVATE opt-in Provider integration; include as a child of tcp_v2_bridge.
//! Uses real signed Hello and encrypted owned loopback peers, never injected
//! capabilities or directly dispatched peer frames. No performance claim.
use super::*;
use centeral_sdk::protocol::{AppRegistration, PersistentForwardState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const APP: &str = "owned.persistent.tcp.integration";
const TUNNEL: &str = "owned-persistent-raw";
const PAYLOAD_BYTES: usize = 8193;

async fn start_swarm(
    bootstrap: Vec<String>,
    seed: [u8; 32],
    account: [u8; 32],
) -> Result<(Arc<crate::net::Swarm>, u16), String> {
    let mut config = peeroxide::SwarmConfig::default();
    config.key_pair = Some(peeroxide::KeyPair::from_seed(seed));
    config.dht.dht.bootstrap = bootstrap;
    config.dht.dht.nodes.clear();
    config.dht.dht.host = "127.0.0.1".into();
    config.dht.dht.port = 0;
    config.dht.dht.filter_node = None;
    config.dht.dht.ephemeral = Some(false);
    config.dht.dht.firewalled = false;
    config.dht.network_watch_interval = None;
    config.local_connection = false;
    crate::net::start_owned_loopback_for_test(config, account).await
}

fn challenge(tag: u8) -> Vec<u8> {
    let mut bytes: Vec<_> = (0..PAYLOAD_BYTES)
        .map(|index| tag.wrapping_add(index as u8))
        .collect();
    bytes[0] = tag;
    bytes
}
fn reply(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().rev().map(|byte| byte ^ 0x5a).collect()
}
async fn write(socket: &mut TcpStream, bytes: &[u8]) -> Result<(), String> {
    socket
        .write_all(bytes)
        .await
        .map_err(|error| error.to_string())
}
async fn receive(socket: &mut TcpStream, expected: &[u8]) -> Result<(), String> {
    let mut actual = vec![0; expected.len()];
    socket
        .read_exact(&mut actual)
        .await
        .map_err(|error| error.to_string())?;
    if actual != expected {
        return Err("owned TCP payload differs".into());
    }
    Ok(())
}
async fn half_close(socket: &mut TcpStream) -> Result<(), String> {
    socket.shutdown().await.map_err(|error| error.to_string())
}
async fn eof(socket: &mut TcpStream) -> Result<(), String> {
    let count = socket
        .read(&mut [0; 1])
        .await
        .map_err(|error| error.to_string())?;
    if count != 0 {
        return Err("expected owned TCP socket EOF".into());
    }
    Ok(())
}
async fn connect(port: u16) -> Result<TcpStream, String> {
    TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| error.to_string())
}
async fn accept(listener: &TcpListener) -> Result<TcpStream, String> {
    listener
        .accept()
        .await
        .map(|entry| entry.0)
        .map_err(|error| error.to_string())
}
async fn open(source: &CenteralService, target: Target) -> Result<PersistentForwardRecord, String> {
    match source
        .handle(
            APP,
            Request::OpenPersistentTcpForward {
                target,
                tunnel_id: TUNNEL.into(),
                local_port: 0,
            },
        )
        .await
    {
        Response::PersistentForward(record) => Ok(record),
        _ => Err("public persistent-forward open failed".into()),
    }
}
async fn snapshot(source: &CenteralService, id: &str) -> Result<PersistentForwardRecord, String> {
    match source.handle(APP, Request::ListPersistentTcpForwards).await {
        Response::PersistentForwards(records) => records
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| "owned persistent listener missing".into()),
        _ => Err("public persistent-forward list failed".into()),
    }
}
async fn close(source: &CenteralService, id: &str) -> Result<(), String> {
    let outcome = match source
        .handle(
            APP,
            Request::ClosePersistentTcpForward {
                forward_id: id.into(),
            },
        )
        .await
    {
        Response::PersistentForwardClosed(outcome) => outcome,
        _ => return Err("public persistent-forward close failed".into()),
    };
    if outcome.forward_id != id
        || !outcome.local_closed
        || !outcome.remote_confirmed
        || !outcome.pending_connections.is_empty()
        || outcome.untracked_cleanup_connections != 0
    {
        return Err(format!(
            "owned listener close retained exact cleanup debt: {outcome:?}"
        ));
    }
    match source.handle(APP, Request::ListPersistentTcpForwards).await {
        Response::PersistentForwards(records) if records.iter().all(|record| record.id != id) => {
            Ok(())
        }
        _ => Err("closed listener remained in public listing".into()),
    }
}

// Failure-only observations of this fixture's owners, before cleanup. Each
// value is a point-in-time observation, not one atomic service/transport snapshot.
// Never include payloads, endpoint credentials, account seeds or whole state.
fn failure_observations(services: &[CenteralService]) -> serde_json::Value {
    let observations: Vec<_> = services.iter().enumerate().map(|(side, service)| {
        let owners: Vec<_> = service.tcp_v2.owners().into_iter()
            .filter(|owner| owner.stored.session.owner_app == APP).collect();
        let records: Vec<_> = owners.iter().take(8).map(|owner| {
            let authorization = match service.state.try_lock() {
                Ok(state) => serde_json::json!({
                    "state_available": true,
                    "app_registered": state.apps.iter().any(|app| app.id == APP),
                    "principal_trusted": principal_still_trusted(&state, &owner.stored),
                    "target_or_endpoint_allowed": if owner.stored.initiated_here {
                        CenteralService::validate_target(&state, &owner.stored.session.target).is_ok()
                    } else {
                        endpoint_still_allowed(&state, &owner.stored, owner.endpoint.as_ref())
                    },
                }),
                Err(_) => serde_json::json!({"state_available": false}),
            };
            serde_json::json!({
                "session_id": owner.stored.session.id,
                "initiated_here": owner.stored.initiated_here,
                "original_transport_generation": owner.binding.generation,
                "current_transport_generation": service.network.as_ref()
                    .and_then(|network| network.connection_generation(&owner.binding.peer)),
                "ready": owner.ready.borrow().clone(),
                "stopped": *owner.stop.borrow(),
                "local": owner.local.borrow().clone(),
                "remote": owner.remote.borrow().clone(),
                "local_persisted": owner.local_persisted.load(Ordering::Acquire),
                "incoming_capacity": owner.incoming.capacity(),
                "authorization": authorization,
            })
        }).collect();
        serde_json::json!({"side": side, "owner_count": owners.len(),
            "owners_truncated": owners.len() > 8, "owners": records})
    }).collect();
    serde_json::json!({"scope": "owned fixture observations only; not atomic", "services": observations})
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit owned encrypted-loopback integration; requires complete advertised TCP-v2 bridge"]
async fn provider_persistent_tcp_parallel_halfclose_reuse_close_and_revoke() {
    let temporary = tempfile::tempdir().unwrap();
    let mut swarms = Vec::new();
    let mut services = Vec::new();
    let mut stops = Vec::new();
    let mut drivers = tokio::task::JoinSet::new();
    let phase = std::cell::Cell::new("fixture_start");
    let result = tokio::time::timeout(Duration::from_secs(90), async {
        let seeds = [[231; 32], [232; 32]];
        let accounts = seeds.map(|seed| peeroxide::KeyPair::from_seed(seed).public_key);
        let (bootstrap, bootstrap_port) = start_swarm(Vec::new(), [230; 32],
            peeroxide::KeyPair::from_seed([230; 32]).public_key).await?;
        swarms.push(bootstrap);
        let bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
        let (source, source_port) = start_swarm(bootstrap.clone(), [233; 32], accounts[0]).await?;
        swarms.push(source);
        let (destination, destination_port) = start_swarm(bootstrap, [234; 32], accounts[1]).await?;
        swarms.push(destination);
        let peers = [swarms[1].local_public_key(), swarms[2].local_public_key()];
        phase.set("owned_service_setup");
        for index in 0..2 {
            let service = CenteralService::open(temporary.path().join(index.to_string()))?
                .with_network(swarms[index + 1].clone()).with_pairing_seed(Some(seeds[index]));
            services.push(service); // Retain every backend before fallible awaits.
            let service = &services[index];
            service.set_local_public_key(hex::encode(accounts[index])).await?;
            service.set_current_device_identity(hex::encode(peers[index])).await?;
            {
                // Isolated saved approval; peer proof still arrives through signed Hello.
                let mut state = service.state.lock().await;
                upsert_person(&mut state.people, &hex::encode(accounts[1 - index]), ConnectionStatus::Connected);
                service.persist(&state)?;
            }
            if !matches!(service.handle(APP, Request::RegisterApp(AppRegistration {
                display_name: "Owned persistent TCP integration".into(), protocols: vec![PROTOCOL.into()],
            })).await, Response::App(_)) { return Err("fixture application registration failed".into()); }
        }
        let raw = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.map_err(|error| error.to_string())?;
        let raw_address = raw.local_addr().map_err(|error| error.to_string())?;
        if !matches!(services[1].handle(APP, Request::RegisterTunnel(TunnelRegistration {
            id: TUNNEL.into(), display_name: "Owned raw TCP endpoint".into(), transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(), port: raw_address.port(), control_capability: None,
        })).await, Response::Tunnel(_)) { return Err("fixture raw tunnel registration failed".into()); }
        let grant = Target::Account { public_key: hex::encode(accounts[0]) };
        if services[1].handle(APP, Request::SetTunnelAccess {
            tunnel_id: TUNNEL.into(), target: grant.clone(), allowed: true,
        }).await != Response::Applied { return Err("fixture account grant failed".into()); }
        // This case qualifies TCP lifetime on an established transport, not
        // discovery's duplicate-arbitration transition. Establish the ordinary
        // preferred-direction connection before restoring both account queries.
        // A fixed delay or a first-Hello check cannot establish that boundary.
        phase.set("preferred_owned_transport");
        if peers[0] > peers[1] {
            swarms[1].connect_peer_at(peers[1], &[format!("127.0.0.1:{destination_port}")]).await?;
        } else {
            swarms[2].connect_peer_at(peers[0], &[format!("127.0.0.1:{source_port}")]).await?;
        }
        let initial_generations = loop {
            if let (Some(source_generation), Some(destination_generation)) = (
                swarms[1].connection_generation(&peers[1]),
                swarms[2].connection_generation(&peers[0]),
            ) {
                break [source_generation, destination_generation];
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        for service in &services {
            let (stop, stopped) = tokio::sync::oneshot::channel();
            stops.push(stop);
            let service = service.clone();
            drivers.spawn(async move { service.run_peer_events_until(async { let _ = stopped.await; }).await; });
        }
        phase.set("signed_hello_and_current_capability");
        loop {
            let mut all_ready = true;
            for index in 0..2 {
                let peer = peers[1 - index];
                let mapped = services[index].peer_accounts.read().unwrap().get(&peer).cloned();
                let observed = services[index].tcp_v2.capabilities.observed(&peer);
                let ready = mapped.as_deref() == Some(hex::encode(accounts[1 - index]).as_str())
                    && observed.is_some_and(|(generation, supported)| supported
                        && swarms[index + 1].is_current_generation(&peer, generation));
                if mapped.is_some() && observed.is_some_and(|(_, supported)| !supported) {
                    return Err("TCP-v2 advertisement disabled: integrate the complete bridge before running this test".into());
                }
                all_ready &= ready;
            }
            if all_ready {
                if !(0..2).all(|index| swarms[index + 1].is_current_generation(
                    &peers[1 - index], initial_generations[index],
                )) {
                    return Err("preferred fixture transport changed during signed Hello".into());
                }
                break;
            }
            if drivers.try_join_next().is_some() { return Err("owned peer event driver ended during Hello".into()); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let source = &services[0];
        let destination = &services[1];
        let target = Target::account_device(hex::encode(accounts[1]), hex::encode(peers[1]));
        {
            let state = destination.state.lock().await;
            let tunnel = state.tunnels.iter().find(|entry| entry.id == TUNNEL && entry.owner_app == APP)
                .ok_or("registered tunnel absent")?;
            if tunnel.endpoint_protocol != TunnelEndpointProtocol::Raw || tunnel.allowed != [grant.clone()] {
                return Err("fixture tunnel lost its exact account grant or Raw endpoint".into());
            }
        }
        phase.set("two_simultaneous_public_forward_clients");
        let forward = open(source, target.clone()).await?;
        if forward.target != target || forward.host != "127.0.0.1" { return Err("forward target or local bind differs".into()); }
        let (one, two) = tokio::join!(connect(forward.port), connect(forward.port));
        let (mut one, mut two) = (one?, two?);
        let sample_tuples = [&one, &two].map(|socket| Ok::<_, String>((
            socket.peer_addr().map_err(|error| error.to_string())?.to_string(),
            socket.local_addr().map_err(|error| error.to_string())?.to_string(),
        )));
        let sample_tuples = sample_tuples.into_iter().collect::<Result<Vec<_>, _>>()?;
        let first_payload = challenge(17); let second_payload = challenge(93);
        write(&mut one, &first_payload).await?;
        write(&mut two, &second_payload).await?;
        let mut host_a = accept(&raw).await?;
        let mut host_b = accept(&raw).await?;
        // Accept scheduling is arbitrary; identify each socket by its own payload.
        let mut a = vec![0; PAYLOAD_BYTES]; let mut b = vec![0; PAYLOAD_BYTES];
        host_a.read_exact(&mut a).await.map_err(|error| {
            eprintln!("persistent TCP initial host_a read failed: {error}; owners={}", failure_observations(&services));
            format!("initial host_a challenge read: {error}")
        })?;
        host_b.read_exact(&mut b).await.map_err(|error| {
            eprintln!("persistent TCP initial host_b read failed: {error}; owners={}", failure_observations(&services));
            format!("initial host_b challenge read: {error}")
        })?;
        let (mut host_one, mut host_two) = if a == first_payload && b == second_payload { (host_a, host_b) }
            else if b == first_payload && a == second_payload { (host_b, host_a) }
            else { return Err("simultaneous streams mixed or lost their independent payloads".into()); };
        let current = snapshot(source, &forward.id).await?;
        if current.active_connections != 2 || current.accepted_connections != 2 {
            return Err("listener did not retain two simultaneous child connections".into());
        }
        let original_children: Vec<_> = source.tcp_v2.owners().into_iter()
            .filter(|owner| owner.stored.session.owner_app == APP)
            .map(|owner| (owner.stored.session.id.clone(), owner.stored.forward_id.clone(), owner.binding))
            .collect();
        if original_children.len() != 2 { return Err("original persistent children were not retained".into()); }
        phase.set("halfclose_first_while_second_stream_progresses");
        half_close(&mut one).await?;
        eof(&mut host_one).await?;
        for service in &services {
            let owners: Vec<_> = service.tcp_v2.owners().into_iter()
                .filter(|owner| owner.stored.session.owner_app == APP).collect();
            if owners.len() != 2 || owners.iter().any(|owner|
                owner.window.load(Ordering::Acquire) != super::super::controlled_io::MAX_TCP_WINDOW
                    || !owner.has_window_reservation()) {
                return Err("actual signed-Hello peers did not negotiate bounded TCP windows".into());
            }
        }
        // The first reply is deliberately withheld until the second completes.
        let second_reply = reply(&second_payload);
        write(&mut host_two, &second_reply).await?;
        receive(&mut two, &second_reply).await?;
        half_close(&mut two).await?; half_close(&mut host_two).await?;
        eof(&mut two).await?; eof(&mut host_two).await?;
        let first_reply = reply(&first_payload);
        write(&mut host_one, &first_reply).await?;
        receive(&mut one, &first_reply).await?;
        half_close(&mut host_one).await?; eof(&mut one).await?;
        drop((one, two, host_one, host_two));
        loop {
            let current = snapshot(source, &forward.id).await?;
            if current.active_connections == 0 && current.pending_cleanup_connections == 0 {
                if current.state != PersistentForwardState::Listening || current.accepted_connections != 2
                    || current.untracked_cleanup_connections != 0 { return Err("settled listener changed identity/state".into()); }
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        phase.set("joined_child_observations_before_close");
        // Test-only original-registry observation. Public collection uses the
        // ordinary operation Close sidecar, covered by package-policy tests.
        if source.tcp_v2.listeners.observations("another.app", &forward.id,
            &hex::encode(accounts[0]), &source.persistent_forward_instance).is_some()
        { return Err("another app read original forward observations".into()); }
        let observed = source.tcp_v2.listeners.observations(APP, &forward.id,
            &hex::encode(accounts[0]), &source.persistent_forward_instance)
            .ok_or("owned joined-child observations unavailable")?;
        if observed.forward_id != forward.id || observed.account_public_key != hex::encode(accounts[0])
            || observed.provider_instance != source.persistent_forward_instance
            || observed.children.len() != 2 || observed.evicted_observations != 0
            || observed.missing_child_observations != 0
        { return Err("joined-child observation envelope changed".into()); }
        for tuple in &sample_tuples {
            let rows: Vec<_> = observed.children.iter().filter(|row|
                row.socket_local.as_deref() == Some(tuple.0.as_str()) && row.socket_remote == tuple.1
            ).collect();
            if rows.len() != 1 { return Err("sample socket did not identify exactly one joined child".into()); }
            let row = rows[0];
            let Some(transport) = &row.transport else { return Err("authenticated child transport missing".into()); };
            if !row.local_closed || !row.remote_confirmed || row.had_error
                || transport.account_public_key != hex::encode(accounts[1])
                || transport.device_id != hex::encode(peers[1])
                || transport.start.is_none() || transport.end.is_none()
                || !original_children.iter().any(|(session, child, binding)| {
                    *session == transport.session_id && child.as_ref() == Some(&transport.child_forward_id)
                        && binding.peer == peers[1] && binding.generation == transport.generation
                })
            { return Err("joined child lost its original authenticated owner or real cleanup".into()); }
        }
        phase.set("third_connection_reuses_listener_and_closes_while_active");
        let mut three = connect(forward.port).await?;
        let mut host_three = accept(&raw).await?;
        let third = challenge(147);
        write(&mut three, &third).await?; receive(&mut host_three, &third).await?;
        write(&mut host_three, &reply(&third)).await?; receive(&mut three, &reply(&third)).await?;
        if snapshot(source, &forward.id).await?.accepted_connections != 3 { return Err("listener was not reused by third connection".into()); }
        close(source, &forward.id).await?;
        if source.tcp_v2.listeners.observations(APP, &forward.id,
            &hex::encode(accounts[0]), &source.persistent_forward_instance).is_some()
        { return Err("ordinary Close retained diagnostic ownership".into()); }
        eof(&mut three).await?; eof(&mut host_three).await?;
        drop((three, host_three));
        let rebound = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, forward.port)).await.map_err(|error| error.to_string())?;
        drop(rebound);
        phase.set("revoke_account_grant_during_active_stream");
        let revoking = open(source, target).await?;
        let mut four = connect(revoking.port).await?;
        let mut host_four = accept(&raw).await?;
        let fourth = challenge(201);
        write(&mut four, &fourth).await?; receive(&mut host_four, &fourth).await?;
        write(&mut host_four, &reply(&fourth)).await?; receive(&mut four, &reply(&fourth)).await?;
        if destination.handle(APP, Request::SetTunnelAccess {
            tunnel_id: TUNNEL.into(), target: grant.clone(), allowed: false,
        }).await != Response::Applied { return Err("ordinary account grant revoke failed".into()); }
        eof(&mut host_four).await?; eof(&mut four).await?;
        close(source, &revoking.id).await?;
        drop((four, host_four));
        let rebound = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, revoking.port)).await.map_err(|error| error.to_string())?;
        drop(rebound);
        phase.set("restore_grant_for_owned_disconnect_cleanup_case");
        if destination.handle(APP, Request::SetTunnelAccess {
            tunnel_id: TUNNEL.into(), target: grant, allowed: true,
        }).await != Response::Applied { return Err("fixture grant restoration failed".into()); }
        let reconnecting = open(source, Target::account_device(hex::encode(accounts[1]), hex::encode(peers[1]))).await?;
        let mut five = connect(reconnecting.port).await?;
        let mut host_five = accept(&raw).await?;
        let fifth = challenge(237);
        write(&mut five, &fifth).await?; receive(&mut host_five, &fifth).await?;
        write(&mut host_five, &reply(&fifth)).await?; receive(&mut five, &reply(&fifth)).await?;
        let disconnecting_child = {
            let state = source.state.lock().await;
            let active: Vec<_> = state.tcp_v2_sessions.values().filter(|entry|
                entry.session.owner_app == APP && entry.initiated_here && !entry.confirmed()
            ).cloned().collect();
            if active.len() != 1 {
                return Err("disconnect fixture must retain exactly its fifth active child".into());
            }
            active.into_iter().next().expect("one active child")
        };
        let old_generations = [
            swarms[1].connection_generation(&peers[1]).ok_or("source transport disappeared before test disconnect")?,
            swarms[2].connection_generation(&peers[0]).ok_or("destination transport disappeared before test disconnect")?,
        ];
        phase.set("disconnect_exact_owned_transport_generations");
        swarms[1].disconnect_generation(peers[1], old_generations[0]);
        swarms[2].disconnect_generation(peers[0], old_generations[1]);
        eof(&mut five).await?; eof(&mut host_five).await?;
        drop((five, host_five));
        // Exact transport shutdown is not an offline lease: ordinary account
        // discovery may reconnect and deliver real settlement before Close returns.
        // Accept only actual bilateral proof or this exact child's retained debt.
        let pending = match source.handle(APP, Request::ClosePersistentTcpForward {
            forward_id: reconnecting.id.clone(),
        }).await {
            Response::PersistentForwardClosed(outcome) => outcome,
            _ => return Err("public Close after transport shutdown failed to report cleanup".into()),
        };
        if pending.forward_id != reconnecting.id || !pending.local_closed
            || pending.untracked_cleanup_connections != 0 {
            return Err(format!("transport cleanup lost exact socket ownership: {pending:?}"));
        }
        let local_record = source.state.lock().await.tcp_v2_sessions
            .get(&disconnecting_child.session.id).cloned().ok_or("disconnect child session missing")?;
        if local_record.session != disconnecting_child.session
            || local_record.generation != disconnecting_child.generation
            || local_record.forward_id != disconnecting_child.forward_id
            || local_record.account != disconnecting_child.account
            || local_record.device != disconnecting_child.device
            || !local_record.initiated_here || !local_record.remote_may_own_socket {
            return Err("disconnect cleanup changed the captured child identity".into());
        }
        if pending.remote_confirmed {
            let remote_record = destination.state.lock().await.tcp_v2_sessions
                .get(&disconnecting_child.session.id).cloned().ok_or("remote disconnect child missing")?;
            if !pending.pending_connections.is_empty() || !local_record.confirmed()
                || local_record.remote.is_none() || local_record.remote != remote_record.local
                || remote_record.generation != local_record.generation
                || remote_record.session != local_record.session || remote_record.initiated_here
                || !remote_record.remote_may_own_socket
                || remote_record.account != hex::encode(accounts[0])
                || remote_record.device != hex::encode(peers[0]) {
                return Err("Close confirmation lacks matching exact remote durable join proof".into());
            }
            if !matches!(source.handle(APP, Request::ListPersistentTcpForwards).await,
                Response::PersistentForwards(records) if records.iter().all(|record| record.id != reconnecting.id)) {
                return Err("confirmed closed listener remained in public listing".into());
            }
        } else {
            if pending.pending_connections.len() != 1 {
                return Err("unconfirmed Close must retain exactly its captured child debt".into());
            }
            let child = &pending.pending_connections[0];
            if child.session_id != disconnecting_child.session.id
                || disconnecting_child.forward_id.as_deref() != Some(child.forward_id.as_str()) {
                return Err("public pending child IDs differ from the captured durable owner".into());
            }
            // A newly received join may already have advanced the durable record
            // after this Close snapshot; do not require it to remain unconfirmed.
        }
        phase.set("ordinary_reconnect_signed_hello_and_same_listener_settlement");
        loop {
            let fresh = (0..2).all(|index| services[index].tcp_v2.capabilities.observed(&peers[1 - index])
                .is_some_and(|(generation, supported)| supported && generation != old_generations[index]
                    && swarms[index + 1].is_current_generation(&peers[1 - index], generation)));
            if fresh { break; }
            if drivers.try_join_next().is_some() { return Err("owned peer driver ended during reconnect".into()); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !pending.remote_confirmed {
            close(source, &reconnecting.id).await?;
        }
        let rebound = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, reconnecting.port)).await.map_err(|error| error.to_string())?;
        drop(rebound);
        phase.set("await_exact_final_durable_socket_joins");
        loop {
            let mut all_confirmed = true;
            for service in &services {
                let state = service.state.lock().await;
                let records: Vec<_> = state.tcp_v2_sessions.values().filter(|entry| entry.session.owner_app == APP).collect();
                if records.len() != 5 { return Err("socket reconnect created or removed an unexpected session identity".into()); }
                all_confirmed &= records.iter().all(|entry| entry.confirmed());
                if records.iter().any(|entry| entry.session.protocol != PROTOCOL) { return Err("generic socket session protocol changed".into()); }
            }
            if all_confirmed {
                let local_records: Vec<_> = source.state.lock().await.tcp_v2_sessions.values()
                    .filter(|entry| entry.session.owner_app == APP).cloned().collect();
                let remote_records: Vec<_> = destination.state.lock().await.tcp_v2_sessions.values()
                    .filter(|entry| entry.session.owner_app == APP).cloned().collect();
                for local in &local_records {
                    let remote = remote_records.iter().find(|entry| entry.session.id == local.session.id)
                        .ok_or("final reciprocal child identity missing")?;
                    if local.generation != remote.generation || local.session != remote.session
                        || local.local.is_none() || local.remote.is_none()
                        || local.local != remote.remote || local.remote != remote.local {
                        return Err("final bilateral joins do not match the actual opposite socket owners".into());
                    }
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(raw);
        let rebound = TcpListener::bind(raw_address).await.map_err(|error| error.to_string())?;
        drop(rebound);
        Ok::<(), String>(())
    }).await;
    if !matches!(result, Ok(Ok(()))) {
        eprintln!(
            "persistent TCP Provider scenario failed: phase={}, services={}, swarms={}, drivers={}",
            phase.get(),
            services.len(),
            swarms.len(),
            drivers.len()
        );
    }
    if !matches!(result, Ok(Ok(()))) {
        let observations = failure_observations(&services);
        eprintln!("persistent TCP pre-cleanup observations: {observations}");
        if let Err(error) = std::fs::write(
            temporary.path().join("tcp-failure-observations.json"),
            observations.to_string(),
        ) {
            eprintln!("could not retain TCP fixture observations: {error}");
        }
    }
    // Preserve the scenario failure. Keep peer drivers alive while owned sockets
    // join and exchange settlement; only then stop fixture transport admission.
    let cleanup = tokio::time::timeout(Duration::from_secs(30), async {
        let mut errors = Vec::new();
        for service in &services {
            service.tcp_v2.stop_all();
        }
        for service in &services {
            let report = service.tcp_v2.join_all().await;
            if report.has_pending() {
                errors.push(format!(
                    "owned TCP cleanup pending: sessions={:?}, listeners={}, errors={:?}",
                    report.pending_sessions,
                    report.listeners.len(),
                    report.cleanup_errors
                ));
            }
        }
        for stop in stops.drain(..) {
            let _ = stop.send(());
        }
        for service in &services {
            service.controlled.stop();
        }
        for swarm in &swarms {
            for peer in swarm.connected_keys() {
                swarm.disconnect(peer);
            }
        }
        while let Some(joined) = drivers.join_next().await {
            if let Err(error) = joined {
                errors.push(format!("owned event-driver join: {error}"));
            }
        }
        for service in &services {
            service.controlled.join().await;
            service.relay_tasks.shutdown().await;
            if let Err(error) = service.backends.shutdown().await {
                errors.push(error);
            }
        }
        services.clear();
        for swarm in swarms.drain(..).rev() {
            match Arc::try_unwrap(swarm) {
                Ok(mut swarm) => {
                    if let Err(error) = swarm.shutdown_owned_for_test().await {
                        errors.push(error);
                    }
                }
                Err(_) => errors.push("owned transport retained after service cleanup".into()),
            }
        }
        if errors.is_empty() {
            Ok::<(), String>(())
        } else {
            Err(errors.join("; "))
        }
    })
    .await;
    if !matches!(result, Ok(Ok(()))) || !matches!(cleanup, Ok(Ok(()))) {
        eprintln!(
            "retained failed owned TCP fixture: {}",
            temporary.keep().display()
        );
    }
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "persistent TCP cleanup: {cleanup:?}; scenario: {result:?}; phase={}",
        phase.get()
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "persistent TCP scenario: {result:?}; phase={}",
        phase.get()
    );
}
