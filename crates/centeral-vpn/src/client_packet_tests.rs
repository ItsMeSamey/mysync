//! Authored source-only regression tests; no test or runtime process has been executed.
use super::*;
use centeral_sdk::protocol::SessionOperationId;
use centeral_sdk::vpn::{ClientDnsPolicy, ExitNetwork};
use std::future::Future;
use std::task::Poll;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn bounded(test: impl Future<Output = ()>) {
    tokio::time::timeout(std::time::Duration::from_secs(5), test)
        .await
        .expect("In-memory framing regression exceeded its finite outer deadline");
}

fn policy() -> PacketPolicy {
    PacketPolicy::new(ClientConfiguration {
        network: ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(10, 44, 0, 2),
            ipv6: None,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        },
        access: ExitDestinationPolicy::InternetOnly,
        expires_at_unix_seconds: u64::MAX,
        dns_policy: ClientDnsPolicy::ExitOnly,
    })
    .unwrap()
}
fn packet(source: [u8; 4], destination: [u8; 4]) -> Vec<u8> {
    let mut bytes = vec![0; 20];
    bytes[0] = 0x45;
    bytes[2..4].copy_from_slice(&20u16.to_be_bytes());
    bytes[12..16].copy_from_slice(&source);
    bytes[16..20].copy_from_slice(&destination);
    bytes
}

fn binding() -> PacketBinding {
    PacketBinding {
        allocation_id: [7; 16],
        binding: LeaseBinding {
            provider_instance_id: "original-provider".into(),
            provider_generation: 1,
            account_id: "a".repeat(64),
            session_id: "original-session".into(),
            owner_app_id: "com.smallthingz.centeral.network.qa".into(),
            peer_account_id: "b".repeat(64),
            peer_id: "original-peer".into(),
            operation_id: SessionOperationId {
                namespace: "c".repeat(32),
                sequence: 1,
            },
            lease_id: "original-lease".into(),
            underlay_epoch: 1,
            config_digest: "d".repeat(64),
        },
    }
}

#[test]
fn no_packet_actor_index_can_encode_only_actual_terminal_phases() {
    for phase in [
        Phase::Active,
        Phase::Suspended,
        Phase::NetworkClosed,
        Phase::Closed,
    ] {
        let frame = Frame::Status(Status {
            owner: binding(),
            interface_index: 0,
            phase,
        });
        assert_eq!(
            frame.encode().is_ok(),
            matches!(phase, Phase::NetworkClosed | Phase::Closed)
        );
    }
}

#[tokio::test]
async fn offer_start_exchange_preserves_original_allocation_binding() {
    bounded(async {
        let (mut helper, mut frontend) = tokio::io::duplex(17);
        let expected = binding();
        let helper_side = async {
            let mut writer = FrameWriter::default();
            writer.enqueue(Frame::Offer(expected.clone())).unwrap();
            writer.flush(&mut helper).await.unwrap();
            let mut reader = FrameReader::default();
            match reader.read(&mut helper).await.unwrap() {
                Frame::Start(received) => assert_eq!(received, expected),
                _ => panic!("Expected the exact frontend Start"),
            }
        };
        let frontend_side = async {
            let mut reader = FrameReader::default();
            let Frame::Offer(offered) = reader.read(&mut frontend).await.unwrap() else {
                panic!("Expected helper Offer");
            };
            assert_eq!(offered.binding, expected.binding);
            let mut writer = FrameWriter::default();
            writer.enqueue(Frame::Start(offered)).unwrap();
            writer.flush(&mut frontend).await.unwrap();
        };
        tokio::join!(helper_side, frontend_side);
    })
    .await;
}

