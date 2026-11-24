use super::*;

fn identity(transport: OriginalTransport) -> DeleteIdentity {
    DeleteIdentity {
        original_source: Ipv4Addr::new(10, 8, 0, 2),
        original_destination: Ipv4Addr::new(192, 168, 1, 9),
        original_transport: transport,
        zone: 0x1234,
        entry_id_wire: [0x91, 0x82, 0x73, 0x64],
    }
}

fn request() -> ExactDeleteRequest {
    ExactDeleteRequest::encode(
        identity(OriginalTransport::Tcp {
            source: 50000,
            destination: 443,
        }),
        NonZeroU32::new(19).unwrap(),
        NonZeroU32::new(71).unwrap(),
    )
}

fn attributes(mut bytes: &[u8]) -> Vec<(u16, &[u8])> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        let length = read_u16(bytes, 0) as usize;
        assert!((4..=bytes.len()).contains(&length));
        result.push((read_u16(bytes, 2), &bytes[4..length]));
        let aligned = (length + 3) & !3;
        assert!(bytes[length..aligned].iter().all(|byte| *byte == 0));
        bytes = &bytes[aligned..];
    }
    result
}

fn ack(request: &ExactDeleteRequest, error: i32, capped: bool) -> Vec<u8> {
    let mut bytes = vec![0; 16];
    bytes[4..6].copy_from_slice(&2u16.to_ne_bytes());
    bytes[6..8].copy_from_slice(&(if capped { CAPPED } else { 0 }).to_ne_bytes());
    bytes[8..16].copy_from_slice(&request.bytes()[8..16]);
    bytes.extend_from_slice(&error.to_ne_bytes());
    bytes.extend_from_slice(&request.bytes()[..16]);
    if error != 0 && !capped {
        bytes.extend_from_slice(&request.bytes()[16..]);
    }
    fix_length(&mut bytes);
    bytes
}

fn fix_length(bytes: &mut [u8]) {
    let length = bytes.len() as u32;
    bytes[..4].copy_from_slice(&length.to_ne_bytes());
}

#[test]
fn exact_delete_always_has_original_tuple_id_zone_and_no_bulk_or_filter() {
    for (transport, number) in [
        (
            OriginalTransport::Tcp {
                source: 50000,
                destination: 443,
            },
            6,
        ),
        (
            OriginalTransport::Udp {
                source: 50000,
                destination: 53,
            },
            17,
        ),
        (
            OriginalTransport::Icmp {
                id: 0xabcd,
                kind: 8,
                code: 0,
            },
            1,
        ),
    ] {
        let expected = identity(transport);
        let request = ExactDeleteRequest::encode(
            expected,
            NonZeroU32::new(1).unwrap(),
            NonZeroU32::new(2).unwrap(),
        );
        let wire = request.bytes();
        assert!(wire.len() <= 96);
        assert_eq!(read_u32(wire, 0) as usize, wire.len());
        assert_eq!(read_u16(wire, 4), 0x102);
        assert_eq!(read_u16(wire, 6), 5);
        assert_eq!(&wire[16..20], &[2, 0, 0, 0]);
        let top = attributes(&wire[20..]);
        assert_eq!(
            top.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [0x8001, 12, 18]
        );
        assert_eq!(top[1].1, expected.entry_id_wire);
        assert_eq!(top[2].1, [0x12, 0x34]);
        let tuple = attributes(top[0].1);
        assert_eq!(
            tuple.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [0x8001, 0x8002]
        );
        let ip = attributes(tuple[0].1);
        assert_eq!(ip, [(1, &[10, 8, 0, 2][..]), (2, &[192, 168, 1, 9][..])]);
        let protocol = attributes(tuple[1].1);
        assert_eq!(protocol[0], (1, &[number][..]));
        match transport {
            OriginalTransport::Tcp {
                source,
                destination,
            }
            | OriginalTransport::Udp {
                source,
                destination,
            } => {
                assert_eq!(protocol.len(), 3);
                assert_eq!(protocol[1], (2, &source.to_be_bytes()[..]));
                assert_eq!(protocol[2], (3, &destination.to_be_bytes()[..]));
            }
            OriginalTransport::Icmp { .. } => {
                assert_eq!(
                    protocol,
                    [
                        (1, &[1][..]),
                        (4, &[0xab, 0xcd][..]),
                        (5, &[8][..]),
                        (6, &[0][..])
                    ]
                );
            }
        }
    }
}

