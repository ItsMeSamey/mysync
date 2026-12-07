//! Original local Unix channel fixtures only; no helper, child, route or native authority.
use super::super::{
    protocol::{Binding, Frame},
    spec::{FAMILY, Fields, MTU, Role},
};
use super::*;
use centeral_sdk::subnet::Ipv4Prefix;
use std::net::Ipv4Addr;
use std::time::Duration;

fn spec() -> Spec {
    Spec::new(Fields {
        family: FAMILY.into(),
        allocation: [1; 16],
        role: Role::Router,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-session".into(),
        generation: 1,
        local_address: "100.64.1.2".parse().unwrap(),
        consumer_address: "100.64.1.1".parse().unwrap(),
        prefix: Ipv4Prefix::new("192.168.40.0".parse().unwrap(), 24).unwrap(),
        mtu: MTU,
        grant_revision: 2,
        publication_revision: 3,
        expires_at_ms: 10_000,
        underlays: vec!["192.0.2.1".parse().unwrap()],
    })
    .unwrap()
}
fn packet() -> Vec<u8> {
    let mut p = vec![0; 20];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&20u16.to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&"100.64.1.1".parse::<Ipv4Addr>().unwrap().octets());
    p[16..20].copy_from_slice(&"192.168.40.7".parse::<Ipv4Addr>().unwrap().octets());
    let mut sum = p[..20]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u32, |sum, pair| sum + u32::from(u16::from_be_bytes(*pair)));
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    p[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    p
}
async fn send(writer: &mut Writer, frame: Frame) {
    writer.begin(&frame).unwrap();
    tokio::time::timeout(Duration::from_secs(2), writer.flush())
        .await
        .unwrap()
        .unwrap();
}
async fn step(owner: &mut ChannelOwner) -> Progress {
    tokio::time::timeout(Duration::from_secs(2), owner.progress())
        .await
        .unwrap()
        .unwrap()
}
async fn receive(reader: &mut Reader) -> Frame {
    tokio::time::timeout(Duration::from_secs(2), reader.receive())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}
async fn enabled() -> (ChannelOwner, Reader, Writer, Binding) {
    let spec = spec();
    let binding = Binding::of(&spec);
    let (provider, helper) = tokio::net::UnixStream::pair().unwrap();
    let mut owner = ChannelOwner::from_verified_original(spec, 123, provider).unwrap();
    let (mut reader, mut writer) = split_original(helper, Side::Helper);
    send(&mut writer, Frame::Started { provider_pid: 123 }).await;
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::None)
    ));
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    assert!(matches!(
        receive(&mut reader).await,
        Frame::Open {
            provider_pid: 123,
            ..
        }
    ));
    send(
        &mut writer,
        Frame::Prepared {
            binding: binding.clone(),
            ifindex: 30,
            ifname: "tun30".into(),
        },
    )
    .await;
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::PreparedNeedsVerification(_))
    ));
    owner.enable_after_verification(1).unwrap();
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    assert!(matches!(receive(&mut reader).await, Frame::Enable { .. }));
    send(
        &mut writer,
        Frame::Enabled {
            binding: binding.clone(),
        },
    )
    .await;
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::EnabledClaim)
    ));
    (owner, reader, writer, binding)
}

