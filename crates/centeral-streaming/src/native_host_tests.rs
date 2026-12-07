use super::*;

use crate::capture_buffer::LatestFrames;
use crate::host_platform::FrameSource;
use crate::portable_codec::{DecodeLimits, PortableDecoder};
use crate::types::RawFrame;

const TEST_WAIT: Duration = Duration::from_secs(5);

struct TestFrames(LatestFrames);

impl FrameSource for TestFrames {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String> {
        Ok(self.0.wait_latest(timeout))
    }
}

fn encoder_start(
    frames: LatestFrames,
) -> Result<(EncoderWorker, mpsc::Receiver<EncoderOutput>), String> {
    EncoderWorker::start(Arc::new(TestFrames(frames)))
}

fn synthetic_frame(tone: u8) -> RawFrame {
    let mut pixels = vec![0_u8; 64 * 64 * 4];
    for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        pixel.copy_from_slice(&[
            tone,
            ((index % 64) * 3) as u8,
            ((index / 64) * 3) as u8,
            255,
        ]);
    }
    RawFrame {
        width: 64,
        height: 64,
        pixel_format: PixelFormat::Rgba,
        bytes: Arc::from(pixels),
        captured_at: Instant::now(),
    }
}

async fn receive_output(output: &mut mpsc::Receiver<EncoderOutput>) -> EncoderOutput {
    tokio::time::timeout(TEST_WAIT, output.recv())
        .await
        .expect("encoder output timed out")
        .expect("encoder closed before its expected output")
}

fn activate(worker: &EncoderWorker) -> Instant {
    let now = Instant::now();
    *worker.activated_at.lock().unwrap() = Some(now);
    worker.keyframe.store(true, Ordering::Release);
    worker.enabled.store(true, Ordering::Release);
    now
}

async fn stop_and_check_join(worker: &mut EncoderWorker) {
    tokio::time::timeout(TEST_WAIT, worker.join())
        .await
        .expect("encoder failed to stop and join")
        .expect("encoder worker failed");
    assert!(worker.thread.is_none());
    assert!(worker.joining.is_none());
}

#[tokio::test]
async fn actual_encoder_ready_announces_its_decodable_initial_keyframe() {
    let frames = LatestFrames::default();
    let source = synthetic_frame(80);
    let captured_at = source.captured_at;
    frames.put(source).unwrap();
    let (mut worker, mut output) = encoder_start(frames).unwrap();

    let (format, profile, first) = match receive_output(&mut output).await {
        EncoderOutput::Ready {
            format,
            profile,
            frame,
        } => (format, profile, frame),
        EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
        EncoderOutput::Frame(_) => panic!("encoder published media before its format"),
    };
    assert_eq!((format.width, format.height, format.fps), (64, 64, FPS));
    assert!(first.keyframe);
    assert_eq!(first.captured_at, captured_at);
    assert!(first.encoded_at >= first.captured_at);
    let sps = &format.sps_annex_b;
    assert!(sps.len() >= 9);
    assert_eq!(&sps[..4], &[0, 0, 0, 1]);
    assert_eq!(
        profile,
        (u32::from(sps[5]) << 16) | (u32::from(sps[6]) << 8) | u32::from(sps[7])
    );
    assert_eq!(
        profile >> 16,
        66,
        "the configured encoder must announce its actual baseline profile"
    );

    let mut decoder = PortableDecoder::new(DecodeLimits {
        max_width: 64,
        max_height: 64,
        max_access_unit_bytes: MAX_ENCODER_AU,
    })
    .unwrap();
    let decoded = decoder.decode(&first.bytes, first.pts90k, false).unwrap();
    let picture = decoded
        .frame
        .expect("the complete first IDR must decode independently");
    assert_eq!(
        (picture.width, picture.height, picture.bytes.len()),
        (64, 64, 64 * 64 * 4)
    );
    stop_and_check_join(&mut worker).await;
}

#[tokio::test]
async fn static_source_activation_and_recovery_preserve_the_actual_capture_clock() {
    let frames = LatestFrames::default();
    frames.put(synthetic_frame(10)).unwrap();
    let (mut worker, mut output) = encoder_start(frames.clone()).unwrap();
    match receive_output(&mut output).await {
        EncoderOutput::Ready { .. } => {}
        EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
        EncoderOutput::Frame(_) => panic!("encoder skipped format negotiation"),
    }

    // A damage-driven source can stay unchanged after viewer connection.
    // Keep its newest known pixels, but do not publish media during negotiation.
    let latest = synthetic_frame(40);
    let latest_at = latest.captured_at;
    frames.put(latest).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(120), output.recv())
            .await
            .is_err()
    );
    let activated_at = activate(&worker);
    assert!(latest_at < activated_at);
    let live = match receive_output(&mut output).await {
        EncoderOutput::Frame(frame) => frame,
        EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
        EncoderOutput::Ready { .. } => panic!("encoder repeated initial negotiation"),
    };
    assert!(
        live.keyframe,
        "activation needs an independent reference chain"
    );
    assert_eq!(
        live.captured_at, latest_at,
        "activation must not invent a capture time"
    );

    worker.keyframe.store(true, Ordering::Release);
    let recovery = match receive_output(&mut output).await {
        EncoderOutput::Frame(frame) => frame,
        EncoderOutput::Failed(error) => panic!("encoder recovery failed: {error}"),
        EncoderOutput::Ready { .. } => panic!("encoder repeated initial negotiation"),
    };
    assert!(recovery.keyframe);
    assert_eq!(recovery.captured_at, latest_at);
    assert!(recovery.pts90k > live.pts90k);

    let fresh = synthetic_frame(180);
    let fresh_at = fresh.captured_at;
    frames.put(fresh).unwrap();
    let fresh_live = match receive_output(&mut output).await {
        EncoderOutput::Frame(frame) => frame,
        EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
        EncoderOutput::Ready { .. } => panic!("encoder repeated initial negotiation"),
    };
    assert_eq!(fresh_live.captured_at, fresh_at);
    assert!(fresh_live.captured_at >= activated_at);
    assert!(fresh_live.pts90k > recovery.pts90k);
    stop_and_check_join(&mut worker).await;
}

