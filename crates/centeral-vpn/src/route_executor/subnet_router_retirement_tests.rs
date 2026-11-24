//! Exercises the real bounded request/parser and retirement decisions without a socket.
use super::*;

fn flow() -> CapturedFlow {
    CapturedFlow {
        original: Tuple {
            source: "100.64.1.2".parse().unwrap(),
            destination: "192.168.40.8".parse().unwrap(),
            transport: OriginalTransport::Tcp {
                source: 43210,
                destination: 443,
            },
        },
        reply: Tuple {
            source: "192.168.40.8".parse().unwrap(),
            destination: "192.168.40.1".parse().unwrap(),
            transport: OriginalTransport::Tcp {
                source: 443,
                destination: 52123,
            },
        },
        id: [0xa1, 0xb2, 0xc3, 0xd4],
    }
}
fn query(flow: CapturedFlow) -> ExactReplyObservationRequest {
    ExactReplyObservationRequest::encode(
        flow.identity(),
        NonZeroU32::new(19).unwrap(),
        NonZeroU32::new(73).unwrap(),
    )
}
fn attribute(output: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let length = 4 + value.len();
    output.extend_from_slice(&(length as u16).to_ne_bytes());
    output.extend_from_slice(&kind.to_ne_bytes());
    output.extend_from_slice(value);
    output.resize(output.len() + ((4 - length % 4) % 4), 0);
}
fn tuple_bytes(tuple: Tuple) -> Vec<u8> {
    let mut ip = vec![];
    attribute(&mut ip, 1, &tuple.source.octets());
    attribute(&mut ip, 2, &tuple.destination.octets());
    let mut protocol = vec![];
    match tuple.transport {
        OriginalTransport::Tcp {
            source,
            destination,
        }
        | OriginalTransport::Udp {
            source,
            destination,
        } => {
            attribute(
                &mut protocol,
                1,
                &[super::super::transport_number(tuple.transport)],
            );
            attribute(&mut protocol, 2, &source.to_be_bytes());
            attribute(&mut protocol, 3, &destination.to_be_bytes());
        }
        OriginalTransport::Icmp { id, kind, code } => {
            attribute(&mut protocol, 1, &[1]);
            attribute(&mut protocol, 4, &id.to_be_bytes());
            attribute(&mut protocol, 5, &[kind]);
            attribute(&mut protocol, 6, &[code]);
        }
    }
    let mut result = vec![];
    attribute(&mut result, 0x8001, &ip);
    attribute(&mut result, 0x8002, &protocol);
    result
}
fn response(
    request: &ExactReplyObservationRequest,
    flow: CapturedFlow,
    omitted: Option<u16>,
) -> Vec<u8> {
    let mut bytes = vec![0; 20];
    bytes[4..6].copy_from_slice(&0x100u16.to_ne_bytes());
    bytes[6..8].copy_from_slice(&2u16.to_ne_bytes());
    bytes[8..12].copy_from_slice(&request.sequence().to_ne_bytes());
    bytes[12..16].copy_from_slice(&request.port().to_ne_bytes());
    bytes[16] = 2;
    for (kind, payload) in [
        (1, tuple_bytes(flow.original)),
        (2, tuple_bytes(flow.reply)),
        (12, flow.id.to_vec()),
    ] {
        if omitted != Some(kind) {
            attribute(
                &mut bytes,
                kind | if kind < 3 { 0x8000 } else { 0 },
                &payload,
            );
        }
    }
    let length = bytes.len() as u32;
    bytes[..4].copy_from_slice(&length.to_ne_bytes());
    bytes
}
fn error(request: &ExactReplyObservationRequest, errno: i32) -> Vec<u8> {
    let mut bytes = vec![0; 36];
    bytes[..4].copy_from_slice(&36u32.to_ne_bytes());
    bytes[4..6].copy_from_slice(&2u16.to_ne_bytes());
    bytes[6..8].copy_from_slice(&0x100u16.to_ne_bytes());
    bytes[8..12].copy_from_slice(&request.sequence().to_ne_bytes());
    bytes[12..16].copy_from_slice(&request.port().to_ne_bytes());
    bytes[16..20].copy_from_slice(&(-errno).to_ne_bytes());
    bytes[20..].copy_from_slice(&request.bytes()[..16]);
    bytes
}

