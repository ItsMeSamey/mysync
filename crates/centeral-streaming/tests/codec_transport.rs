#![cfg(all(feature = "transport", feature = "portable-codec"))]
#![forbid(unsafe_code)]

use centeral_streaming::portable_codec::{
    Config, DecodeLimits, EncodedAccessUnit, PackedFrame, PixelFormat, PortableDecoder,
    PortableEncoder, RgbaFrame,
};
use centeral_streaming::transport::{
    SubmitResult, TransportConfig, TransportSession, TransportState, start_host, start_viewer,
};
use centeral_streaming::types::{EncodedFrame, StreamBinding};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const FLOW_TIMEOUT: Duration = Duration::from_secs(12);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

// This exercises actual codec and UDP media together. It does not capture a
// desktop, inject native input, or measure display/glass-to-glass latency.
#[tokio::test]
async fn real_codec_recovers_over_owned_udp_after_oversized_access_unit() -> Result<(), String> {
    let mut encoder = PortableEncoder::new(Config {
        width: WIDTH,
        height: HEIGHT,
        max_fps: 30,
        bitrate: 1_000_000,
    })
    .map_err(|error| format!("create encoder: {error}"))?;
    let bootstrap = encode(&mut encoder, &pixels(false), 0)?;
    require(
        bootstrap.keyframe,
        "first encoded picture is not a recovery IDR",
    )?;
    let profile_level = actual_profile_level(&bootstrap.bytes)?;
    let host_binding = StreamBinding {
        local_account: "codec-loopback-host".into(),
        remote_account: "codec-loopback-viewer".into(),
        session_id: "codec-loopback-recovery".into(),
        generation: 1,
    };
    let viewer_binding = StreamBinding {
        local_account: host_binding.remote_account.clone(),
        remote_account: host_binding.local_account.clone(),
        ..host_binding.clone()
    };
    let config = |peer_routes| TransportConfig {
        bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        peer_routes,
        h264_profile_level_id: profile_level,
        initial_bitrate_bps: 1_000_000,
    };
    let (mut host, offer) = start_host(host_binding.clone(), config(Vec::new())).await?;
    let viewer_start = start_viewer(
        viewer_binding.clone(),
        config(vec![offer.local_candidate]),
        &offer.sdp,
    )
    .await;
    let (mut viewer, answer) = match viewer_start {
        Ok(started) => started,
        Err(error) => {
            let cleanup = stop(&mut host, "host").await;
            return combine(Err(format!("start viewer: {error}")), [cleanup]);
        }
    };

    let flow = tokio::time::timeout(FLOW_TIMEOUT, async {
        host.apply_answer(&host_binding, &answer.sdp, vec![answer.local_candidate])
            .await?;
        ready(&host).await?;
        ready(&viewer).await?;
        let mut decoder = PortableDecoder::new(DecodeLimits {
            max_width: WIDTH,
            max_height: HEIGHT,
            max_access_unit_bytes: 2 * 1024 * 1024,
        })
        .map_err(|error| format!("create decoder: {error}"))?;
        // The bootstrap establishes codec parameters only. A fresh IDR after
        // negotiation avoids sending a capture that aged during the handshake.
        encoder.request_keyframe();
        let first = encode(&mut encoder, &pixels(false), 9_000)?;
        require(
            first.keyframe,
            "fresh startup picture is not a recovery IDR",
        )?;
        let first_times = (first.captured_at, first.encoded_at);
        send(&host, &host_binding, first)?;
        let first_received = viewer
            .next_frame()
            .await?
            .ok_or("viewer closed before first picture")?;
        require(
            first_received.binding == viewer_binding,
            "received first picture has the wrong local session binding",
        )?;
        require(
            first_received.keyframe && first_received.reset_decoder,
            "initial recovery flags were not retained",
        )?;
        let first_picture = decoder
            .decode(
                &first_received.bytes,
                first_received.pts90k,
                !first_received.reset_decoder,
            )
            .map_err(|error| format!("decode first received picture: {error}"))?
            .frame
            .ok_or("first received recovery access unit produced no picture")?;
        let first_decoded_at = Instant::now();
        check_picture(&first_picture, false)?;
        report_pipeline_sample(
            "initial_idr",
            first_times,
            first_received.received_at,
            first_decoded_at,
            &host,
            1,
        );

        // Padding is deliberately a size-boundary fixture, not a claim that the
        // encoder produced a valid 2 MiB picture. The transport must invalidate
        // its reference chain before a subsequent real delta can be admitted.
        let mut oversized = first_received.bytes.to_vec();
        oversized.resize(2 * 1024 * 1024 + 1, 0);
        let now = Instant::now();
        let rejected = host.submit_h264(
            &host_binding,
            EncodedFrame {
                binding: host_binding.clone(),
                bytes: oversized.into(),
                pts90k: 10_000,
                keyframe: true,
                captured_at: now,
                encoded_at: now,
            },
        );
        require(
            rejected.is_err(),
            "transport admitted an access unit above 2 MiB",
        )?;
        let mut delta = None;
        for index in 1..=4 {
            let mut changed_pixels = pixels(false);
            for y in 12..20 {
                for x in 8..16 {
                    changed_pixels[((y * WIDTH + x) * 4 + 1) as usize] = 35 + index * 8;
                }
            }
            let output = encoder
                .encode(
                    PackedFrame {
                        width: WIDTH,
                        height: HEIGHT,
                        format: PixelFormat::Rgba,
                        bytes: &changed_pixels,
                        captured_at: Instant::now(),
                    },
                    9_000 + u64::from(index) * 3_000,
                )
                .map_err(|error| format!("encode changed delta fixture: {error}"))?;
            if let Some(frame) = output.filter(|frame| !frame.keyframe) {
                delta = Some(frame);
                break;
            }
        }
        let delta =
            delta.ok_or("fixture encoder did not emit a delta within four changed pictures")?;
        let delta_result = host.submit_h264(
            &host_binding,
            EncodedFrame {
                binding: host_binding.clone(),
                bytes: delta.bytes,
                pts90k: delta.pts90k,
                keyframe: delta.keyframe,
                captured_at: delta.captured_at,
                encoded_at: delta.encoded_at,
            },
        )?;
        require(
            delta_result == SubmitResult::NeedKeyframe,
            "transport retained a delta chain after an oversized access unit",
        )?;

        // A renderer reset also requires recovery. The fixture supplies a fresh
        // IDR directly; this test does not assert PLI delivery or its ordering.
        decoder.discontinuity();
        require(
            decoder.take_keyframe_request(),
            "decoder did not request recovery",
        )?;
        encoder.request_keyframe();
        let recovery = encode(&mut encoder, &pixels(true), 30_000)?;
        require(
            recovery.keyframe,
            "encoder did not produce the requested recovery IDR",
        )?;
        let recovery_times = (recovery.captured_at, recovery.encoded_at);
        send(&host, &host_binding, recovery)?;
        let received = viewer
            .next_frame()
            .await?
            .ok_or("viewer closed before recovery picture")?;
        require(
            received.binding == viewer_binding,
            "recovery binding changed",
        )?;
        require(received.keyframe, "recovery IDR flag was lost")?;
        require(
            received.pts90k > first_received.pts90k,
            "recovery media timestamp did not advance",
        )?;
        let picture = decoder
            .decode(&received.bytes, received.pts90k, !received.reset_decoder)
            .map_err(|error| format!("decode recovered picture: {error}"))?
            .frame
            .ok_or("received recovery access unit produced no picture")?;
        let recovery_decoded_at = Instant::now();
        check_picture(&picture, true)?;
        report_pipeline_sample(
            "recovery_idr",
            recovery_times,
            received.received_at,
            recovery_decoded_at,
            &host,
            2,
        );
        require(
            !decoder.take_keyframe_request(),
            "decoder still requests recovery after a valid new picture",
        )?;
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "codec/owned-UDP/recovery flow timed out".to_string())
    .and_then(|result| result);

    // No assertion or early return above bypasses cleanup after both tasks exist.
    // A timeout remains a test failure; it is never recorded as a joined owner.
    let (viewer_stop, host_stop) =
        tokio::join!(stop(&mut viewer, "viewer"), stop(&mut host, "host"));
    combine(flow, [viewer_stop, host_stop])
}

// Two diagnostic samples from one process and a synthetic 64x48 fixture. These
// exclude native capture and presentation, and define no performance threshold.
fn report_pipeline_sample(
    stage: &str,
    (captured_at, encoded_at): (Instant, Instant),
    received_at: Instant,
    decoded_at: Instant,
    host: &TransportSession,
    expected_sent_frames: u64,
) {
    let micros = |end: Instant, start: Instant| {
        end.checked_duration_since(start)
            .and_then(|duration| u64::try_from(duration.as_micros()).ok())
    };
    let feedback = host.encoder_feedback();
    let feedback = feedback.borrow();
    let queue_matches_frame = feedback.sent_frames == expected_sent_frames;
    let queue_us = feedback
        .last_send_queue_age
        .filter(|_| queue_matches_frame)
        .and_then(|duration| u64::try_from(duration.as_micros()).ok());
    println!(
        "OWNED_CODEC_PIPELINE_SAMPLE {}",
        serde_json::json!({
            "scope": "same_process_synthetic_rgba_owned_udp_decode",
            "stage": stage,
            "width": WIDTH,
            "height": HEIGHT,
            "capture_observation_to_encode_us": micros(encoded_at, captured_at),
            "encode_to_receiver_us": micros(received_at, encoded_at),
            "receiver_to_decode_complete_us": micros(decoded_at, received_at),
            "capture_observation_to_decode_complete_us": micros(decoded_at, captured_at),
            "send_queue_residence_us": queue_us,
            "send_queue_sample_matches_frame": queue_matches_frame,
            "performance_acceptance": false,
            "native_capture_or_presentation": false,
        })
    );
}

fn pixels(recovery: bool) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for _y in 0..HEIGHT {
        for x in 0..WIDTH {
            let red = (x < WIDTH / 2) != recovery;
            rgba.extend_from_slice(if red {
                &[220, 35, 20, 255]
            } else {
                &[20, 35, 220, 255]
            });
        }
    }
    rgba
}

