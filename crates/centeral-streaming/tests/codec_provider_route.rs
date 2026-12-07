#![cfg(all(feature = "provider-route", feature = "portable-codec"))]
#![forbid(unsafe_code)]

//! Real OpenH264 + WebRTC + route-owner regression with a FAKE Provider.
//! The fake directly publishes SDK events in memory. This does not exercise
//! Provider IPC, authentication, its ordered peer connection, a WAN, capture,
//! native input, or display latency. No native keys/buttons are held here.

use centeral_sdk::protocol::{Event, SessionRecord, SessionStatus, SessionTransport};
use centeral_streaming::portable_codec::{
    Config, DecodeLimits, EncodedAccessUnit, PackedFrame, PixelFormat, PortableDecoder,
    PortableEncoder, RgbaFrame,
};
use centeral_streaming::provider_route::{
    IngressResult, OwnedProviderRoute, RouteCloseReport, RouteIngress,
};
use centeral_streaming::sdk_datagram::{
    APP_ID, DatagramProvider, ProviderFuture, ROUTE_PROTOCOL, RouteBinding, SessionInitiator,
};
use centeral_streaming::transport::{
    SubmitResult, TransportConfig, TransportRouteMode, TransportSession, TransportState,
    start_host_with_provider, start_viewer_with_provider,
};
use centeral_streaming::types::{EncodedFrame, ProviderContext, StreamBinding};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const FLOW_BOUND: Duration = Duration::from_secs(15);
const STOP_BOUND: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Delivery {
    context: ProviderContext,
    ingress: RouteIngress,
}

/// No sockets or spawned workers: a fake request delivers one SDK event directly.
/// The production route owner still owns and joins its real sender/close tasks.
struct FakeProvider {
    binding: RouteBinding,
    peer: Mutex<Option<Delivery>>,
    closes: AtomicUsize,
}

impl FakeProvider {
    fn new(binding: RouteBinding) -> Self {
        Self {
            binding,
            peer: Mutex::new(None),
            closes: AtomicUsize::new(0),
        }
    }

    fn connect_peer(&self, context: ProviderContext, ingress: RouteIngress) -> Result<(), String> {
        *self
            .peer
            .lock()
            .map_err(|_| "fake Provider peer lock poisoned")? = Some(Delivery { context, ingress });
        Ok(())
    }
}

impl DatagramProvider for FakeProvider {
    fn binding(&self) -> &RouteBinding {
        &self.binding
    }

    fn send_datagram(&self, payload: Vec<u8>) -> ProviderFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let peer = self
                .peer
                .lock()
                .map_err(|_| "fake Provider peer lock poisoned")?
                .clone()
                .ok_or("fake Provider peer was not connected")?;
            match peer.ingress.event(
                &peer.context,
                &Event::SessionDatagram {
                    session_id: self.binding.provider_session_id.clone(),
                    payload,
                },
            ) {
                // Provider acceptance is not application consumption. A remote
                // app may stop or drop a packet after the Provider accepted it.
                IngressResult::Accepted | IngressResult::Dropped | IngressResult::Closed => Ok(()),
                IngressResult::ExpectedPeerClose => {
                    Err("fake Provider classified a datagram as peer session closure".into())
                }
                IngressResult::Unrelated | IngressResult::StaleContext => {
                    Err("fake Provider delivered to the wrong route binding".into())
                }
            }
        })
    }

    fn close(&self) -> ProviderFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[tokio::test]
