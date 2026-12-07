//! Protocol reducer tests only; synthetic receipts never prove a native writer or route.
use super::super::spec::{FAMILY, Fields, MTU};
use super::*;
use centeral_sdk::subnet::Ipv4Prefix;
use std::net::Ipv4Addr;

fn ip(value: &str) -> Ipv4Addr {
    value.parse().unwrap()
}
fn spec(role: Role) -> Spec {
    Spec::new(Fields {
        family: FAMILY.into(),
        allocation: [1; 16],
        role,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-session".into(),
        generation: 1,
        local_address: ip(if role == Role::Consumer {
            "100.64.1.1"
        } else {
            "100.64.1.2"
        }),
        consumer_address: ip("100.64.1.1"),
        prefix: Ipv4Prefix::new(ip("192.168.40.0"), 24).unwrap(),
        mtu: MTU,
        grant_revision: 2,
        publication_revision: 3,
        expires_at_ms: 10_000,
        underlays: vec!["192.0.2.1".parse().unwrap()],
    })
    .unwrap()
}
fn packet(outbound: bool) -> Vec<u8> {
    let (source, destination) = if outbound {
        (ip("100.64.1.1"), ip("192.168.40.7"))
    } else {
        (ip("192.168.40.7"), ip("100.64.1.1"))
    };
    let mut value = vec![0; 20];
    value[0] = 0x45;
    value[2..4].copy_from_slice(&20u16.to_be_bytes());
    value[8] = 64;
    value[9] = 17;
    value[12..16].copy_from_slice(&source.octets());
    value[16..20].copy_from_slice(&destination.octets());
    let mut sum = value[..20]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u32, |sum, pair| {
            sum + u32::from(u16::from_be_bytes([pair[0], pair[1]]))
        });
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    value[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    value
}
fn prepared(role: Role) -> ProviderActor {
    let mut actor = ProviderActor::new(spec(role), 123).unwrap();
    assert_eq!(
        actor.observe(Frame::Started { provider_pid: 123 }).unwrap(),
        Event::None
    );
    assert!(matches!(actor.outgoing(), Some(Frame::Open { .. })));
    actor.local_frame_flushed().unwrap();
    assert!(matches!(
        actor
            .observe(Frame::Prepared {
                binding: actor.binding.clone(),
                ifindex: 30,
                ifname: "tun30".into()
            })
            .unwrap(),
        Event::PreparedNeedsVerification(_)
    ));
    actor
}
fn enabled(role: Role) -> ProviderActor {
    let mut actor = prepared(role);
    actor.enable_after_verification(1).unwrap();
    actor.local_frame_flushed().unwrap();
    assert_eq!(
        actor
            .observe(Frame::Enabled {
                binding: actor.binding.clone()
            })
            .unwrap(),
        Event::EnabledClaim
    );
    actor
}
fn written(actor: &ProviderActor, id: u64, bytes: u16) -> Frame {
    Frame::Written {
        binding: actor.binding.clone(),
        id,
        bytes,
    }
}

