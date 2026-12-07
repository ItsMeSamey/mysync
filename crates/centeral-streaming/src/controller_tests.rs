use super::*;

fn frame(pts90k: u64, keyframe: bool, reset_decoder: bool) -> ReceivedFrame {
    ReceivedFrame {
        binding: StreamBinding {
            local_account: "a".repeat(64),
            remote_account: "b".repeat(64),
            session_id: "c".repeat(64),
            generation: 7,
        },
        bytes: Arc::from([0_u8, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }]),
        pts90k,
        keyframe,
        reset_decoder,
        received_at: Instant::now(),
    }
}

#[test]
fn fresh_queue_requires_an_independently_decodable_frame() {
    let mut queue = FrameQueue::default();
    assert!(queue.push(frame(0, false, false)));
    assert!(queue.frames.is_empty());
    assert!(!queue.push(frame(3_000, true, false)));
    let admitted = queue.frames.pop_front().expect("IDR admitted");
    assert!(admitted.keyframe);
    assert!(admitted.reset_decoder);
}

#[test]
fn cleared_queue_cannot_reuse_the_previous_stream_reference_chain() {
    let mut queue = FrameQueue::default();
    assert!(!queue.push(frame(0, true, true)));
    queue.clear();
    assert!(queue.push(frame(3_000, false, false)));
    assert!(queue.frames.is_empty());
    assert!(!queue.push(frame(6_000, true, false)));
    assert!(queue.frames.front().unwrap().reset_decoder);
}

#[test]
fn compressed_overflow_drops_the_whole_chain_and_requests_recovery() {
    let mut queue = FrameQueue::default();
    assert!(!queue.push(frame(0, true, true)));
    assert!(!queue.push(frame(3_000, false, false)));
    assert!(!queue.push(frame(6_000, false, false)));
    assert_eq!(queue.frames.len(), MAX_FRAMES);
    assert!(queue.push(frame(9_000, false, false)));
    assert!(queue.frames.is_empty());
    assert!(queue.push(frame(12_000, false, false)));
    assert!(queue.frames.is_empty());
    assert!(!queue.push(frame(15_000, true, false)));
    let admitted = queue.frames.pop_front().unwrap();
    assert_eq!(admitted.pts90k, 15_000);
    assert!(admitted.reset_decoder);
}

#[test]
fn overflow_with_an_idr_recovers_without_discarding_the_new_idr() {
    let mut queue = FrameQueue::default();
    for (index, keyframe) in [true, false, false].into_iter().enumerate() {
        assert!(!queue.push(frame(index as u64 * 3_000, keyframe, index == 0)));
    }
    assert!(!queue.push(frame(9_000, true, false)));
    assert_eq!(queue.frames.len(), 1);
    assert_eq!(queue.frames.front().unwrap().pts90k, 9_000);
    assert!(queue.frames.front().unwrap().reset_decoder);
}

#[test]
fn explicit_discontinuity_does_not_admit_a_dependent_delta() {
    let mut queue = FrameQueue::default();
    assert!(!queue.push(frame(0, true, true)));
    assert!(queue.push(frame(3_000, false, true)));
    assert!(queue.frames.is_empty());
    assert!(!queue.push(frame(6_000, true, false)));
    assert!(queue.frames.front().unwrap().reset_decoder);
}

#[test]
fn oversized_au_recovery_preserves_the_compressed_queue_memory_bound() {
    let mut queue = FrameQueue::default();
    assert!(!queue.push(frame(0, true, true)));
    let mut oversized = frame(3_000, true, false);
    oversized.bytes = vec![0_u8; MAX_FRAME_BYTES + 1].into();
    assert!(queue.push(oversized));
    assert!(queue.frames.is_empty());
    assert!(queue.push(frame(6_000, false, false)));
    assert!(!queue.push(frame(9_000, true, false)));
    assert_eq!(queue.frames.len(), 1);
}

fn peer(account: &str, device: &str) -> HostPeer {
    HostPeer {
        id: peer_id(account, device),
        account_id: account.into(),
        device_id: device.into(),
        name: "Test desktop".into(),
        target: Target::AccountDevice {
            public_key: account.into(),
            device_id: device.into(),
        },
        can_host: true,
        can_control: true,
        online: true,
    }
}

#[test]
fn account_device_discovery_does_not_resolve_to_another_device() {
    let account = "a".repeat(64);
    let expected = Target::AccountDevice {
        public_key: account.clone(),
        device_id: "laptop".into(),
    };
    assert!(target_matches(
        &expected,
        &peer(&account, "laptop"),
        "local"
    ));
    assert!(!target_matches(
        &expected,
        &peer(&account, "tablet"),
        "local"
    ));
    assert!(!target_matches(
        &expected,
        &peer(&"b".repeat(64), "laptop"),
        "local"
    ));
}

#[test]
fn own_device_target_requires_both_local_account_and_selected_device() {
    let local = "a".repeat(64);
    let expected = Target::Device {
        device_id: "workstation".into(),
    };
    assert!(target_matches(
        &expected,
        &peer(&local, "workstation"),
        &local
    ));
    assert!(!target_matches(&expected, &peer(&local, "tablet"), &local));
    assert!(!target_matches(
        &expected,
        &peer(&"b".repeat(64), "workstation"),
        &local
    ));
    assert_eq!(
        target_identity(&expected, &local).unwrap(),
        (local, Some("workstation".into()))
    );
}

#[test]
fn group_target_never_silently_selects_a_desktop() {
    let group = Target::Group {
        group_id: "test-group".into(),
    };
    assert!(target_identity(&group, "local").is_err());
    assert!(!target_matches(&group, &peer("local", "device"), "local"));
}

#[test]
fn hexadecimal_account_case_matches_but_device_ids_remain_opaque() {
    let lower = "a1".repeat(32);
    let upper = lower.to_ascii_uppercase();
    let account_target = Target::Account {
        public_key: upper.clone(),
    };
    let exact_device = Target::AccountDevice {
        public_key: upper.clone(),
        device_id: "DeskTOP".into(),
    };
    assert!(target_matches(
        &account_target,
        &peer(&lower, "DeskTOP"),
        "local"
    ));
    assert!(target_matches(
        &exact_device,
        &peer(&lower, "DeskTOP"),
        "local"
    ));
    assert!(!target_matches(
        &exact_device,
        &peer(&lower, "desktop"),
        "local"
    ));
    let own = Target::Device {
        device_id: "DeskTOP".into(),
    };
    assert!(target_matches(&own, &peer(&lower, "DeskTOP"), &upper));
}

#[test]
fn delayed_pause_publication_cannot_regress_the_observed_epoch() {
    let (pause, mut observed) = watch::channel(0);
    // Two callers reserve epochs 1 and 2, then publish in the opposite order.
    publish_pause_epoch(&pause, 2);
    publish_pause_epoch(&pause, 1);
    assert_eq!(*observed.borrow_and_update(), 2);

    publish_pause_epoch(&pause, 3);
    assert_eq!(*observed.borrow_and_update(), 3);
}