async fn real_codec_and_ordered_control_cross_fake_provider_route() -> Result<(), String> {
    let mut encoder = PortableEncoder::new(Config {
        width: WIDTH,
        height: HEIGHT,
        max_fps: 30,
        bitrate: 1_000_000,
    })
    .map_err(|error| format!("create encoder: {error}"))?;
    let bootstrap = encode(&mut encoder, 0)?;
    let profile = profile_level(&bootstrap.bytes)?;
    let (host_binding, viewer_binding) = bindings();
    let open = SessionRecord {
        id: host_binding.provider_session_id.clone(),
        owner_app: APP_ID.into(),
        target: host_binding.expected_target(),
        protocol: ROUTE_PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Open,
        metadata: host_binding.metadata(),
        created_at: 0,
    };
    // These are matched fixture values, not evidence of Provider authentication.
    host_binding.validate_open(&open)?;
    viewer_binding.validate_open(&open)?;
    require(
        host_binding.metadata() == viewer_binding.metadata(),
        "fake peer metadata does not describe the same accepted session",
    )?;

    let host_provider = Arc::new(FakeProvider::new(host_binding.clone()));
    let viewer_provider = Arc::new(FakeProvider::new(viewer_binding.clone()));
    let (mut host_route, host_ingress, host_io) =
        OwnedProviderRoute::start(host_binding.clone(), host_provider.clone())?;
    let (mut viewer_route, viewer_ingress, viewer_io) =
        match OwnedProviderRoute::start(viewer_binding.clone(), viewer_provider.clone()) {
            Ok(started) => started,
            Err(error) => {
                let local = host_route.shutdown_local().await;
                return combine(
                    Err(format!("create viewer route: {error}")),
                    [local_cleanup(&local, "host route")],
                );
            }
        };

    let mut host = None;
    let mut viewer = None;
    let flow = tokio::time::timeout(FLOW_BOUND, async {
        host_provider.connect_peer(viewer_binding.provider.clone(), viewer_ingress.clone())?;
        viewer_provider.connect_peer(host_binding.provider.clone(), host_ingress.clone())?;
        let config = |peer_routes| TransportConfig {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            peer_routes,
            h264_profile_level_id: profile,
            initial_bitrate_bps: 1_000_000,
        };
        let (started_host, offer) =
            start_host_with_provider(host_binding.stream.clone(), config(Vec::new()), host_io)
                .await?;
        host = Some(started_host);
        let (started_viewer, answer) = start_viewer_with_provider(
            viewer_binding.stream.clone(),
            config(vec![offer.local_candidate]),
            &offer.sdp,
            viewer_io,
        )
        .await?;
        viewer = Some(started_viewer);
        let host = host.as_ref().ok_or("host fixture missing")?;
        let viewer = viewer.as_ref().ok_or("viewer fixture missing")?;
        host.apply_answer(
            &host_binding.stream,
            &answer.sdp,
            vec![answer.local_candidate],
        )
        .await?;
        ready(host).await?;
        ready(viewer).await?;
        for session in [host, viewer] {
            require(
                session.encoder_feedback().borrow().route_mode
                    == TransportRouteMode::ProviderOrderedDatagram,
                "test accidentally selected the direct UDP route",
            )?;
        }

        // Exercise durable ordered messages in both directions. These are
        // fixture bytes, not actual key injection or an input-release protocol.
        let first = b"fixture:key-down:7".to_vec();
        let second = b"fixture:key-up:8".to_vec();
        viewer.send_control(&viewer_binding.stream, first.clone())?;
        viewer.send_control(&viewer_binding.stream, second.clone())?;
        require(
            host.next_control().await == Some(first),
            "first control message changed",
        )?;
        require(
            host.next_control().await == Some(second),
            "control order or bytes changed",
        )?;
        let acknowledgement = b"fixture:controls-observed:8".to_vec();
        host.send_control(&host_binding.stream, acknowledgement.clone())?;
        require(
            viewer.next_control().await == Some(acknowledgement),
            "reverse control acknowledgement changed",
        )?;

        encoder.request_keyframe();
        let frame = encode(&mut encoder, 9_000)?;
        require(
            frame.keyframe,
            "codec did not produce the requested startup IDR",
        )?;
        let queued = host.submit_h264(
            &host_binding.stream,
            EncodedFrame {
                binding: host_binding.stream.clone(),
                bytes: frame.bytes,
                pts90k: frame.pts90k,
                keyframe: frame.keyframe,
                captured_at: frame.captured_at,
                encoded_at: frame.encoded_at,
            },
        )?;
        require(
            queued == SubmitResult::Queued,
            "real codec frame was not queued",
        )?;
        let received = viewer
            .next_frame()
            .await?
            .ok_or("viewer closed before receiving actual encoded video")?;
        require(
            received.binding == viewer_binding.stream,
            "decoded-side session binding changed",
        )?;
        require(
            received.keyframe && received.reset_decoder,
            "initial recovery boundary was lost across the Provider route",
        )?;
        let mut decoder = PortableDecoder::new(DecodeLimits {
            max_width: WIDTH,
            max_height: HEIGHT,
            max_access_unit_bytes: 2 * 1024 * 1024,
        })
        .map_err(|error| format!("create decoder: {error}"))?;
        let decoded = decoder
            .decode(&received.bytes, received.pts90k, !received.reset_decoder)
            .map_err(|error| format!("decode routed video: {error}"))?;
        require(
            !decoded.request_keyframe,
            "routed startup IDR was not accepted as a complete recovery access unit",
        )?;
        let mut picture = decoded.frame;
        let mut previous_pts = received.pts90k;
        // NoFlush may retain an accepted IDR until a later access unit arrives.
        // Continue the real stream through the same route; missing recovery
        // headers, a reset delta, or no actual decoded pixels still fail.
        for index in 1..=4u8 {
            if picture.is_some() {
                break;
            }
            let pts90k = 9_000 + u64::from(index) * 3_000;
            let next = encode_with_green(&mut encoder, pts90k, 35 + index * 8)?;
            require(!next.keyframe, "buffered-IDR continuation was not a delta")?;
            let queued = host.submit_h264(
                &host_binding.stream,
                EncodedFrame {
                    binding: host_binding.stream.clone(),
                    bytes: next.bytes,
                    pts90k: next.pts90k,
                    keyframe: next.keyframe,
                    captured_at: next.captured_at,
                    encoded_at: next.encoded_at,
                },
            )?;
            require(
                queued == SubmitResult::Queued,
                "codec continuation was not queued",
            )?;
            let next = viewer
                .next_frame()
                .await?
                .ok_or("viewer closed before codec continuation")?;
            require(
                next.binding == viewer_binding.stream,
                "continuation binding changed",
            )?;
            require(
                next.pts90k == pts90k && next.pts90k > previous_pts,
                "continuation timestamp or order changed",
            )?;
            require(
                !next.keyframe && !next.reset_decoder,
                "continuation lost its accepted IDR reference chain",
            )?;
            let decoded = decoder
                .decode(&next.bytes, next.pts90k, !next.reset_decoder)
                .map_err(|error| format!("decode routed continuation: {error}"))?;
            require(
                !decoded.request_keyframe,
                "decoder rejected the routed continuation chain",
            )?;
            previous_pts = next.pts90k;
            picture = decoded.frame;
        }
        let picture = picture.ok_or("routed IDR and four deltas produced no decoded picture")?;
        check_picture(&picture)?;
        require(
            host_route.stats().completed_sends > 0 && viewer_route.stats().completed_sends > 0,
            "real RTC packets did not use both fake Provider senders",
        )?;
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "codec/fake-Provider route flow timed out".to_owned())
    .and_then(|result| result);

    // Keep route channels and owners alive through both RTC joins. This marker
    // does not block input-release packets; it identifies later receiver closure
    // as orderly shutdown once RTC has actually stopped.
    host_route.prepare_media_stop();
    viewer_route.prepare_media_stop();
    let ((mut host_joined, host_stop), (mut viewer_joined, viewer_stop)) =
        tokio::join!(stop(&mut host, "host RTC"), stop(&mut viewer, "viewer RTC"));
    let host_request = host_route.stop_request();
    let viewer_request = viewer_route.stop_request();
    let (host_local, viewer_local) =
        tokio::join!(host_route.shutdown_local(), viewer_route.shutdown_local());

    // Closing route queues wakes a timed-out RTC receive/send path. Retry its
    // retained handle; the original timeout remains a test failure.
    let ((host_retry_joined, host_retry), (viewer_retry_joined, viewer_retry)) = tokio::join!(
        finish_stop(&mut host, host_joined, "host RTC after route close"),
        finish_stop(&mut viewer, viewer_joined, "viewer RTC after route close"),
    );
    host_joined |= host_retry_joined;
    viewer_joined |= viewer_retry_joined;

    // Fake control-plane delivery occurs only after local workers actually join.
    // No native input was created, so this fixture has no held-input debt.
    let peer_exchange = (|| -> Result<(), String> {
        let host_request = host_request?;
        let viewer_request = viewer_request?;
        let host_ack = host_route.stopped_reply(
            &host_binding.provider,
            &host_binding.stream.remote_account,
            &host_binding.remote_device,
            &host_binding.remote_instance,
            viewer_request,
            host_joined,
            true,
        )?;
        let viewer_ack = viewer_route.stopped_reply(
            &viewer_binding.provider,
            &viewer_binding.stream.remote_account,
            &viewer_binding.remote_device,
            &viewer_binding.remote_instance,
            host_request,
            viewer_joined,
            true,
        )?;
        viewer_ingress.peer_stopped(
            &viewer_binding.provider,
            &viewer_binding.stream.remote_account,
            &viewer_binding.remote_device,
            &viewer_binding.remote_instance,
            host_ack,
        )?;
        host_ingress.peer_stopped(
            &host_binding.provider,
            &host_binding.stream.remote_account,
            &host_binding.remote_device,
            &host_binding.remote_instance,
            viewer_ack,
        )?;
        Ok(())
    })();
    let (host_final, viewer_final) =
        tokio::join!(host_route.wait_peer_stop(), viewer_route.wait_peer_stop());
    let close_counts = require(
        host_provider.closes.load(Ordering::SeqCst) == 1
            && viewer_provider.closes.load(Ordering::SeqCst) == 1,
        "each fake Provider session must close exactly once",
    );

    // No assertion after owner creation can bypass cleanup; preserve the
    // original flow error together with any independent cleanup failure.
    combine(
        flow,
        [
            host_stop,
            viewer_stop,
            host_retry,
            viewer_retry,
            peer_exchange,
            close_counts,
            local_cleanup(&host_local, "host route"),
            local_cleanup(&viewer_local, "viewer route"),
            final_cleanup(&host_final, "host route"),
            final_cleanup(&viewer_final, "viewer route"),
        ],
    )
}

fn bindings() -> (RouteBinding, RouteBinding) {
    let host = RouteBinding {
        provider: ProviderContext {
            account_id: "fake-host-account".into(),
            generation: 3,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "a".repeat(64),
            },
        },
        stream: StreamBinding {
            local_account: "fake-host-account".into(),
            remote_account: "fake-viewer-account".into(),
            session_id: "fake-provider-codec-stream".into(),
            generation: 7,
        },
        local_device: "fake-host-device".into(),
        remote_device: "fake-viewer-device".into(),
        local_instance: "b".repeat(64),
        remote_instance: "c".repeat(64),
        provider_session_id: "fake-provider-codec-session".into(),
        initiator: SessionInitiator::Local,
        route_nonce: "d".repeat(64),
    };
    let viewer = RouteBinding {
        provider: ProviderContext {
            account_id: host.stream.remote_account.clone(),
            generation: 5,
            endpoint: centeral_sdk::Endpoint {
                port: 2,
                token: "e".repeat(64),
            },
        },
        stream: StreamBinding {
            local_account: host.stream.remote_account.clone(),
            remote_account: host.stream.local_account.clone(),
            ..host.stream.clone()
        },
        local_device: host.remote_device.clone(),
        remote_device: host.local_device.clone(),
        local_instance: host.remote_instance.clone(),
        remote_instance: host.local_instance.clone(),
        provider_session_id: host.provider_session_id.clone(),
        initiator: SessionInitiator::Remote,
        route_nonce: host.route_nonce.clone(),
    };
    (host, viewer)
}

