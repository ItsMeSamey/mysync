// Included inside service::tests to reuse its owned encrypted-loopback lifecycle.
// Sessions/routes are explicit dispatch fixtures; this does not grant or test OS VPN access.
mod vpn_packet_dispatch {
    use super::*;
    const APP: &str = "owned.vpn.binary.dispatch";
    const SESSION: &str = "owned-vpn-packet-session";

    async fn packets(service: &CenteralService) -> Vec<Vec<u8>> {
        let state = service.state.lock().await;
        events_after(&state, APP, 0, 128).into_iter().filter_map(|record| match record.event {
            Event::SessionDatagram { session_id, payload } if session_id == SESSION => Some(payload),
            _ => None,
        }).collect()
    }

    async fn exercise(pair: &mut SharingHistoryPair) -> Result<(), String> {
        pair.setup_with_identity(true, true, false).await?;
        let left = pair.nodes[0].service.clone();
        let right = pair.nodes[1].service.clone();
        let sender_peer = pair.peer(1);
        let receiver_peer = pair.peer(0);
        let receiving_generation = pair.swarms[2].connection_generation(&sender_peer).ok_or("missing receiver generation")?;
        let sending_generation = pair.swarms[1].connection_generation(&receiver_peer).ok_or("missing sender generation")?;
        if !left.vpn_packet_capabilities.supports(&receiver_peer, sending_generation)
            || !right.vpn_packet_capabilities.supports(&sender_peer, receiving_generation) {
            return Err("actual authenticated Hello did not negotiate the binary capability".into());
        }
        for (index, service) in [(0, &left), (1, &right)] {
            let response = service.handle(APP, Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                display_name: "Owned VPN binary dispatch".into(), protocols: vec![centeral_sdk::vpn::PROTOCOL.into()],
            })).await;
            if !matches!(response, Response::App(_)) { return Err(format!("register: {response:?}")); }
            let account = pair.account(1-index);
            let device = hex::encode(pair.peer(index));
            let mut state = service.state.lock().await;
            state.sessions.push(SessionRecord {
                id: SESSION.into(), owner_app: APP.into(), target: Target::AccountDevice {public_key: account.clone(), device_id: device.clone()},
                protocol: centeral_sdk::vpn::PROTOCOL.into(), transport: SessionTransport::Datagram,
                status: SessionStatus::Open, metadata: Default::default(), created_at: unix_millis(),
            });
            state.session_routes.insert(SESSION.into(), vec![SessionRoute {
                controlled: None, account_public_key: account, device_id: Some(device),
                initiated_by_local: index==0, status: SessionStatus::Open,
            }]);
        }
        // Opaque packet bytes test dispatch preservation; PacketPolicy has separate SDK tests.
        let payload = b"CVPN\x01\x00\x00\x04\x00\xff\x80\x07".to_vec();
        let encoded = super::super::vpn_packet_wire::encode(APP, SESSION, &payload)?;
        for (app, session, peer) in [("wrong.app", SESSION, sender_peer), (APP, "wrong-session", sender_peer), (APP, SESSION, [91;32])] {
            let wrong = super::super::vpn_packet_wire::encode(app, session, &payload)?;
            right.handle_vpn_packet_binary(peer, receiving_generation, &wrong).await;
        }
        if !packets(&right).await.is_empty() { return Err("wrong app/session/peer delivered a packet".into()); }
        right.vpn_packet_capabilities.record_authenticated(sender_peer, receiving_generation, false);
        right.handle_vpn_packet_binary(sender_peer, receiving_generation, &encoded).await;
        if !packets(&right).await.is_empty() { return Err("unsupported capability delivered a packet".into()); }
        right.vpn_packet_capabilities.record_authenticated(sender_peer, receiving_generation, true);
        right.handle_vpn_packet_binary(sender_peer, receiving_generation, &encoded).await;
        if packets(&right).await != vec![payload.clone()] { return Err("authorized binary dispatch lost or changed bytes".into()); }

        left.vpn_packet_capabilities.record_authenticated(receiver_peer, sending_generation, false);
        let denied = left.send_session_payload_with_binary(APP, SESSION.into(), payload.clone(), true, true).await;
        if !matches!(denied, Response::Error { ref code, .. } if code=="vpn_binary_transport") {
            return Err(format!("required binary send fell through: {denied:?}"));
        }
        pair.fifo_barrier().await?;
        if packets(&right).await.len()!=1 { return Err("required binary rejection emitted a legacy payload".into()); }
        left.vpn_packet_capabilities.record_authenticated(receiver_peer, sending_generation, true);
        let sent = left.send_session_payload_with_binary(APP, SESSION.into(), payload.clone(), true, true).await;
        if sent != Response::Applied { return Err(format!("binary send: {sent:?}")); }
        pair.fifo_barrier().await?;
        if packets(&right).await != vec![payload.clone(), payload.clone()] { return Err("encrypted transport binary delivery differs".into()); }

        // A capability observation for a different transport cannot authorize either
        // the old event or an invented future event on the still-current transport.
        right.vpn_packet_capabilities.record_authenticated(sender_peer, receiving_generation+1, true);
        right.handle_vpn_packet_binary(sender_peer, receiving_generation, &encoded).await;
        right.handle_vpn_packet_binary(sender_peer, receiving_generation+1, &encoded).await;
        left.vpn_packet_capabilities.record_authenticated(receiver_peer, sending_generation+1, true);
        let denied = left.send_session_payload_with_binary(APP, SESSION.into(), payload, true, true).await;
        if !matches!(denied, Response::Error { ref code, .. } if code=="vpn_binary_transport") {
            return Err(format!("stale capability reused: {denied:?}"));
        }
        pair.fifo_barrier().await?;
        if packets(&right).await.len()!=2 { return Err("generation mismatch delivered/replayed a payload".into()); }
        pair.check_generations()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn negotiated_binary_dispatch_preserves_authorization_and_never_falls_back() {
        let mut pair = SharingHistoryPair::new();
        let result = tokio::time::timeout(std::time::Duration::from_secs(90), exercise(&mut pair)).await;
        let closure = tokio::time::timeout(std::time::Duration::from_secs(30), pair.shutdown()).await;
        if !matches!(closure, Ok(Ok(()))) {
            // Retain diagnostic state if an owned shutdown did not prove closure.
            // Do not let TempDir delete it while unresolved workers may still exist.
            let retained = pair.temp.keep();
            eprintln!("binary dispatch fixture retained after incomplete cleanup: {retained:?}");
        }
        assert!(matches!(closure, Ok(Ok(()))), "owned loopback closure: {closure:?}; result: {result:?}");
        assert!(matches!(result, Ok(Ok(()))), "binary dispatch: {result:?}");
    }
}