#[test]
fn stop_before_start_never_publishes_open_and_requires_original_exit() {
    let mut actor = ProviderActor::new(spec(Role::Consumer), 123).unwrap();
    actor.request_stop();
    actor.observe(Frame::Started { provider_pid: 123 }).unwrap();
    assert!(actor.outgoing().is_none());
    assert!(!actor.helper_closure_observed());
    actor.original_child_exited();
    assert!(actor.helper_closure_observed());
    assert!(actor.enable_after_verification(1).is_err());
}
#[test]
fn changed_pid_binding_and_unflushed_enable_close_admission() {
    let mut actor = ProviderActor::new(spec(Role::Consumer), 123).unwrap();
    assert!(actor.observe(Frame::Started { provider_pid: 124 }).is_err());
    assert!(actor.stopping());
    assert!(actor.outgoing().is_none());
    let mut actor = prepared(Role::Consumer);
    let mut stale = actor.binding.clone();
    stale.generation += 1;
    assert!(actor.observe(Frame::Enabled { binding: stale }).is_err());
    assert!(actor.stopping());
    let mut actor = prepared(Role::Consumer);
    actor.enable_after_verification(1).unwrap();
    assert!(
        actor
            .observe(Frame::Enabled {
                binding: actor.binding.clone()
            })
            .is_err()
    );
    assert!(actor.stopping());
}
#[test]
fn write_poll_retains_one_frame_and_receipt_until_exact_ledger_settlement() {
    let mut actor = enabled(Role::Router);
    assert!(actor.queue_write(1, packet(true), 1).unwrap());
    let original = actor.outgoing().unwrap().clone();
    assert!(!actor.queue_write(1, packet(true), 1).unwrap());
    assert_eq!(actor.outgoing(), Some(&original));
    assert!(actor.queue_write(2, packet(true), 1).is_err());
    actor.local_frame_flushed().unwrap();
    let receipt = written(&actor, 1, 20);
    assert_eq!(
        actor.observe(receipt.clone()).unwrap(),
        Event::Settled {
            id: 1,
            outcome: Settlement::Written
        }
    );
    assert_eq!(actor.pending_write(), Some(1));
    assert_eq!(actor.pending_settlement(), Some((1, Settlement::Written)));
    // A lost event/callback can recover the retained ACK without publishing the packet again.
    assert!(matches!(
        actor.observe(receipt.clone()).unwrap(),
        Event::Settled { .. }
    ));
    assert!(
        actor
            .settlement_applied(1, Settlement::NotAttempted)
            .is_err()
    );
    actor.settlement_applied(1, Settlement::Written).unwrap();
    actor.settlement_applied(1, Settlement::Written).unwrap();
    assert!(actor.queue_write(2, packet(true), 2).unwrap());
    assert_eq!(actor.observe(receipt).unwrap(), Event::None);
    assert_eq!(actor.pending_write(), Some(2));
    assert!(actor.observe(written(&actor, 1, 21)).is_err());
    assert_eq!(actor.pending_write(), Some(2));
    assert!(actor.queue_write(1, packet(true), 2).is_err());
}
#[test]
fn ack_before_flush_or_wrong_length_never_settles_original_write() {
    for flush in [false, true] {
        let mut actor = enabled(Role::Consumer);
        actor.queue_write(1, packet(false), 1).unwrap();
        if flush {
            actor.local_frame_flushed().unwrap();
        }
        assert!(
            actor
                .observe(written(&actor, 1, if flush { 21 } else { 20 }))
                .is_err()
        );
        assert!(actor.stopping());
        assert_eq!(actor.pending_write(), Some(1));
        assert_eq!(actor.pending_settlement(), None);
    }
}
#[test]
fn unknown_write_and_writer_closure_do_not_manufacture_delivery_or_cleanup() {
    let mut actor = enabled(Role::Router);
    actor.queue_write(1, packet(true), 1).unwrap();
    actor.local_frame_flushed().unwrap();
    actor
        .observe(Frame::Failed {
            binding: actor.binding.clone(),
            code: Failure::NativeWriteUnknown,
        })
        .unwrap();
    assert_eq!(actor.pending_settlement(), None);
    assert_eq!(actor.pending_write(), Some(1));
    assert_eq!(
        actor
            .observe(Frame::WriterClosed {
                binding: actor.binding.clone()
            })
            .unwrap(),
        Event::WriterClosedClaim
    );
    assert!(actor.observe(written(&actor, 1, 20)).is_err());
    assert!(!actor.helper_closure_observed());
    actor
        .observe(Frame::ResourcesClosed {
            binding: actor.binding.clone(),
        })
        .unwrap();
    assert!(!actor.helper_closure_observed());
    actor.original_child_exited();
    assert!(actor.helper_closure_observed());
    // Separate native Cleanup must still settle this unknown write after actual join.
    assert_eq!(actor.pending_write(), Some(1));
    assert_eq!(actor.pending_settlement(), None);
}
#[test]
fn stop_preserves_partial_frame_and_late_enable_cannot_reopen() {
    let mut actor = prepared(Role::Consumer);
    actor.enable_after_verification(1).unwrap();
    let original = actor.outgoing().unwrap().clone();
    actor.request_stop();
    assert_eq!(actor.outgoing(), Some(&original));
    actor.local_frame_flushed().unwrap();
    assert!(matches!(actor.outgoing(), Some(Frame::Stop { .. })));
    assert_eq!(
        actor
            .observe(Frame::Enabled {
                binding: actor.binding.clone()
            })
            .unwrap(),
        Event::None
    );
    assert!(actor.queue_write(1, packet(false), 1).is_err());
    actor.local_frame_flushed().unwrap();
    actor.request_stop();
    assert!(actor.outgoing().is_none());
}
#[test]
fn explicit_not_attempted_is_retained_and_exit_alone_is_not_resource_cleanup() {
    let mut actor = enabled(Role::Consumer);
    actor.queue_write(1, packet(false), 1).unwrap();
    actor.local_frame_flushed().unwrap();
    actor
        .observe(Frame::NotAttempted {
            binding: actor.binding.clone(),
            id: 1,
        })
        .unwrap();
    assert_eq!(
        actor.pending_settlement(),
        Some((1, Settlement::NotAttempted))
    );
    actor
        .settlement_applied(1, Settlement::NotAttempted)
        .unwrap();
    actor.original_child_exited();
    assert!(!actor.helper_closure_observed());
    actor
        .observe(Frame::WriterClosed {
            binding: actor.binding.clone(),
        })
        .unwrap();
    assert!(!actor.helper_closure_observed());
    actor
        .observe(Frame::ResourcesClosed {
            binding: actor.binding.clone(),
        })
        .unwrap();
    assert!(actor.helper_closure_observed());
}
#[test]
fn incoming_packet_direction_and_identity_are_checked_and_debug_is_redacted() {
    for role in [Role::Consumer, Role::Router] {
        let mut actor = enabled(role);
        let frame = Frame::PacketFromTun {
            binding: actor.binding.clone(),
            id: 1,
            bytes: packet(role == Role::Consumer),
        };
        assert_eq!(format!("{frame:?}"), "PacketFromTun");
        let event = actor.observe(frame.clone()).unwrap();
        assert_eq!(format!("{event:?}"), "Packet");
        assert!(matches!(event, Event::Packet { id: 1, .. }));
        assert!(actor.observe(frame).is_err());
        let mut actor = enabled(role);
        assert!(
            actor
                .observe(Frame::PacketFromTun {
                    binding: actor.binding.clone(),
                    id: 1,
                    bytes: packet(role != Role::Consumer)
                })
                .is_err()
        );
    }
}
#[test]
fn expired_agreement_blocks_enable_and_new_writes_without_changing_pending_data() {
    let mut actor = prepared(Role::Consumer);
    assert!(actor.enable_after_verification(10_000).is_err());
    assert!(actor.outgoing().is_none());
    let mut actor = enabled(Role::Consumer);
    actor.queue_write(1, packet(false), 9_999).unwrap();
    let original = actor.outgoing().unwrap().clone();
    assert!(actor.queue_write(2, packet(false), 10_000).is_err());
    assert_eq!(actor.outgoing(), Some(&original));
    assert_eq!(actor.pending_write(), Some(1));
}