#[test]
fn exact_reply_observation_requires_both_tuples_id_and_correlated_envelope() {
    let original = flow();
    let request = query(original);
    assert!(observation(&request, &response(&request, original, None), original).unwrap());
    // Explicit simulated LE/BE kernel-ID payloads, independent of this host.
    for opaque in [[0x78, 0x56, 0x34, 0x12], [0x12, 0x34, 0x56, 0x78]] {
        let mut expected = original;
        expected.id = opaque;
        let request = query(expected);
        assert!(observation(&request, &response(&request, expected, None), expected).unwrap());
        assert_eq!(expected.identity().entry_id_wire, opaque);
        let request_fields = attrs(&request.bytes()[20..]).unwrap();
        assert_eq!(request_fields[&12], opaque);
        let mut foreign = expected;
        foreign.id.reverse();
        assert!(!observation(&request, &response(&request, foreign, None), expected).unwrap());
    }

    for omitted in [1, 2, 12] {
        assert!(
            observation(
                &request,
                &response(&request, original, Some(omitted)),
                original
            )
            .is_err()
        );
    }
    for byte in [4, 6, 8, 12, 16, 17] {
        let mut changed = response(&request, original, None);
        changed[byte] ^= 1;
        assert!(observation(&request, &changed, original).is_err());
    }
    let bytes = response(&request, original, None);
    for length in 0..bytes.len() {
        assert!(observation(&request, &bytes[..length], original).is_err());
    }
}

#[test]
fn tuple_reuse_or_confirmation_clash_does_not_adopt_another_entry() {
    let original = flow();
    let request = query(original);
    let mut replacements = [original; 4];
    replacements[0].id[0] ^= 1;
    replacements[1].original.source = "100.64.1.9".parse().unwrap();
    replacements[2].reply.destination = "192.168.40.9".parse().unwrap();
    replacements[3].reply.transport = OriginalTransport::Tcp {
        source: 443,
        destination: 52124,
    };
    for replacement in replacements {
        let observed = observation(&request, &response(&request, replacement, None), original);
        if replacement.reply == original.reply {
            assert!(!observed.unwrap());
        } else {
            assert!(observed.is_err());
        }
        assert_eq!(next_stage(Stage::Observe, false).unwrap(), None);
    }
}

#[test]
fn observation_errors_require_the_original_request_and_only_enoent_means_absence() {
    let original = flow();
    let request = query(original);
    assert!(!observation(&request, &error(&request, 2), original).unwrap());
    for errno in [0, 1, 5, 22] {
        assert!(observation(&request, &error(&request, errno), original).is_err());
    }
    for byte in [8, 12, 24, 28, 32] {
        let mut changed = error(&request, 2);
        changed[byte] ^= 1;
        assert!(observation(&request, &changed, original).is_err());
    }
}

#[test]
fn reply_query_and_delete_keep_one_exact_tuple_and_opaque_id_without_dump_or_flush() {
    let original = flow();
    let request = query(original);
    let delete = ExactDeleteRequest::encode_reply(
        original.identity(),
        NonZeroU32::new(20).unwrap(),
        NonZeroU32::new(73).unwrap(),
    );
    assert_eq!(u16n(&request.bytes()[4..6]), 0x101);
    assert_eq!(u16n(&request.bytes()[6..8]), 1);
    assert_eq!(u16n(&delete.bytes()[4..6]), 0x102);
    assert_eq!(u16n(&delete.bytes()[6..8]), 5);
    for bytes in [request.bytes(), delete.bytes()] {
        let fields = attrs(&bytes[20..]).unwrap();
        assert_eq!(fields.keys().copied().collect::<Vec<_>>(), vec![2, 12, 18]);
        assert_eq!(tuple(fields[&2]).unwrap(), original.reply);
        assert_eq!(fields[&12], original.id);
        assert_eq!(fields[&18], [0, 0]);
    }
}

#[test]
fn udp_and_icmp_observation_preserves_ports_and_rejects_unknown_or_directional_zone_fields() {
    for transport in [
        OriginalTransport::Udp {
            source: 53,
            destination: 65432,
        },
        OriginalTransport::Icmp {
            id: 60000,
            kind: 0,
            code: 0,
        },
    ] {
        let mut original = flow();
        original.reply.transport = transport;
        assert_eq!(tuple(&tuple_bytes(original.reply)).unwrap(), original.reply);
        let request = query(original);
        let mut bytes = response(&request, original, None);
        attribute(&mut bytes, 18, &1u16.to_be_bytes());
        let length = bytes.len() as u32;
        bytes[..4].copy_from_slice(&length.to_ne_bytes());
        assert!(observation(&request, &bytes, original).is_err());
        let mut directional = tuple_bytes(original.reply);
        attribute(&mut directional, 3, &[0, 1]);
        assert!(tuple(&directional).is_err());
    }
}

#[test]
fn retirement_requires_matching_observation_delete_ack_and_postdelete_absence() {
    assert_eq!(
        next_stage(Stage::Observe, true).unwrap(),
        Some(Stage::Delete)
    );
    assert_eq!(
        next_stage(Stage::Delete, false).unwrap(),
        Some(Stage::ConfirmAbsent)
    );
    assert!(next_stage(Stage::ConfirmAbsent, true).is_err());
    assert_eq!(next_stage(Stage::ConfirmAbsent, false).unwrap(), None);
    assert_eq!(next_stage(Stage::Observe, false).unwrap(), None);
}