fn encode(encoder: &mut PortableEncoder, pts90k: u64) -> Result<EncodedAccessUnit, String> {
    encode_with_green(encoder, pts90k, 35)
}

fn encode_with_green(
    encoder: &mut PortableEncoder,
    pts90k: u64,
    green: u8,
) -> Result<EncodedAccessUnit, String> {
    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for _ in 0..HEIGHT {
        for x in 0..WIDTH {
            let pixel = if x < WIDTH / 2 {
                [220, green, 20, 255]
            } else {
                [20, green, 220, 255]
            };
            pixels.extend_from_slice(&pixel);
        }
    }
    encoder
        .encode(
            PackedFrame {
                width: WIDTH,
                height: HEIGHT,
                format: PixelFormat::Rgba,
                bytes: &pixels,
                captured_at: Instant::now(),
            },
            pts90k,
        )
        .map_err(|error| format!("encode fixture: {error}"))?
        .ok_or_else(|| "encoder skipped requested fixture".into())
}

fn profile_level(bytes: &[u8]) -> Result<u32, String> {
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
    Err("encoded fixture has no complete SPS profile".into())
}

async fn ready(session: &TransportSession) -> Result<(), String> {
    let mut feedback = session.encoder_feedback();
    while !feedback.borrow().control_ready {
        feedback
            .changed()
            .await
            .map_err(|_| "RTC ended before control readiness")?;
    }
    require(
        matches!(*session.state().borrow(), TransportState::Connected),
        "control became ready without RTC connected",
    )
}