#[test]
fn client_packet_policy_checks_both_bound_directions() {
    let policy = policy();
    let local = [10, 44, 0, 2];
    let public = [1, 1, 1, 1];
    assert!(policy.validate(&packet(local, public), true).is_ok());
    assert!(policy.validate(&packet(public, local), false).is_ok());
    assert!(
        policy
            .validate(&packet([10, 44, 0, 3], public), true)
            .is_err()
    );
    assert!(
        policy
            .validate(&packet(public, [10, 44, 0, 3]), false)
            .is_err()
    );
    assert!(
        policy
            .validate(&packet(local, [192, 168, 1, 1]), true)
            .is_err()
    );
    assert!(
        policy
            .validate(&packet([192, 168, 1, 1], local), false)
            .is_err()
    );
    assert!(
        policy
            .validate(&packet(local, [224, 0, 0, 1]), true)
            .is_err()
    );
}

#[test]
fn malformed_length_version_options_and_mtu_never_cross_tun_boundary() {
    let policy = policy();
    let original = packet([10, 44, 0, 2], [1, 1, 1, 1]);
    let mut bytes = original.clone();
    bytes[0] = 0x65;
    assert!(policy.validate(&bytes, true).is_err());
    let mut bytes = original.clone();
    bytes[2..4].copy_from_slice(&19u16.to_be_bytes());
    assert!(policy.validate(&bytes, true).is_err());
    let mut bytes = original.clone();
    bytes[0] = 0x46;
    assert!(policy.validate(&bytes, true).is_err());
    let mut bytes = original.clone();
    bytes.resize(1281, 0);
    bytes[2..4].copy_from_slice(&1281u16.to_be_bytes());
    assert!(policy.validate(&bytes, true).is_err());
    let mut bytes = original;
    bytes[0] = 0x46;
    bytes.resize(24, 0);
    bytes[2..4].copy_from_slice(&24u16.to_be_bytes());
    bytes[20] = 131;
    bytes[21] = 4;
    assert!(policy.validate(&bytes, true).is_err());
    bytes[20] = 137;
    assert!(policy.validate(&bytes, true).is_err());
    bytes[20] = 7;
    bytes[21] = 8;
    assert!(policy.validate(&bytes, true).is_err());
}

#[tokio::test]
async fn cancelled_partial_reads_resume_at_every_frame_boundary() {
    bounded(async {
        let bytes = Frame::Packet(packet([10, 44, 0, 2], [1, 1, 1, 1]))
            .encode()
            .unwrap();
        for boundary in 1..bytes.len() {
            let (mut sender, mut receiver) = tokio::io::duplex(128);
            sender.write_all(&bytes[..boundary]).await.unwrap();
            let mut reader = FrameReader::default();
            let mut pending = Box::pin(reader.read(&mut receiver));
            std::future::poll_fn(|context| {
                assert!(matches!(pending.as_mut().poll(context), Poll::Pending));
                Poll::Ready(())
            })
            .await;
            drop(pending);
            assert_eq!(reader.header_read + reader.payload_read, boundary);
            sender.write_all(&bytes[boundary..]).await.unwrap();
            match reader.read(&mut receiver).await.unwrap() {
                Frame::Packet(packet) => assert_eq!(packet, bytes[8..]),
                _ => panic!("Wrong resumed frame"),
            }
        }
    })
    .await;
}