#[test]
fn original_exit_before_buffered_ack_and_closure_still_reconciles_without_admission() {
    let mut actor = enabled(Role::Router);
    actor.queue_write(1, packet(true), 1).unwrap();
    actor.local_frame_flushed().unwrap();
    actor.original_child_exited();
    assert!(actor.stopping());
    assert!(!actor.helper_closure_observed());
    assert!(actor.queue_write(2, packet(true), 1).is_err());
    // A preceding buffered packet is validated then discarded, not delivered after Stop.
    assert_eq!(
        actor
            .observe(Frame::PacketFromTun {
                binding: actor.binding.clone(),
                id: 1,
                bytes: packet(false)
            })
            .unwrap(),
        Event::None
    );
    actor.observe(written(&actor, 1, 20)).unwrap();
    assert_eq!(actor.pending_settlement(), Some((1, Settlement::Written)));
    actor
        .observe(Frame::WriterClosed {
            binding: actor.binding.clone(),
        })
        .unwrap();
    actor
        .observe(Frame::ResourcesClosed {
            binding: actor.binding.clone(),
        })
        .unwrap();
    assert!(actor.helper_closure_observed());
    // Process/resource closure does not erase the retained native ledger settlement.
    assert_eq!(actor.pending_write(), Some(1));
    actor.settlement_applied(1, Settlement::Written).unwrap();
    assert_eq!(actor.pending_write(), None);
    assert!(actor.enable_after_verification(1).is_err());
}