fn check_picture(frame: &RgbaFrame) -> Result<(), String> {
    require(
        (frame.width, frame.height, frame.bytes.len())
            == (WIDTH, HEIGHT, (WIDTH * HEIGHT * 4) as usize),
        "decoded dimensions or RGBA byte count changed",
    )?;
    for x in [WIDTH / 4, 3 * WIDTH / 4] {
        let offset = ((HEIGHT / 2 * WIDTH + x) * 4) as usize;
        let rgb = &frame.bytes[offset..offset + 3];
        let (dominant, other) = if x < WIDTH / 2 {
            (rgb[0], rgb[2])
        } else {
            (rgb[2], rgb[0])
        };
        require(
            dominant > other.saturating_add(100) && dominant > rgb[1].saturating_add(100),
            "decoded colors are channel-swapped or corrupted",
        )?;
    }
    Ok(())
}

async fn finish_stop(
    session: &mut Option<TransportSession>,
    joined: bool,
    label: &str,
) -> (bool, Result<(), String>) {
    if joined {
        return (true, Ok(()));
    }
    let (retried_join, retried_result) = stop(session, label).await;
    if retried_join {
        return (true, retried_result);
    }
    let Some(session) = session.as_mut() else {
        return (true, retried_result);
    };
    // The pure RTC worker owns no native capture or injected input. Await its
    // actual abort completion without discarding the retained task handle.
    let forced = session.abort_and_join().await;
    let mut error = retried_result
        .err()
        .unwrap_or_else(|| "RTC stop did not join".into());
    error.push_str("; pure RTC task required forced termination");
    if let Err(forced_error) = forced {
        error.push_str("; ");
        error.push_str(&forced_error);
    }
    (true, Err(error))
}