#[tokio::test]
async fn cancelled_partial_write_cannot_be_replaced_or_replayed() {
    bounded(async {
        let original = Frame::Packet(packet([10, 44, 0, 2], [1, 1, 1, 1]));
        let expected = original.encode().unwrap();
        let (mut sender, mut receiver) = tokio::io::duplex(3);
        let mut writer = FrameWriter::default();
        writer.enqueue(original).unwrap();
        let mut pending = Box::pin(writer.flush(&mut sender));
        std::future::poll_fn(|context| {
            assert!(matches!(pending.as_mut().poll(context), Poll::Pending));
            Poll::Ready(())
        })
        .await;
        drop(pending);
        assert!(writer.offset > 0 && writer.offset < expected.len());
        assert_eq!(
            writer.enqueue(Frame::Suspend).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut received = vec![0; expected.len()];
        let (written, read) = tokio::join!(
            writer.flush(&mut sender),
            receiver.read_exact(&mut received)
        );
        written.unwrap();
        read.unwrap();
        assert_eq!(received, expected);
        assert!(writer.idle());
        writer.enqueue(Frame::Suspend).unwrap();
        let mut suspend = [0; 8];
        let (written, read) =
            tokio::join!(writer.flush(&mut sender), receiver.read_exact(&mut suspend));
        written.unwrap();
        read.unwrap();
        assert_eq!(&suspend, b"CVIP\x01\x02\x00\x00");
    })
    .await;
}

#[tokio::test]
async fn oversized_header_is_rejected_before_payload_allocation() {
    bounded(async {
        let (mut sender, mut receiver) = tokio::io::duplex(16);
        sender.write_all(b"CVIP\x01\x00\xff\xff").await.unwrap();
        let mut reader = FrameReader::default();
        assert!(reader.read(&mut receiver).await.is_err());
        assert!(reader.payload.is_empty());
        assert!(reader.failed);
    })
    .await;
}

#[tokio::test]
async fn eof_inside_frame_is_permanent_and_never_a_cleanup_receipt() {
    bounded(async {
        let (mut sender, mut receiver) = tokio::io::duplex(16);
        sender.write_all(b"CVIP\x01\x01\x00\x04{").await.unwrap();
        sender.shutdown().await.unwrap();
        let mut reader = FrameReader::default();
        assert_eq!(
            reader.read(&mut receiver).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(reader.failed);
        assert!(reader.read(&mut receiver).await.is_err());
    })
    .await;
}

fn dual_stack_policy() -> PacketPolicy {
    let mut config = policy().configuration;
    config.network.ipv6 = Some("fd44::2".parse().unwrap());
    config.network.mtu = 1500;
    PacketPolicy::new(config).unwrap()
}
fn client_ipv6_packet(source: &str, destination: &str, size: usize) -> Vec<u8> {
    let mut packet = vec![0; size];
    packet[0] = 0x60;
    packet[6] = 17;
    packet[7] = 64;
    packet[4..6].copy_from_slice(&((size - 40) as u16).to_be_bytes());
    packet[8..24].copy_from_slice(&source.parse::<std::net::Ipv6Addr>().unwrap().octets());
    packet[24..40].copy_from_slice(&destination.parse::<std::net::Ipv6Addr>().unwrap().octets());
    packet[44..46].copy_from_slice(&((size - 40) as u16).to_be_bytes());
    packet[47] = 1;
    packet
}
#[test]
fn ipv6_client_lane_keeps_exact_directions_and_scoped_router_ptb() {
    let policy = dual_stack_policy();
    let outgoing = client_ipv6_packet("fd44::2", "2606:4700:4700::1111", 1400);
    assert!(policy.validate(&outgoing, true).is_ok());
    let reply = client_ipv6_packet("2606:4700:4700::1111", "fd44::2", 48);
    assert!(policy.validate(&reply, false).is_ok());
    assert!(policy.validate(&reply, true).is_err());
    assert!(
        policy
            .validate(
                &client_ipv6_packet("fd44::3", "2606:4700:4700::1111", 48),
                true
            )
            .is_err()
    );
    assert!(
        policy
            .validate(&client_ipv6_packet("fd45::1", "fd44::2", 48), false)
            .is_err()
    );
    let mut control = client_ipv6_packet("fe80::1", "fd44::2", 112);
    control[6] = 58;
    control[40] = 2;
    control[41] = 0;
    control[44..48].copy_from_slice(&1280u32.to_be_bytes());
    control[48..].copy_from_slice(&outgoing[..64]);
    assert!(policy.validate(&control, false).is_ok());
    control[48 + 23] ^= 1;
    assert!(policy.validate(&control, false).is_err());
    control[48 + 23] ^= 1;
    control[48 + 6] = 44;
    assert!(policy.validate(&control, false).is_err());
    // Adding negotiated IPv6 must not widen the pre-existing IPv4 return policy.
    assert!(
        policy
            .validate(&packet([192, 168, 1, 1], [10, 44, 0, 2]), false)
            .is_err()
    );
}
