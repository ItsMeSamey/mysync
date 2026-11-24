//! Codec/dispatch state regressions; no live transport or throughput claim.
use super::*;

fn payload() -> Vec<u8> {
    (0..MAX_PAYLOAD_BYTES).map(|offset| offset as u8).collect()
}

#[test]
fn binary_payload_preserves_maximum_bytes_opaque_ids_and_sequence() {
    let app = "x /".repeat(341);
    let session = "s".repeat(MAX_SESSION_ID_BYTES);
    let generation = "g".repeat(MAX_SESSION_ID_BYTES);
    let payload = payload();
    let encoded = encode_payload(&app, &session, &generation, u64::MAX, &payload).unwrap();
    assert_eq!(
        encoded.len(),
        HEADER_BYTES + app.len() + session.len() + generation.len() + payload.len()
    );
    assert!(recognized(&encoded));
    let PeerFrame::TcpSocketV2 {
        app_id,
        session_id,
        generation: actual_generation,
        event,
    } = decode(&encoded).unwrap()
    else {
        panic!("wrong frame")
    };
    assert_eq!(app_id, app);
    assert_eq!(session_id, session);
    assert_eq!(actual_generation, generation);
    assert!(super::super::valid_tcp_v2_frame_shape(
        &app_id,
        &session_id,
        &actual_generation,
        &event
    ));
    assert!(
        matches!(event, WireEvent::Data { data: WireData::Payload { sequence: u64::MAX, bytes } } if bytes == payload)
    );
}

#[test]
fn malformed_binary_version_lengths_trailing_data_and_utf8_never_become_json() {
    let original = encode_payload("app", "session", "generation", 1, &[0, 255]).unwrap();
    for offset in [4, 5, 6, 8, 10, 12, HEADER_BYTES] {
        let mut bad = original.clone();
        bad[offset] = 255;
        assert!(recognized(&bad));
        assert!(decode(&bad).is_err(), "accepted malformed offset {offset}");
    }
    for length in 4..original.len() {
        assert!(recognized(&original[..length]));
        assert!(decode(&original[..length]).is_err());
    }
    let mut trailing = original.clone();
    trailing.push(0);
    assert!(recognized(&trailing));
    assert!(decode(&trailing).is_err());
    let mut zero_sequence = original;
    zero_sequence[16..24].fill(0);
    assert!(decode(&zero_sequence).is_err());
    assert!(!recognized(br#"{"frame":"tcp_socket_v2"}"#));
    assert!(!recognized(b"CVPD\x01\x00"));
}

#[test]
fn binary_encoder_rejects_empty_oversize_and_zero_sequence() {
    for (app, session, generation, sequence, bytes) in [
        ("".into(), "s".into(), "g".into(), 1, vec![1]),
        ("a".repeat(1025), "s".into(), "g".into(), 1, vec![1]),
        ("a".into(), "".into(), "g".into(), 1, vec![1]),
        (
            "a".into(),
            "s".repeat(MAX_SESSION_ID_BYTES + 1),
            "g".into(),
            1,
            vec![1],
        ),
        ("a".into(), "s".into(), "".into(), 1, vec![1]),
        (
            "a".into(),
            "s".into(),
            "g".repeat(MAX_SESSION_ID_BYTES + 1),
            1,
            vec![1],
        ),
        ("a".into(), "s".into(), "g".into(), 0, vec![1]),
        ("a".into(), "s".into(), "g".into(), 1, vec![]),
        (
            "a".into(),
            "s".into(),
            "g".into(),
            1,
            vec![1; MAX_PAYLOAD_BYTES + 1],
        ),
    ] {
        assert!(encode_payload(&app, &session, &generation, sequence, &bytes).is_err());
    }
}

#[test]
fn binary_negotiation_changes_only_payload_representation() {
    let payload = WireEvent::Data {
        data: WireData::Payload {
            sequence: 1,
            bytes: vec![0, 128, 255],
        },
    };
    let binary = encode_frame("app", "session", "generation", payload.clone(), true).unwrap();
    assert!(recognized(&binary));
    let legacy = encode_frame("app", "session", "generation", payload.clone(), false).unwrap();
    let original = super::super::serialize_with_limit(
        &PeerFrame::TcpSocketV2 {
            app_id: "app".into(),
            session_id: "session".into(),
            generation: "generation".into(),
            event: payload,
        },
        crate::net::MAX_PEER_FRAME_SIZE,
    )
    .unwrap();
    assert_eq!(legacy, original);
    for event in [
        WireEvent::Data {
            data: WireData::Consumed { sequence: 1 },
        },
        WireEvent::Data {
            data: WireData::Eof { last_sequence: 0 },
        },
        WireEvent::Ready { window: None },
        WireEvent::Abort {},
        WireEvent::AckJoined {},
    ] {
        let plain = encode_frame("app", "session", "generation", event.clone(), false).unwrap();
        let negotiated = encode_frame("app", "session", "generation", event, true).unwrap();
        assert_eq!(negotiated, plain);
        assert!(!recognized(&negotiated));
        assert!(serde_json::from_slice::<PeerFrame>(&negotiated).is_ok());
    }
}

#[test]
fn binary_payload_capability_is_peer_and_transport_generation_bound() {
    let bridge = super::super::tcp_v2_bridge::Bridge::default();
    let peer = [9; 32];
    assert!(!bridge.payload_supported(&peer, 1));
    bridge.hello_payload(peer, 1, true);
    assert!(
        !bridge.payload_supported(&peer, 1),
        "payload capability cannot replace TCP-v2 support"
    );
    bridge.hello(peer, 1, true);
    assert!(bridge.payload_supported(&peer, 1));
    assert!(!bridge.payload_supported(&[8; 32], 1));
    assert!(!bridge.payload_supported(&peer, 2));
    bridge.hello_payload(peer, 2, false);
    bridge.hello(peer, 2, true);
    bridge.hello_payload(peer, 1, true);
    bridge.disconnect(peer, 1);
    assert!(
        !bridge.payload_supported(&peer, 2),
        "old support cannot enable a replacement peer"
    );
    bridge.hello_payload(peer, 3, true);
    bridge.hello(peer, 3, true);
    bridge.disconnect(peer, 2);
    assert!(bridge.payload_supported(&peer, 3));
    bridge.disconnect(peer, 3);
    assert!(!bridge.payload_supported(&peer, 3));
}

#[tokio::test]
async fn capability_without_live_transport_cannot_deliver_binary_payload() {
    let temporary = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temporary.path().to_path_buf()).unwrap();
    let peer = [9; 32];
    service.tcp_v2.hello_payload(peer, 1, true);
    service.tcp_v2.hello(peer, 1, true);
    service
        .peer_accounts
        .write()
        .unwrap()
        .insert(peer, "11".repeat(32));
    let mut service = service;
    service.peer_event_generation = Some((peer, 1));
    let before = serde_json::to_value(&service.state.lock().await.tcp_v2_sessions).unwrap();
    let payload = encode_payload("app", "session", "generation", 1, &[1, 2, 3]).unwrap();
    service.handle_tcp_payload_binary(peer, 1, &payload).await;
    assert!(service.network.is_none());
    assert_eq!(
        serde_json::to_value(&service.state.lock().await.tcp_v2_sessions).unwrap(),
        before
    );
    service.backends.shutdown().await.unwrap();
}