#[tokio::test]
async fn cancelled_progress_and_repeated_poll_publish_exactly_one_original_frame() {
    let (mut owner, mut reader, mut writer, binding) = enabled().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), owner.progress())
            .await
            .is_err()
    );
    assert!(owner.queue_write(1, packet(), 1).unwrap());
    assert!(!owner.queue_write(1, packet(), 1).unwrap());
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    assert!(matches!(
        receive(&mut reader).await,
        Frame::PacketToTun { id: 1, .. }
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(1), owner.progress())
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(1), reader.receive())
            .await
            .is_err()
    );
    send(
        &mut writer,
        Frame::Written {
            binding,
            id: 1,
            bytes: 20,
        },
    )
    .await;
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::Settled { id: 1, .. })
    ));
    assert_eq!(owner.pending_settlement(), Some((1, Settlement::Written)));
    owner.settlement_applied(1, Settlement::Written).unwrap();
    owner.request_stop();
    owner.close_outgoing().await.unwrap();
    writer.close_channel().await.unwrap();
    assert!(matches!(step(&mut owner).await, Progress::ReadClosed));
    assert!(!owner.helper_closure_observed());
}
#[tokio::test]
async fn original_exit_still_drains_buffered_ack_and_terminal_frames() {
    let (mut owner, mut reader, mut writer, binding) = enabled().await;
    owner.queue_write(1, packet(), 1).unwrap();
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    receive(&mut reader).await;
    send(
        &mut writer,
        Frame::Written {
            binding: binding.clone(),
            id: 1,
            bytes: 20,
        },
    )
    .await;
    send(
        &mut writer,
        Frame::WriterClosed {
            binding: binding.clone(),
        },
    )
    .await;
    send(&mut writer, Frame::ResourcesClosed { binding }).await;
    writer.close_channel().await.unwrap();
    owner.original_child_exited();
    assert!(owner.stopping());
    assert!(!owner.helper_closure_observed());
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::Settled { .. })
    ));
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::WriterClosedClaim)
    ));
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::ResourcesClosedClaim)
    ));
    assert!(owner.helper_closure_observed());
    assert!(matches!(step(&mut owner).await, Progress::ReadClosed));
    assert_eq!(owner.pending_write(), Some(1));
    owner.settlement_applied(1, Settlement::Written).unwrap();
    owner.close_outgoing().await.unwrap();
    // No new Stop/write was staged after the original child wait.
    assert!(
        tokio::time::timeout(Duration::from_secs(2), reader.receive())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn channel_eof_and_shutdown_retain_unknown_write_without_cleanup_success() {
    let (mut owner, mut reader, mut writer, _) = enabled().await;
    owner.queue_write(1, packet(), 1).unwrap();
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    receive(&mut reader).await;
    writer.close_channel().await.unwrap();
    assert!(matches!(step(&mut owner).await, Progress::ReadClosed));
    assert!(owner.stopping());
    assert_eq!(owner.pending_write(), Some(1));
    assert_eq!(owner.pending_settlement(), None);
    assert!(owner.queue_write(2, packet(), 1).is_err());
    owner.close_outgoing().await.unwrap();
    owner.original_child_exited();
    assert!(!owner.helper_closure_observed());
    assert_eq!(owner.pending_write(), Some(1));
}

#[tokio::test]
async fn prepared_before_original_heartbeat_flush_defers_enable_without_replacing_frame() {
    let spec = spec();
    let binding = Binding::of(&spec);
    let (provider, helper) = tokio::net::UnixStream::pair().unwrap();
    let mut owner = ChannelOwner::from_verified_original(spec, 123, provider).unwrap();
    let (mut reader, mut writer) = split_original(helper, Side::Helper);
    send(&mut writer, Frame::Started { provider_pid: 123 }).await;
    assert!(matches!(
        step(&mut owner).await,
        Progress::Received(Event::None)
    ));
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    receive(&mut reader).await;
    assert!(owner.heartbeat(1).unwrap());
    owner.stage_original_frame().unwrap();
    send(
        &mut writer,
        Frame::Prepared {
            binding: binding.clone(),
            ifindex: 30,
            ifname: "tun30".into(),
        },
    )
    .await;
    // Force the legal read-first branch of progress: the actual original Reader
    // delivers Prepared while this same owner's Writer still retains Heartbeat.
    let prepared = tokio::time::timeout(Duration::from_secs(2), owner.reader.receive())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        owner.actor.observe(prepared).unwrap(),
        Event::PreparedNeedsVerification(_)
    ));
    assert!(!owner.can_queue_enable());
    assert!(owner.outgoing_queued);
    assert!(matches!(
        owner.actor.outgoing(),
        Some(Frame::Heartbeat { sequence: 1, .. })
    ));
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    assert!(matches!(
        receive(&mut reader).await,
        Frame::Heartbeat { sequence: 1, .. }
    ));
    assert!(owner.can_queue_enable());
    owner.enable_after_verification(2).unwrap();
    assert!(matches!(
        step(&mut owner).await,
        Progress::LocalFrameFlushed
    ));
    assert!(matches!(receive(&mut reader).await, Frame::Enable { .. }));
    assert!(!owner.can_queue_enable());
    owner.request_stop();
    owner.close_outgoing().await.unwrap();
    writer.close_channel().await.unwrap();
    assert!(!owner.helper_closure_observed());
}