#[test]
fn heartbeat_preserves_original_partial_write_and_stop_priority() {
    let mut actor = enabled(Role::Consumer);
    actor.queue_write(1, packet(false), 1).unwrap();
    let original = actor.outgoing().unwrap().clone();
    assert!(!actor.heartbeat(2).unwrap());
    assert_eq!(actor.outgoing(), Some(&original));
    actor.local_frame_flushed().unwrap();
    assert!(actor.heartbeat(3).unwrap());
    assert!(matches!(
        actor.outgoing(),
        Some(Frame::Heartbeat { sequence: 1, .. })
    ));
    assert_eq!(actor.pending_write(), Some(1));
    actor.request_stop();
    assert!(!actor.heartbeat(4).unwrap());
    actor.local_frame_flushed().unwrap();
    assert!(matches!(actor.outgoing(), Some(Frame::Stop { .. })));
    assert!(!actor.can_queue_write());
    assert!(actor.heartbeat(10_000).is_err());
}

#[test]
fn router_status_is_bound_nonterminal_and_cannot_reopen_or_settle_packets() {
    let mut actor = enabled(Role::Router);
    let binding = actor.binding.clone();
    for (sequence, status) in [
        (1, RouterStatus::Observed { recorded: 1024 }),
        (2, RouterStatus::ObservationUnavailable),
        (3, RouterStatus::Observed { recorded: 7 }),
    ] {
        let frame = Frame::RouterStatus {
            binding: binding.clone(),
            sequence,
            status,
        };
        let bytes = frame.encode(Side::Helper).unwrap();
        assert!(!bytes.is_empty());
        assert_eq!(
            actor.observe(frame.clone()).unwrap(),
            Event::RouterStatus(status)
        );
        assert!(actor.can_queue_write() && !actor.stopping());
        assert_eq!(actor.observe(frame).unwrap(), Event::None);
    }
    actor.queue_write(1, packet(true), 1).unwrap();
    actor.local_frame_flushed().unwrap();
    assert_eq!(
        actor
            .observe(Frame::RouterStatus {
                binding: binding.clone(),
                sequence: 4,
                status: RouterStatus::Observed { recorded: 1024 }
            })
            .unwrap(),
        Event::RouterStatus(RouterStatus::Observed { recorded: 1024 })
    );
    assert!(!actor.can_queue_write()); // original pending packet remains unsettled
    assert!(!actor.stopping());
    assert!(
        Frame::RouterStatus {
            binding: binding.clone(),
            sequence: 5,
            status: RouterStatus::Observed { recorded: 1025 }
        }
        .validate()
        .is_err()
    );
    actor.request_stop();
    assert_eq!(
        actor
            .observe(Frame::RouterStatus {
                binding,
                sequence: 6,
                status: RouterStatus::ObservationUnavailable
            })
            .unwrap(),
        Event::None
    );
    assert!(actor.stopping());
    let mut consumer = enabled(Role::Consumer);
    assert!(
        consumer
            .observe(Frame::RouterStatus {
                binding: consumer.binding.clone(),
                sequence: 1,
                status: RouterStatus::Observed { recorded: 0 }
            })
            .is_err()
    );
}