async fn stop(session: &mut Option<TransportSession>, label: &str) -> (bool, Result<(), String>) {
    let Some(session) = session.as_mut() else {
        return (true, Ok(()));
    };
    match tokio::time::timeout(STOP_BOUND, session.stop()).await {
        Err(_) => (
            false,
            Err(format!(
                "{label} join timed out; worker completion is unconfirmed"
            )),
        ),
        Ok(Err(error)) => (true, Err(format!("{label} joined with error: {error}"))),
        Ok(Ok(())) => (
            true,
            require(
                matches!(*session.state().borrow(), TransportState::Closed),
                &format!("{label} joined without a closed state"),
            ),
        ),
    }
}

fn local_cleanup(report: &RouteCloseReport, label: &str) -> Result<(), String> {
    require(
        report.local_joined && report.provider_close_acknowledged,
        &format!("{label} local jobs or Provider close remain unconfirmed"),
    )?;
    require(
        report.errors.is_empty(),
        &format!("{label}: {}", report.errors.join("; ")),
    )
}

fn final_cleanup(report: &RouteCloseReport, label: &str) -> Result<(), String> {
    require(
        !report.cleanup_pending
            && report.peer_stop_acknowledged
            && report.peer_joined
            && report.peer_input_released,
        &format!("{label} peer cleanup remains unconfirmed"),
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
    let errors: Vec<_> = std::iter::once(flow)
        .chain(cleanup)
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}
