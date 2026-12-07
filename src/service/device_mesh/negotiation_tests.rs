//! Two actual state machines and wire codec; no authenticated transport or TUN claim.
use super::{Control, Local, Negotiation, SETUP_TIMEOUT};
use crate::service::device_mesh::wire;
use std::{net::Ipv4Addr, time::Instant};

fn machine(initiated_here: bool, nonce: u8, mtu: u16, now: Instant) -> Negotiation {
    let (local, remote, la, ra) = if initiated_here {
        ([2; 32], [3; 32], 2, 3)
    } else {
        ([3; 32], [2; 32], 3, 2)
    };
    Negotiation::new(
        Local {
            account: [1; 32],
            local,
            remote,
            local_address: Ipv4Addr::new(100, 64, 0, la),
            remote_address: Ipv4Addr::new(100, 64, 0, ra),
            initiated_here,
            mtu,
        },
        [nonce; 32],
        now,
    )
    .unwrap()
}
fn delivered(control: &Control) -> Control {
    let bytes = wire::control("owned.mesh", "fresh-session", control).unwrap();
    let frame = wire::decode(&bytes).unwrap();
    assert_eq!(frame.app, "owned.mesh");
    assert_eq!(frame.session, "fresh-session");
    match frame.body {
        wire::Body::Control(control) => control,
        _ => panic!("wrong frame kind"),
    }
}
#[test]
fn two_endpoint_exchange_agrees_addresses_mtu_and_requires_actual_ready_write() {
    let now = Instant::now();
    let mut a = machine(true, 4, 1280, now);
    let mut b = machine(false, 5, 1200, now);
    assert!(b.initial().is_none());
    assert!(a.ready().is_none());
    assert!(b.ready().is_none());
    let offer = a.initial().unwrap();
    let accept = b.receive(delivered(&offer), now).unwrap().unwrap();
    assert!(b.ready().is_none());
    let confirm = a.receive(delivered(&accept), now).unwrap().unwrap();
    assert!(a.ready().is_none());
    let ready = b.receive(delivered(&confirm), now).unwrap().unwrap();
    assert!(b.ready().is_none());
    b.written(&ready, now).unwrap();
    assert!(b.ready().is_some());
    assert!(a.ready().is_none());
    assert!(a.receive(delivered(&ready), now).unwrap().is_none());
    assert_eq!(a.ready(), b.ready());
    assert_eq!(a.ready().unwrap().mtu, 1200);
    assert_eq!(a.ready().unwrap().initiator_nonce, [4; 32]);
    assert_eq!(a.ready().unwrap().responder_nonce, [5; 32]);
}
#[test]
fn duplicate_controls_are_idempotent_but_changed_nonce_or_address_is_not() {
    let now = Instant::now();
    let mut a = machine(true, 4, 1280, now);
    let mut b = machine(false, 5, 1200, now);
    let offer = a.initial().unwrap();
    let accept = b.receive(delivered(&offer), now).unwrap().unwrap();
    assert_eq!(
        b.receive(delivered(&offer), now).unwrap(),
        Some(accept.clone())
    );
    let confirm = a.receive(delivered(&accept), now).unwrap().unwrap();
    assert_eq!(
        a.receive(delivered(&accept), now).unwrap(),
        Some(confirm.clone())
    );
    let ready = b.receive(delivered(&confirm), now).unwrap().unwrap();
    assert_eq!(
        b.receive(delivered(&confirm), now).unwrap(),
        Some(ready.clone())
    );
    let Control::Accept(mut changed) = accept else {
        unreachable!()
    };
    changed.responder_nonce = [8; 32];
    assert!(a.receive(Control::Accept(changed), now).is_err());
    assert!(a.ready().is_none());
    let Control::Confirm(mut changed) = confirm else {
        unreachable!()
    };
    changed.initiator_address = Ipv4Addr::new(100, 64, 9, 9);
    assert!(b.receive(Control::Confirm(changed), now).is_err());
    assert!(b.ready().is_none());
}
#[test]
fn fresh_enrollment_rejects_old_exchange_and_retries_do_not_reset_deadline() {
    let now = Instant::now();
    let mut a = machine(true, 4, 1280, now);
    let mut b = machine(false, 5, 1200, now);
    let offer = a.initial().unwrap();
    let accept = b.receive(delivered(&offer), now).unwrap().unwrap();
    let mut replacement = machine(true, 9, 1280, now);
    replacement.initial();
    assert!(replacement.receive(delivered(&accept), now).is_err());
    assert_eq!(a.replay(), Some(offer));
    assert_eq!(a.deadline(), now + SETUP_TIMEOUT);
    assert!(a.receive(delivered(&accept), now + SETUP_TIMEOUT).is_err());
    assert!(a.ready().is_none());
}
#[test]
fn wrong_account_device_role_and_mtu_are_rejected_before_agreement() {
    let now = Instant::now();
    let mut a = machine(true, 4, 1280, now);
    let offer = a.initial().unwrap();
    for field in 0..4 {
        let Control::Offer(mut bad) = offer.clone() else {
            unreachable!()
        };
        match field {
            0 => bad.account = [9; 32],
            1 => bad.responder = [8; 32],
            2 => bad.mtu = 575,
            _ => bad.responder_nonce = [8; 32],
        }
        let mut b = machine(false, 5, 1200, now);
        assert!(b.receive(Control::Offer(bad), now).is_err());
        assert!(b.ready().is_none());
    }
    assert!(a.receive(offer, now).is_err());
}

#[test]
fn returned_data_before_ready_write_poll_is_deferred_not_local_readiness() {
    let now = Instant::now();
    let mut a = machine(true, 4, 1280, now);
    let mut b = machine(false, 5, 1200, now);
    let offer = a.initial().unwrap();
    let accept = b.receive(delivered(&offer), now).unwrap().unwrap();
    let confirm = a.receive(delivered(&accept), now).unwrap().unwrap();
    let ready = b.receive(delivered(&confirm), now).unwrap().unwrap();
    // The remote read can precede polling the sender's completion future.
    a.receive(delivered(&ready), now).unwrap();
    assert!(a.ready().is_some());
    assert!(b.ready().is_none());
    assert_eq!(b.incoming_agreement(), a.ready());
    b.written(&ready, now).unwrap();
    assert_eq!(b.ready(), a.ready());
}
#[test]
fn bounded_binary_data_preserves_nonce_payload_and_rejects_trailing_control_or_old_version() {
    let packet = vec![0x45; 1280];
    let encoded = wire::packet("owned.mesh", "fresh-session", [4; 32], [5; 32], &packet).unwrap();
    match wire::decode(&encoded).unwrap().body {
        wire::Body::Packet {
            first,
            second,
            bytes,
        } => {
            assert_eq!(first, [4; 32]);
            assert_eq!(second, [5; 32]);
            assert_eq!(bytes, packet);
        }
        _ => panic!("not data"),
    }
    assert!(
        wire::packet(
            "owned.mesh",
            "fresh-session",
            [4; 32],
            [5; 32],
            &vec![0; 1281]
        )
        .is_err()
    );
    let mut wrong = encoded;
    wrong[4] = 2;
    assert!(wire::recognized(&wrong));
    assert!(wire::decode(&wrong).is_err());
    let now = Instant::now();
    let mut a = machine(true, 4, 1280, now);
    let mut control = wire::control("owned.mesh", "fresh-session", &a.initial().unwrap()).unwrap();
    control.push(b'!');
    assert!(wire::decode(&control).is_err());
}
