// Include as #[cfg(test)] mod tests inside helper-client.rs. Root alone executes these.
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn fixture() -> (
        HelperChannel,
        StdUnixStream,
        watch::Sender<bool>,
        local::OpenRequest,
        local::NetworkOffer,
    ) {
        let (front, peer) = StdUnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let (stop, stopped) = watch::channel(false);
        let mut channel = HelperChannel::new(front, stopped, now().unwrap() + 600).unwrap();
        channel.next_ping = Instant::now() + Duration::from_secs(60);
        let open = local::OpenRequest {
            request_nonce: [1; 16],
            access: local::Access::InternetOnly,
            mtu: 1280,
            lifetime_seconds: 600,
            ipv6: false,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        };
        let offer = local::NetworkOffer {
            request_nonce: open.request_nonce,
            lease_id: local::LeaseId([2; 16]),
            invoking_uid: 1000,
            host: Ipv4Addr::new(100, 90, 0, 1),
            client: Ipv4Addr::new(100, 90, 0, 2),
                ipv6: None,
            mtu: open.mtu,
            dns: open.dns.clone(),
            dns_service: open.dns_service.clone(),
            access: open.access,
            lifetime_seconds: 600,
        };
        (channel, peer, stop, open, offer)
    }
    fn receipt() -> local::CleanupOutcome {
        local::CleanupOutcome {
            packet_workers_joined: true,
            tun_closed: true,
            owned_firewall_removed: true,
            connected_route_absent: true,
            journal_finalized: true,
        }
    }
    fn read_frames(peer: &mut StdUnixStream) -> Vec<local::Frame> {
        let mut bytes = [0u8; 8192];
        let count = peer.read(&mut bytes).unwrap();
        let mut decoder = local::Decoder::default();
        let frames = decoder.push(&bytes[..count]).unwrap();
        assert!(
            !decoder.partial_frame(),
            "test must observe complete frames"
        );
        frames
    }

    #[tokio::test]
    async fn batched_offer_and_closed_bind_after_offer_validation_without_poisoning() {
        let (mut channel, mut peer, _stop, open, offer) = fixture();
        let mut batch = local::Frame::Helper(local::HelperControl::Offer(offer.clone()))
            .encode()
            .unwrap();
        batch.extend(
            local::Frame::Helper(local::HelperControl::Closed {
                lease_id: offer.lease_id,
                outcome: receipt(),
            })
            .encode()
            .unwrap(),
        );
        peer.write_all(&batch).unwrap();
        let (_, stopped) = watch::channel(false);
        let received = channel
            .next_control(Instant::now() + Duration::from_secs(1), &stopped)
            .await
            .unwrap();
        let local::HelperControl::Offer(received) = received else {
            panic!("expected Offer")
        };
        received.validate(&open, 1000).unwrap();
        assert!(
            channel.closed.is_none(),
            "unvalidated Offer must not authenticate a later receipt"
        );
        channel.bind_validated_offer(received.lease_id).unwrap();
        assert!(
            channel
                .closed
                .as_ref()
                .is_some_and(local::CleanupOutcome::complete)
        );
        assert!(channel.fault.is_none());
        assert!(
            channel.ensure_setup_open().is_err(),
            "a closed offered lease must never be activated"
        );
    }

    #[tokio::test]
    async fn stop_discards_unstarted_activation_but_completes_an_existing_partial_frame() {
        let (mut channel, mut peer, stop, _, offer) = fixture();
        channel.bind_validated_offer(offer.lease_id).unwrap();
        let packet = local::Frame::Packet(vec![0x45; 20]).encode().unwrap();
        // A newly registered Tokio socket has not necessarily observed write readiness.
        // Preserve the exact partial-frame setup, including the three-byte assertion.
        let written = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                channel.socket.writable().await?;
                match channel.socket.try_write(&packet[..3]) {
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    result => break result,
                }
            }
        })
        .await
        .expect("owned fixture socket must become writable before the setup deadline")
        .expect("owned fixture prefix write must succeed");
        assert_eq!(written, 3);
        channel.write = Some(WriteFrame {
            bytes: packet,
            offset: 3,
            deadline: None,
        });
        channel
            .control(local::ClientControl::Activate {
                lease_id: offer.lease_id,
            })
            .unwrap();
        stop.send_replace(true);
        channel.poll_io().unwrap();
        let frames = read_frames(&mut peer);
        assert_eq!(frames.len(), 2);
        assert!(matches!(&frames[0], local::Frame::Packet(bytes) if bytes.len() == 20));
        assert!(
            matches!(&frames[1], local::Frame::Client(local::ClientControl::Close { lease_id }) if *lease_id == offer.lease_id)
        );
        assert!(channel.closing);
        assert!(channel.write.is_none());
    }

    #[tokio::test]
    async fn stop_during_provider_wait_drives_close_without_cancelling_the_provider_result() {
        let (mut channel, mut peer, stop, _, offer) = fixture();
        channel.bind_validated_offer(offer.lease_id).unwrap();
        let stop_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            stop.send_replace(true);
        });
        let result = channel
            .during(async {
                tokio::time::sleep(Duration::from_millis(35)).await;
                7u8
            })
            .await;
        stop_task.await.unwrap();
        assert_eq!(
            result, 7,
            "an already dispatched Provider call must keep its actual outcome"
        );
        assert!(channel.closing);
        let frames = read_frames(&mut peer);
        assert!(frames.iter().any(|f| matches!(f, local::Frame::Client(local::ClientControl::Close { lease_id }) if *lease_id == offer.lease_id)));
    }

    #[tokio::test]
    async fn independent_ui_controls_remain_usable_after_a_join_waiter_is_cancelled() {
        let (stop, stopped) = watch::channel(false);
        let (retry, mut retries) = mpsc::channel(1);
        let (_published, progress) = watch::channel(HelperExitPhase::CleanupPending {
            session_confirmed: false,
            helper_confirmed: true,
            audit_confirmed: false,
        });
        let task = tokio::spawn(async move {
            retries
                .recv()
                .await
                .expect("independent Retry control remained alive");
            assert!(*stopped.borrow());
            HelperExitOutcome {
                session_id: "fixture".into(),
                terminal_error: None,
                session_cleanup_confirmed: true,
                helper_started: false,
                network_never_activated: false,
                helper_closed_receipt: None,
                helper_exit_code: None,
                child_wait_observed: false,
                audit_confirmed: true,
                denied_packets: 0,
            }
        });
        let mut owner = HelperExitOwner {
            stop,
            retry,
            progress,
            task: Some(task),
            completion: None,
        };
        let controls = owner.control_handle();
        assert!(
            tokio::time::timeout(Duration::ZERO, owner.join())
                .await
                .is_err()
        );
        assert!(!owner.is_joined());
        controls.request_stop();
        controls.request_retry_cleanup().unwrap();
        let outcome = owner.join().await.unwrap();
        assert!(outcome.clean());
        assert!(
            !outcome.child_wait_observed,
            "no child was launched by this fixture"
        );
        assert!(owner.is_joined());
    }

    #[test]
    fn denied_consent_is_quiescent_only_with_no_activation_and_actual_child_exit() {
        let mut outcome = HelperExitOutcome {
            session_id: "fixture".into(),
            terminal_error: Some("System authorization was dismissed".into()),
            session_cleanup_confirmed: true,
            helper_started: true,
            network_never_activated: true,
            helper_closed_receipt: None,
            helper_exit_code: Some(126),
            child_wait_observed: true,
            audit_confirmed: true,
            denied_packets: 0,
        };
        assert!(
            outcome.clean(),
            "failed authorization need not create fictitious network cleanup debt"
        );
        assert!(outcome.terminal_error.is_some());
        assert!(
            outcome.helper_closed_receipt.is_none(),
            "do not fabricate a helper Closed receipt"
        );
        outcome.network_never_activated = false;
        assert!(
            !outcome.clean(),
            "possibly activated leases require their real closure receipt"
        );
        outcome.network_never_activated = true;
        outcome.child_wait_observed = false;
        assert!(
            !outcome.clean(),
            "an absent or pending child is not an actual wait result"
        );
        outcome.child_wait_observed = true;
        outcome.network_never_activated = false;
        outcome.helper_closed_receipt = Some(receipt());
        outcome.helper_exit_code = Some(1);
        assert!(
            outcome.clean(),
            "an acknowledged cleanup may accompany a preserved setup failure"
        );
    }
}