#[tokio::test]
async fn lower_bandwidth_reconfigures_static_video_without_losing_the_session() {
    let frames = LatestFrames::default();
    frames.put(synthetic_frame(100)).unwrap();
    let (mut worker, mut output) = encoder_start(frames).unwrap();
    let (negotiated, initial) = match receive_output(&mut output).await {
        EncoderOutput::Ready { profile, frame, .. } => (profile, frame),
        EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
        EncoderOutput::Frame(_) => panic!("encoder skipped format negotiation"),
    };
    let mut decoder = PortableDecoder::new(DecodeLimits {
        max_width: 64,
        max_height: 64,
        max_access_unit_bytes: MAX_ENCODER_AU,
    })
    .unwrap();
    assert!(
        decoder
            .decode(&initial.bytes, initial.pts90k, false)
            .unwrap()
            .frame
            .is_some()
    );
    activate(&worker);
    match receive_output(&mut output).await {
        EncoderOutput::Frame(frame) => {
            assert!(
                decoder
                    .decode(&frame.bytes, frame.pts90k, false)
                    .unwrap()
                    .frame
                    .is_some()
            );
        }
        EncoderOutput::Failed(error) => panic!("encoder activation failed: {error}"),
        EncoderOutput::Ready { .. } => panic!("encoder repeated initial negotiation"),
    }
    worker.bitrate.store(100_000, Ordering::Release);
    let adapted = match receive_output(&mut output).await {
        EncoderOutput::Frame(frame) => frame,
        EncoderOutput::Failed(error) => panic!("bandwidth adaptation closed the session: {error}"),
        EncoderOutput::Ready { .. } => panic!("bandwidth adaptation restarted signaling"),
    };
    assert!(adapted.keyframe);
    let (_, actual) = format_from_first_access_unit(64, 64, FPS, &adapted.bytes).unwrap();
    // Baseline level 1b uses constraint_set3 in addition to level_idc; changing
    // that level bit alone does not change the baseline sub-profile.
    assert_eq!(
        actual & 0xffef00,
        negotiated & 0xffef00,
        "bandwidth adaptation changed the negotiated profile: {negotiated:06x} -> {actual:06x}"
    );
    let level_rank = |profile: u32| {
        let level = profile & 0xff;
        if level == 11 && profile & 0x1000 != 0 {
            21
        } else {
            level * 2
        }
    };
    assert!(
        level_rank(actual) <= level_rank(negotiated),
        "adapted stream exceeds its negotiated level: {negotiated:06x} -> {actual:06x}"
    );
    assert!(
        decoder
            .decode(&adapted.bytes, adapted.pts90k, false)
            .unwrap()
            .frame
            .is_some()
    );

    worker.bitrate.store(BITRATE, Ordering::Release);
    let restored = match receive_output(&mut output).await {
        EncoderOutput::Frame(frame) => frame,
        EncoderOutput::Failed(error) => panic!("restoring bandwidth closed the session: {error}"),
        EncoderOutput::Ready { .. } => panic!("restoring bandwidth restarted signaling"),
    };
    assert!(restored.keyframe);
    let (_, restored_profile) =
        format_from_first_access_unit(64, 64, FPS, &restored.bytes).unwrap();
    assert_eq!(restored_profile, negotiated);
    assert!(
        decoder
            .decode(&restored.bytes, restored.pts90k, false)
            .unwrap()
            .frame
            .is_some()
    );
    stop_and_check_join(&mut worker).await;
}

#[tokio::test]
async fn full_encoded_queue_does_not_prevent_encoder_shutdown() {
    let frames = LatestFrames::default();
    frames.put(synthetic_frame(10)).unwrap();
    let (mut worker, mut output) = encoder_start(frames.clone()).unwrap();
    match receive_output(&mut output).await {
        EncoderOutput::Ready { .. } => {}
        EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
        EncoderOutput::Frame(_) => panic!("encoder skipped format negotiation"),
    }
    activate(&worker);

    // Stop draining complete AUs and observe the queue at capacity before stop.
    // This proves shutdown with a full queue, not the third enqueue's exact state.
    let deadline = Instant::now() + TEST_WAIT;
    let mut tone = 30_u8;
    while output.len() < 2 && Instant::now() < deadline {
        worker.keyframe.store(true, Ordering::Release);
        frames.put(synthetic_frame(tone)).unwrap();
        tone = tone.wrapping_add(20);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(output.len(), 2, "the output queue never reached capacity");
    worker.keyframe.store(true, Ordering::Release);
    frames.put(synthetic_frame(220)).unwrap();
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(output.len(), 2);
    stop_and_check_join(&mut worker).await;

    // Both previously accepted access units remain ordered and intact after
    // closure; shutdown does not need the consumer to drain them first.
    let mut previous_pts = 0;
    for _ in 0..2 {
        let frame = match output.recv().await.unwrap() {
            EncoderOutput::Frame(frame) => frame,
            EncoderOutput::Failed(error) => panic!("encoder failed: {error}"),
            EncoderOutput::Ready { .. } => panic!("encoder repeated negotiation"),
        };
        assert!(frame.pts90k > previous_pts);
        assert!(!frame.bytes.is_empty());
        previous_pts = frame.pts90k;
    }
    assert!(output.recv().await.is_none());
}