fn encode(
    encoder: &mut PortableEncoder,
    bytes: &[u8],
    pts90k: u64,
) -> Result<EncodedAccessUnit, String> {
    encoder
        .encode(
            PackedFrame {
                width: WIDTH,
                height: HEIGHT,
                format: PixelFormat::Rgba,
                bytes,
                captured_at: Instant::now(),
            },
            pts90k,
        )
        .map_err(|error| format!("encode fixture: {error}"))?
        .ok_or_else(|| "encoder unexpectedly skipped recovery fixture".to_string())
}

fn actual_profile_level(bytes: &[u8]) -> Result<u32, String> {
    for nal in openh264::nal_units(bytes) {
        let body = nal
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| nal.strip_prefix(&[0, 0, 1]));
        if let Some([header, profile, constraints, level, ..]) = body
            && header & 0x1f == 7
        {
            return Ok((u32::from(*profile) << 16)
                | (u32::from(*constraints) << 8)
                | u32::from(*level));
        }
    }
    Err("actual encoder output did not contain a complete SPS profile/level".into())
}

async fn ready(session: &TransportSession) -> Result<(), String> {
    let mut feedback = session.encoder_feedback();
    while !feedback.borrow().control_ready {
        feedback
            .changed()
            .await
            .map_err(|_| "transport closed before control readiness")?;
    }
    require(
        matches!(*session.state().borrow(), TransportState::Connected),
        "control became ready without a connected transport",
    )
}

