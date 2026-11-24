//! TCP-v2 envelope checks; admission/ACL/transport tests belong to the bridge.
use super::*;
use controlled_io::WireData;
use tcp_v2_bridge::WireEvent;

fn request() -> SessionRecord {
    SessionRecord {
        id: "owned-socket".into(),
        owner_app: "test.tcp".into(),
        target: Target::Account {
            public_key: "11".repeat(32),
        },
        protocol: "centeral.tunnel.tcp.v2".into(),
        transport: SessionTransport::ReliableStream,
        status: SessionStatus::Requested,
        metadata: BTreeMap::new(),
        created_at: 1,
    }
}

#[test]
fn tcp_v2_request_keeps_immutable_envelope_and_protocol() {
    let original = request();
    let valid = |session: SessionRecord| {
        valid_tcp_v2_frame_shape(
            "test.tcp",
            "owned-socket",
            "generation",
            &WireEvent::Request { session },
        )
    };
    assert!(valid(original.clone()));
    let mut changed = original.clone();
    changed.id = "different".into();
    assert!(!valid(changed));
    let mut changed = original.clone();
    changed.owner_app = "another.app".into();
    assert!(!valid(changed));
    let mut changed = original.clone();
    changed.protocol = "centeral.tunnel.tcp".into();
    assert!(!valid(changed));
    let mut changed = original.clone();
    changed.transport = SessionTransport::Datagram;
    assert!(!valid(changed));
    let mut changed = original;
    changed.status = SessionStatus::Open;
    assert!(!valid(changed));
}

#[test]
fn tcp_v2_shape_bounds_data_and_preserves_zero_eof() {
    let valid = |event| valid_tcp_v2_frame_shape("test.tcp", "socket", "generation", &event);
    assert!(valid(WireEvent::Data {
        data: WireData::Payload {
            sequence: 1,
            bytes: vec![255; controlled_io::MAX_PAYLOAD_BYTES]
        }
    }));
    assert!(!valid(WireEvent::Data {
        data: WireData::Payload {
            sequence: 1,
            bytes: vec![255; controlled_io::MAX_PAYLOAD_BYTES + 1]
        }
    }));
    assert!(!valid(WireEvent::Data {
        data: WireData::Payload {
            sequence: 0,
            bytes: vec![1]
        }
    }));
    assert!(!valid(WireEvent::Data {
        data: WireData::Consumed { sequence: 0 }
    }));
    assert!(valid(WireEvent::Data {
        data: WireData::Eof { last_sequence: 0 }
    }));
    assert!(!valid_tcp_v2_frame_shape(
        "test.tcp",
        "",
        "generation",
        &WireEvent::Ready { window: None }
    ));
    assert!(!valid_tcp_v2_frame_shape(
        "test.tcp",
        "socket",
        "",
        &WireEvent::Ready { window: None }
    ));
    assert!(!valid_tcp_v2_frame_shape(
        "test.tcp",
        "socket",
        &"g".repeat(MAX_SESSION_ID_BYTES + 1),
        &WireEvent::Ready { window: None }
    ));
}

#[test]
fn tcp_v2_payload_roundtrips_inside_existing_frame_budget() {
    let frame = PeerFrame::TcpSocketV2 {
        app_id: "test.tcp".into(),
        session_id: "socket".into(),
        generation: "generation".into(),
        event: WireEvent::Data {
            data: WireData::Payload {
                sequence: 1,
                bytes: vec![255; controlled_io::MAX_PAYLOAD_BYTES],
            },
        },
    };
    let encoded = serialize_with_limit(&frame, crate::net::MAX_PEER_FRAME_SIZE).unwrap();
    assert!(encoded.len() < crate::net::MAX_PEER_FRAME_SIZE);
    let PeerFrame::TcpSocketV2 {
        app_id,
        session_id,
        generation,
        event,
    } = serde_json::from_slice(&encoded).unwrap()
    else {
        panic!("wrong frame")
    };
    assert!(valid_tcp_v2_frame_shape(
        &app_id,
        &session_id,
        &generation,
        &event
    ));
    match event {
        WireEvent::Data {
            data: WireData::Payload { sequence, bytes },
        } => {
            assert_eq!(sequence, 1);
            assert_eq!(bytes, vec![255; controlled_io::MAX_PAYLOAD_BYTES]);
        }
        _ => panic!("wrong event"),
    }
}