#[test]
fn matching_success_and_errors_remain_distinct_without_release_authority() {
    let request = request();
    for capped in [false, true] {
        assert_eq!(
            request.parse_ack(&ack(&request, 0, capped), 0, 0, false),
            Ok(DeleteAck::Acknowledged)
        );
        assert_eq!(
            request.parse_ack(&ack(&request, -2, capped), 0, 0, false),
            Ok(DeleteAck::NoMatchingEntry)
        );
        assert_eq!(
            request.parse_ack(&ack(&request, -1, capped), 0, 0, false),
            Ok(DeleteAck::Rejected { errno: 1 })
        );
    }
}

#[test]
fn uncapped_error_rejects_omitted_original_tuple_or_entry_id() {
    let request = request();
    let wire = request.bytes();
    let tuple_length = (read_u16(wire, 20) as usize + 3) & !3;
    for range in [20..20 + tuple_length, 20 + tuple_length..28 + tuple_length] {
        let mut response = ack(&request, -2, false);
        response.drain(20 + range.start..20 + range.end);
        fix_length(&mut response);
        assert_eq!(
            request.parse_ack(&response, 0, 0, false),
            Err(AckError::WrongRequest)
        );
    }
}

#[test]
fn uncapped_error_rejects_changed_tuple_zone_or_observed_id() {
    let request = request();
    let tuple_length = (read_u16(request.bytes(), 20) as usize + 3) & !3;
    // IPv4 source, original destination port, opaque ID and explicit zone payloads.
    for offset in [32, 68, 24 + tuple_length, 32 + tuple_length] {
        let mut response = ack(&request, -2, false);
        response[20 + offset] ^= 1;
        assert_eq!(
            request.parse_ack(&response, 0, 0, false),
            Err(AckError::WrongRequest)
        );
    }
}

#[test]
fn replies_require_kernel_unicast_and_the_retained_request_header() {
    let request = request();
    let response = ack(&request, 0, true);
    assert_eq!(
        request.parse_ack(&response, 42, 0, false),
        Err(AckError::NonKernelSender)
    );
    assert_eq!(
        request.parse_ack(&response, 0, 1, false),
        Err(AckError::NonKernelSender)
    );
    assert_eq!(
        request.parse_ack(&response, 0, 0, true),
        Err(AckError::Truncated)
    );
    for offset in [8, 12, 20, 24, 26, 28, 32] {
        let mut changed = response.clone();
        changed[offset] ^= 1;
        assert_eq!(
            request.parse_ack(&changed, 0, 0, false),
            Err(AckError::WrongRequest)
        );
    }
}

#[test]
fn bounded_parser_rejects_trailing_multipart_extended_and_bad_errno() {
    let request = request();
    let original = ack(&request, -2, false);
    for length in 0..original.len() {
        assert!(request.parse_ack(&original[..length], 0, 0, false).is_err());
    }
    let mut trailing = original.clone();
    trailing.push(0);
    fix_length(&mut trailing);
    assert!(request.parse_ack(&trailing, 0, 0, false).is_err());
    for flags in [2u16, 0x200, 0x300, 0x8000] {
        let mut changed = original.clone();
        changed[6..8].copy_from_slice(&flags.to_ne_bytes());
        assert_eq!(
            request.parse_ack(&changed, 0, 0, false),
            Err(AckError::UnsupportedFlags)
        );
    }
    for error in [1, -4096, i32::MIN] {
        assert_eq!(
            request.parse_ack(&ack(&request, error, true), 0, 0, false),
            Err(AckError::InvalidErrno)
        );
    }
    assert!(request.parse_ack(&[0; 4096], 0, 0, false).is_err());
}