fn send(
    session: &TransportSession,
    binding: &StreamBinding,
    unit: EncodedAccessUnit,
) -> Result<(), String> {
    let result = session.submit_h264(
        binding,
        EncodedFrame {
            binding: binding.clone(),
            bytes: unit.bytes,
            pts90k: unit.pts90k,
            keyframe: unit.keyframe,
            captured_at: unit.captured_at,
            encoded_at: unit.encoded_at,
        },
    )?;
    require(
        result == SubmitResult::Queued,
        "actual encoded IDR was not queued",
    )
}

fn check_picture(frame: &RgbaFrame, recovery: bool) -> Result<(), String> {
    require(
        (frame.width, frame.height, frame.bytes.len())
            == (WIDTH, HEIGHT, (WIDTH * HEIGHT * 4) as usize),
        "decoded image dimensions or packed RGBA length changed",
    )?;
    for x in [WIDTH / 4, 3 * WIDTH / 4] {
        let offset = ((HEIGHT / 2 * WIDTH + x) * 4) as usize;
        let rgb = &frame.bytes[offset..offset + 3];
        let red = (x < WIDTH / 2) != recovery;
        let (dominant, other) = if red {
            (rgb[0], rgb[2])
        } else {
            (rgb[2], rgb[0])
        };
        require(
            dominant > other.saturating_add(100) && dominant > rgb[1].saturating_add(100),
            "decoded color bars are stale, channel-swapped, or badly corrupted",
        )?;
    }
    Ok(())
}

async fn stop(session: &mut TransportSession, label: &str) -> Result<(), String> {
    tokio::time::timeout(STOP_TIMEOUT, session.stop())
        .await
        .map_err(|_| format!("{label} cleanup timed out; worker join is unconfirmed"))?
        .map_err(|error| format!("{label} cleanup: {error}"))?;
    require(
        matches!(*session.state().borrow(), TransportState::Closed),
        &format!("{label} joined without a closed state"),
    )
}

fn require(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned())
    }
}

fn combine<const N: usize>(
    flow: Result<(), String>,
    cleanup: [Result<(), String>; N],
) -> Result<(), String> {
    let errors: Vec<String> = std::iter::once(flow)
        .chain(cleanup)
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}
