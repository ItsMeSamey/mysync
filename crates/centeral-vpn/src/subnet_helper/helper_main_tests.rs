//! Actual Driver transitions and original Unix framing; inert closed executor owns no OS resources.
use super::super::{
    channel::split_original,
    protocol::Side,
    spec::{FAMILY, Fields, MTU, Role},
};
use super::*;
use centeral_sdk::subnet::Ipv4Prefix;

fn spec() -> Spec {
    Spec::new(Fields {
        family: FAMILY.into(),
        allocation: [1; 16],
        role: Role::Consumer,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-driver-test".into(),
        generation: 6,
        local_address: "100.64.1.2".parse().unwrap(),
        consumer_address: "100.64.1.2".parse().unwrap(),
        prefix: Ipv4Prefix::new("192.168.40.0".parse().unwrap(), 24).unwrap(),
        mtu: MTU,
        grant_revision: 7,
        publication_revision: 8,
        expires_at_ms: u64::MAX,
        underlays: vec!["192.0.2.19".parse().unwrap()],
    })
    .unwrap()
}
fn fixture() -> (Driver, Reader, Writer) {
    let spec = spec();
    let (helper, provider) = tokio::net::UnixStream::pair().unwrap();
    let (reader, writer) = split_original(helper, Side::Helper);
    let (provider_reader, provider_writer) = split_original(provider, Side::Provider);
    let driver = Driver {
        binding: Binding::of(&spec),
        root: ConsumerRouteLease::closed_without_resources_for_test(spec.clone()),
        spec,
        reader,
        writer,
        root_pending: false,
        workers: None,
        quiescence: None,
        prepared: false,
        enabled: false,
        stopping: false,
        outgoing: VecDeque::new(),
        writing: false,
        final_acks: VecDeque::new(),
        writer_closed: false,
        resources_closed: false,
        pending_write: None,
        last_write: 0,
        last_packet: 0,
        heartbeat: 0,
        heard_at: Instant::now(),
        next_router_status: Instant::now(),
        router_status_sequence: 0,
        pending_router_status: None,
        status_must_yield: false,
    };
    (driver, provider_reader, provider_writer)
}
async fn receive_all(reader: &mut Reader) -> Vec<Frame> {
    timeout(Duration::from_secs(3), async {
        let mut frames = Vec::new();
        while let Some(frame) = reader.receive().await.unwrap() {
            frames.push(frame);
        }
        frames
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn late_prepare_and_enable_after_stop_never_publish_activation() {
    let (mut driver, mut reader, mut writer) = fixture();
    driver.root_pending = true;
    driver.stop();
    driver
        .root_finished(Ok(Receipt::Prepared(OwnedLinkName {
            index: 12,
            name: "tun12".into(),
        })))
        .await
        .unwrap();
    assert!(!driver.root_pending && !driver.prepared && driver.workers.is_none());
    // Even an already-prepared original operation completing late cannot reopen admission.
    driver.prepared = true;
    driver.root_pending = true;
    driver.root_finished(Ok(Receipt::Enabled)).await.unwrap();
    assert!(!driver.enabled && !driver.root_pending && driver.outgoing.is_empty());
    assert!(
        driver
            .observe(Frame::Enable {
                binding: driver.binding.clone()
            })
            .await
            .is_err()
    );
    assert!(!driver.root_pending);
    driver.cleanup().await.unwrap();
    let (published, frames) = tokio::join!(driver.publish_final(), receive_all(&mut reader));
    writer.close_channel().await.unwrap();
    published.unwrap();
    assert!(matches!(
        frames.as_slice(),
        [Frame::WriterClosed { .. }, Frame::ResourcesClosed { .. }]
    ));
}
#[tokio::test]
async fn buffered_packets_and_final_ack_do_not_discard_root_closure_receipts() {
    let (mut driver, mut reader, mut writer) = fixture();
    for id in 1..=2 {
        driver
            .queue(Frame::PacketFromTun {
                binding: driver.binding.clone(),
                id,
                bytes: vec![0; 20],
            })
            .unwrap();
    }
    driver.pending_write = Some((7, 20));
    driver
        .final_acks
        .push_back(WriteResult::Written { id: 7, bytes: 20 });
    // No Provider reader is polled while cleanup joins the real retained Close task.
    timeout(Duration::from_secs(2), driver.cleanup())
        .await
        .unwrap()
        .unwrap();
    assert!(driver.writer_closed && driver.resources_closed && driver.outgoing.len() == 2);
    let (published, frames) = tokio::join!(driver.publish_final(), receive_all(&mut reader));
    writer.close_channel().await.unwrap();
    published.unwrap();
    assert!(matches!(
        frames.as_slice(),
        [
            Frame::PacketFromTun { id: 1, .. },
            Frame::PacketFromTun { id: 2, .. },
            Frame::Written {
                id: 7,
                bytes: 20,
                ..
            },
            Frame::WriterClosed { .. },
            Frame::ResourcesClosed { .. }
        ]
    ));
    assert!(driver.final_acks.is_empty() && driver.pending_write.is_none());
}
#[tokio::test]
async fn full_output_rejection_keeps_original_ack_and_pending_write() {
    let (mut driver, mut reader, mut writer) = fixture();
    for id in 1..=OUTBOX_BOUND as u64 {
        driver
            .queue(Frame::PacketFromTun {
                binding: driver.binding.clone(),
                id,
                bytes: vec![0; 20],
            })
            .unwrap();
    }
    driver.pending_write = Some((9, 20));
    let ack = WriteResult::Written { id: 9, bytes: 20 };
    driver.final_acks.push_back(ack);
    assert!(driver.settle(ack).is_err());
    assert_eq!(driver.pending_write, Some((9, 20)));
    assert_eq!(driver.final_acks.len(), 1);
    driver.cleanup().await.unwrap();
    let (published, frames) = tokio::join!(driver.publish_final(), receive_all(&mut reader));
    writer.close_channel().await.unwrap();
    published.unwrap();
    assert_eq!(frames.len(), OUTBOX_BOUND + 3);
    assert!(matches!(
        frames[OUTBOX_BOUND],
        Frame::Written {
            id: 9,
            bytes: 20,
            ..
        }
    ));
    assert!(matches!(
        frames[OUTBOX_BOUND + 1],
        Frame::WriterClosed { .. }
    ));
    assert!(matches!(
        frames[OUTBOX_BOUND + 2],
        Frame::ResourcesClosed { .. }
    ));
}
#[tokio::test]
async fn lost_final_publication_keeps_original_frame_and_unpublished_terminal_fact() {
    let (mut driver, reader, writer) = fixture();
    drop(reader);
    drop(writer);
    driver.cleanup().await.unwrap();
    assert!(driver.publish_final().await.is_err());
    // The original Writer retains its failed partial frame. ResourcesClosed has
    // not been staged or observed, even though this inert root was already closed.
    assert!(driver.writing && driver.resources_closed);
    assert!(driver.publish_final().await.is_err());
    assert!(driver.writing && driver.resources_closed);
    assert!(matches!(driver.root.wait().await, Ok(Receipt::Closed)));
}

#[tokio::test]
async fn nonterminal_status_coalesces_without_discarding_packets_or_terminal_receipts() {
    let (mut driver, mut reader, mut writer) = fixture();
    driver.enabled = true;
    driver.pending_router_status = Some((2, RouterStatus::ObservationUnavailable));
    driver
        .queue(Frame::PacketFromTun {
            binding: driver.binding.clone(),
            id: 1,
            bytes: vec![0; 20],
        })
        .unwrap();
    driver.pending_write = Some((7, 20));
    driver
        .settle(WriteResult::Written { id: 7, bytes: 20 })
        .unwrap();
    driver.stage().unwrap();
    assert!(driver.enabled && !driver.stopping && driver.writing);
    assert_eq!(driver.outgoing.len(), 2);
    // Several newer observations can arrive during one slow flush. Only the
    // newest is retained; neither can overtake the same ordinary frame again.
    driver.pending_router_status = Some((3, RouterStatus::Observed { recorded: 1024 }));
    driver.pending_router_status = Some((4, RouterStatus::ObservationUnavailable));
    let (flushed, received) = tokio::join!(driver.writer.flush(), reader.receive());
    flushed.unwrap();
    assert!(matches!(
        received.unwrap(),
        Some(Frame::RouterStatus { sequence: 2, .. })
    ));
    driver.writing = false;
    driver.stage().unwrap();
    let (flushed, received) = tokio::join!(driver.writer.flush(), reader.receive());
    flushed.unwrap();
    assert!(matches!(
        received.unwrap(),
        Some(Frame::PacketFromTun { id: 1, .. })
    ));
    driver.writing = false;
    driver.stage().unwrap();
    driver.pending_router_status = Some((5, RouterStatus::Observed { recorded: 1024 }));
    let (flushed, received) = tokio::join!(driver.writer.flush(), reader.receive());
    flushed.unwrap();
    assert!(matches!(
        received.unwrap(),
        Some(Frame::RouterStatus { sequence: 4, .. })
    ));
    driver.writing = false;
    driver.stage().unwrap();
    let (flushed, received) = tokio::join!(driver.writer.flush(), reader.receive());
    flushed.unwrap();
    assert!(matches!(
        received.unwrap(),
        Some(Frame::Written {
            id: 7,
            bytes: 20,
            ..
        })
    ));
    driver.writing = false;
    assert!(!driver.stopping && driver.enabled && driver.outgoing.is_empty());
    driver.cleanup().await.unwrap();
    assert!(driver.pending_router_status.is_none());
    let (published, frames) = tokio::join!(driver.publish_final(), receive_all(&mut reader));
    writer.close_channel().await.unwrap();
    published.unwrap();
    assert!(matches!(
        frames.as_slice(),
        [Frame::WriterClosed { .. }, Frame::ResourcesClosed { .. }]
    ));
}

#[tokio::test]
async fn failed_router_scope_observation_keeps_write_settlement_through_cleanup() {
    let (mut driver, mut reader, mut writer) = fixture();
    let mut fields = driver.spec.fields().clone();
    fields.role = Role::Router;
    fields.local_address = "100.64.1.3".parse().unwrap();
    driver.spec = Spec::new(fields).unwrap();
    driver.binding = Binding::of(&driver.spec);
    driver.root = ConsumerRouteLease::closed_without_resources_for_test(driver.spec.clone());
    driver.prepared = true;
    driver.enabled = true;
    driver.root_pending = true;
    driver.pending_write = Some((7, 20));
    driver
        .final_acks
        .push_back(WriteResult::Written { id: 7, bytes: 20 });
    driver.pending_router_status = Some((1, RouterStatus::Observed { recorded: 8 }));
    let error = "Original router egress or local address scope changed".to_owned();
    assert_eq!(
        driver.root_finished(Err(error.clone())).await.unwrap_err(),
        error
    );
    assert!(!driver.root_pending);
    assert_eq!(driver.pending_write, Some((7, 20)));
    assert_eq!(driver.final_acks.len(), 1);
    // run() follows a failed drive with this same cleanup path. The inert
    // executor supplies no native proof, but the actual Driver retains its ACK.
    driver.cleanup().await.unwrap();
    assert!(driver.stopping && !driver.enabled && driver.pending_router_status.is_none());
    let (published, frames) = tokio::join!(driver.publish_final(), receive_all(&mut reader));
    writer.close_channel().await.unwrap();
    published.unwrap();
    assert!(matches!(
        frames.as_slice(),
        [
            Frame::Written {
                id: 7,
                bytes: 20,
                ..
            },
            Frame::WriterClosed { .. },
            Frame::ResourcesClosed { .. }
        ]
    ));
    assert!(driver.pending_write.is_none() && driver.final_acks.is_empty());
}
