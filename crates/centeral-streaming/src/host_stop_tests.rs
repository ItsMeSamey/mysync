use super::*;
use crate::backend::{MediaBackend, StartedViewer};
use crate::control_reply::{ControlAck, ControlReply, decode_reply, encode_ack};
use crate::input::{BackendInput, InputGrants, InputPacket, InputSink, KeyState};
use crate::input_cleanup::InputCleanupRegistry;
use crate::types::ProviderContext;
use crate::viewer_backend::ViewerBackend;
use std::collections::BTreeSet;

const KEY_UP_FAILURE: &str = "owned stop fixture key-up failed";
const CAPTURE_CLOSE_FAILURE: &str = "owned stop fixture capture close failed";

#[derive(Default)]
struct InputTrace {
    held: BTreeSet<u16>,
    presses: Vec<u16>,
    release_attempts: usize,
    platform_closes: usize,
}

struct TracedInput {
    trace: Arc<Mutex<InputTrace>>,
    key_down: watch::Sender<bool>,
    fail_first_release: bool,
}

impl InputSink for TracedInput {
    async fn send(&mut self, input: BackendInput) -> Result<(), String> {
        let mut trace = self.trace.lock().map_err(|_| "input trace poisoned")?;
        match input {
            BackendInput::Key {
                code,
                state: KeyState::Pressed,
            } => {
                trace.held.insert(code);
                trace.presses.push(code);
                if code == 30 {
                    self.key_down.send_replace(true);
                }
                Ok(())
            }
            BackendInput::Key {
                code,
                state: KeyState::Released,
            } => {
                trace.release_attempts += 1;
                if self.fail_first_release && trace.release_attempts == 1 {
                    return Err(KEY_UP_FAILURE.into());
                }
                if !trace.held.remove(&code) {
                    return Err("owned stop fixture received an extra key-up".into());
                }
                Ok(())
            }
            _ => Err("unexpected native input in stop fixture".into()),
        }
    }
}

struct TracedPlatform {
    trace: Arc<Mutex<InputTrace>>,
    closed: bool,
    fail_first_close: bool,
}

impl HostPlatform for TracedPlatform {
    fn check_current(&mut self) -> Result<(), String> {
        if self.closed {
            Err("owned capture already closed".into())
        } else {
            Ok(())
        }
    }
    fn request_stop(&mut self) {}
    fn close(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut trace = self.trace.lock().map_err(|_| "input trace poisoned")?;
            trace.platform_closes += 1;
            if self.fail_first_close && trace.platform_closes == 1 {
                return Err(CAPTURE_CLOSE_FAILURE.into());
            }
            self.closed = true;
            Ok(())
        })
    }
    fn is_quiescent(&self) -> bool {
        self.closed
    }
}

struct EmptyFrames;
impl FrameSource for EmptyFrames {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<crate::types::RawFrame>, String> {
        std::thread::sleep(timeout);
        Ok(None)
    }
}

struct HostFixture {
    media: NativeHostMedia,
    binding: StreamBinding,
    offer: Description,
    trace: Arc<Mutex<InputTrace>>,
    key_down: watch::Receiver<bool>,
    registry: Arc<InputCleanupRegistry>,
    _external_stop: watch::Sender<bool>,
}

fn config(routes: Vec<SocketAddr>) -> TransportConfig {
    TransportConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        peer_routes: routes,
        h264_profile_level_id: 0x42e01f,
        initial_bitrate_bps: 500_000,
    }
}

fn reverse(binding: &StreamBinding) -> StreamBinding {
    StreamBinding {
        local_account: binding.remote_account.clone(),
        remote_account: binding.local_account.clone(),
        ..binding.clone()
    }
}

async fn host_fixture(
    name: &str,
    fail_first_release: bool,
    fail_first_close: bool,
) -> Result<HostFixture, String> {
    host_fixture_with_provider(name, fail_first_release, fail_first_close, None).await
}

async fn host_fixture_with_provider(
    name: &str,
    fail_first_release: bool,
    fail_first_close: bool,
    provider_route: Option<crate::transport::ProviderDatagramIo>,
) -> Result<HostFixture, String> {
    let binding = StreamBinding {
        local_account: "owned-stop-host".into(),
        remote_account: "owned-stop-viewer".into(),
        session_id: name.into(),
        generation: 1,
    };
    let registry = Arc::new(InputCleanupRegistry::new());
    let reservation = registry.reserve().await?;
    let (mut transport, offer) = match provider_route {
        Some(io) => {
            transport::start_host_with_provider(binding.clone(), config(Vec::new()), io).await?
        }
        None => transport::start_host(binding.clone(), config(Vec::new())).await?,
    };
    let (encoder, output) = match EncoderWorker::start(Arc::new(EmptyFrames)) {
        Ok(value) => value,
        Err(error) => {
            let joined = transport.stop().await;
            return Err(format!(
                "empty encoder start: {error}; transport cleanup: {joined:?}"
            ));
        }
    };
    let trace = Arc::new(Mutex::new(InputTrace::default()));
    let (key_down, key_down_rx) = watch::channel(false);
    let input = InputHost::new(
        control_binding(&binding),
        BoxedInputSink::new(TracedInput {
            trace: trace.clone(),
            key_down,
            fail_first_release,
        }),
        InputGrants {
            keyboard: true,
            pointer: false,
        },
    );
    let keyframe = encoder.keyframe.clone();
    let resources = Resources {
        platform: Some(Box::new(TracedPlatform {
            trace: trace.clone(),
            closed: false,
            fail_first_close,
        })),
        input: Some(input),
        reservation: Some(reservation),
        transport: Some(transport),
        encoder: Some(encoder),
        encoder_output: Some(output),
        ..Resources::default()
    };
    let (commands, command_rx) = mpsc::channel(8);
    let (events, event_rx) = mpsc::channel(32);
    let (stop, stop_rx) = watch::channel(false);
    let (external_stop, external_stop_rx) = watch::channel(false);
    let now = Instant::now();
    // run_host discards this negotiation argument. EmptyFrames emits no pixels:
    // this exercises real RTC/control/lifecycle, not capture, encoding or video.
    let discarded_frame = EncodedAccessUnit {
        bytes: Arc::from(Vec::<u8>::new()),
        pts90k: 0,
        keyframe: false,
        captured_at: now,
        encoded_at: now,
    };
    let task = tokio::spawn(run_host(
        resources,
        binding.clone(),
        discarded_frame,
        true,
        command_rx,
        events,
        stop_rx,
        external_stop_rx,
    ));
    Ok(HostFixture {
        media: NativeHostMedia {
            commands,
            events: event_rx,
            stop,
            task: Some(task),
            resources: None,
            keyframe: Some(keyframe),
            report: ShutdownReport::default(),
        },
        binding,
        offer: Description {
            sdp: offer.sdp,
            candidates: vec![offer.local_candidate],
        },
        trace,
        key_down: key_down_rx,
        registry,
        _external_stop: external_stop,
    })
}

struct ViewerPair {
    host: HostFixture,
    viewer: Box<dyn LiveMedia>,
    _viewer_stop: watch::Sender<bool>,
}

async fn viewer_pair(
    name: &str,
    fail_first_release: bool,
    fail_first_close: bool,
) -> Result<ViewerPair, String> {
    viewer_pair_with_provider(name, fail_first_release, fail_first_close, None, None).await
}

async fn viewer_pair_with_provider(
    name: &str,
    fail_first_release: bool,
    fail_first_close: bool,
    host_route: Option<crate::transport::ProviderDatagramIo>,
    viewer_route: Option<crate::transport::ProviderDatagramIo>,
) -> Result<ViewerPair, String> {
    let mut host =
        host_fixture_with_provider(name, fail_first_release, fail_first_close, host_route).await?;
    let viewer_binding = reverse(&host.binding);
    let (viewer_stop, stop_rx) = watch::channel(false);
    let started = ViewerBackend::new()
        .start_viewer(
            StartContext {
                provider: ProviderContext {
                    account_id: viewer_binding.local_account.clone(),
                    generation: 1,
                    endpoint: centeral_sdk::Endpoint {
                        port: 1,
                        token: "unused-owned-test".into(),
                    },
                },
                binding: viewer_binding,
                want_control: true,
                source_id: None,
                provider_route: viewer_route,
                stop: stop_rx,
            },
            host.offer.clone(),
            VideoFormat {
                width: 640,
                height: 480,
                fps: 30,
                sps_annex_b: vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f],
                pps_annex_b: vec![0, 0, 0, 1, 0x68, 0xce, 6, 0xe2],
            },
            true,
        )
        .await;
    let StartedViewer { mut media, answer } = match started {
        Ok(value) => value,
        Err(mut failure) => {
            let viewer_cleanup = match failure.cleanup.as_mut() {
                Some(owner) => Some(owner.stop().await),
                None => None,
            };
            let host_cleanup = host.media.stop().await;
            return Err(format!(
                "viewer start: {}; viewer cleanup: {viewer_cleanup:?}; host cleanup: {host_cleanup:?}",
                failure.message
            ));
        }
    };
    if let Err(error) = host.media.apply_answer(answer).await {
        let (host_cleanup, viewer_cleanup) = tokio::join!(host.media.stop(), media.stop());
        return Err(format!(
            "answer: {error}; host cleanup: {host_cleanup:?}; viewer cleanup: {viewer_cleanup:?}"
        ));
    }
    Ok(ViewerPair {
        host,
        viewer: media,
        _viewer_stop: viewer_stop,
    })
}

fn event_is_live(event: MediaEvent) -> Result<MediaEvent, String> {
    match event {
        MediaEvent::Failed(error) => Err(error),
        MediaEvent::Ended => Err("owned session ended before test stop".into()),
        other => Ok(other),
    }
}

async fn establish_real_key(pair: &mut ViewerPair) -> Result<(), String> {
    let mut host_ready = false;
    let mut viewer_ready = false;
    while !host_ready || !viewer_ready {
        tokio::select! {
            event = pair.host.media.next_event() => {
                if matches!(event_is_live(event?)?, MediaEvent::ControlReady(true)) { host_ready = true; }
            }
            event = pair.viewer.next_event() => {
                if matches!(event_is_live(event?)?, MediaEvent::ControlReady(true)) { viewer_ready = true; }
            }
        }
    }
    pair.viewer.resume_control()?;
    let key = serde_json::to_vec(&InputEvent::Key {
        code: 30,
        state: KeyState::Pressed,
    })
    .map_err(|error| error.to_string())?;
    if !matches!(pair.viewer.try_input(key), InputAdmission::Accepted) {
        return Err("viewer did not accept the owned key".into());
    }
    loop {
        if *pair.host.key_down.borrow() {
            return Ok(());
        }
        tokio::select! {
            changed = pair.host.key_down.changed() => { changed.map_err(|_| "native key observer closed")?; }
            event = pair.host.media.next_event() => { event_is_live(event?)?; }
            event = pair.viewer.next_event() => { event_is_live(event?)?; }
        }
    }
}

#[derive(Default)]
struct ViewerTerminal {
    release: Option<InputReleaseReport>,
    input_blocked: bool,
    ended: bool,
}

async fn observe_terminal(viewer: &mut Box<dyn LiveMedia>) -> Result<ViewerTerminal, String> {
    let mut terminal = ViewerTerminal::default();
    loop {
        match viewer.next_event().await? {
            MediaEvent::InputReleased(report) => {
                terminal.release = Some(report);
                let key = serde_json::to_vec(&InputEvent::Key {
                    code: 31,
                    state: KeyState::Pressed,
                })
                .map_err(|error| error.to_string())?;
                terminal.input_blocked = !matches!(viewer.try_input(key), InputAdmission::Accepted)
                    && viewer.resume_control().is_err();
            }
            MediaEvent::Ended => {
                terminal.ended = true;
                return Ok(terminal);
            }
            MediaEvent::Failed(error) => return Err(error),
            _ => {}
        }
    }
}

#[tokio::test]
async fn host_stop_releases_real_delivered_input_and_confirms_the_viewer_receipt_before_join() {
    let mut pair = viewer_pair("owned-graceful-host-stop", false, false)
        .await
        .expect("fixture startup joins any partially started owners");
    let setup = tokio::time::timeout(Duration::from_secs(10), establish_real_key(&mut pair)).await;
    let exchange = if matches!(&setup, Ok(Ok(()))) {
        Some(
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(pair.host.media.stop(), observe_terminal(&mut pair.viewer))
            })
            .await,
        )
    } else {
        None
    };
    // Join both original owners even if the bounded exchange was cancelled.
    let (host_stop, viewer_stop) = tokio::join!(pair.host.media.stop(), pair.viewer.stop());
    assert!(
        matches!(setup, Ok(Ok(()))),
        "real input setup failed: {setup:?}"
    );
    assert!(
        host_stop.joined && viewer_stop.joined,
        "host {host_stop:?}; viewer {viewer_stop:?}"
    );
    assert!(!host_stop.cleanup_pending);
    let (initial_stop, terminal) = exchange
        .expect("exchange ran")
        .expect("stop exchange deadline");
    assert!(initial_stop.joined && !initial_stop.cleanup_pending);
    assert!(
        initial_stop.errors.is_empty(),
        "matching terminal ACK/flush failed: {initial_stop:?}"
    );
    let terminal = terminal.expect("viewer must observe terminal receipt and confirmation");
    assert!(terminal.ended && terminal.input_blocked);
    let receipt = terminal
        .release
        .expect("actual viewer terminal release receipt");
    assert_eq!(
        (
            receipt.released_keys,
            receipt.unreleased_keys,
            receipt.unreleased_transient
        ),
        (1, 0, 0)
    );
    assert!(receipt.errors.is_empty());
    let retained = viewer_stop
        .input_release
        .as_ref()
        .expect("viewer retains the exact known release");
    assert_eq!((retained.released_keys, retained.unreleased_keys), (1, 0));
    assert!(
        retained.errors.is_empty() && viewer_stop.errors.is_empty(),
        "{viewer_stop:?}"
    );
    let trace = pair.host.trace.lock().expect("input trace");
    assert_eq!(trace.presses, vec![30]);
    assert!(trace.held.is_empty());
    assert_eq!((trace.release_attempts, trace.platform_closes), (1, 1));
}

#[tokio::test]
async fn failed_terminal_key_release_stays_in_the_viewer_and_registry_until_explicit_retry() {
    let mut pair = viewer_pair("owned-failed-terminal-release", true, false)
        .await
        .expect("fixture startup joins any partially started owners");
    let setup = tokio::time::timeout(Duration::from_secs(10), establish_real_key(&mut pair)).await;
    let exchange = if matches!(&setup, Ok(Ok(()))) {
        Some(
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(pair.host.media.stop(), observe_terminal(&mut pair.viewer))
            })
            .await,
        )
    } else {
        None
    };
    let (host_stop, viewer_stop) = tokio::join!(pair.host.media.stop(), pair.viewer.stop());
    let before_retry = {
        let trace = pair.host.trace.lock().expect("input trace");
        (
            trace.release_attempts,
            trace.held.contains(&30),
            trace.platform_closes,
        )
    };
    let pending = pair.host.registry.status();
    // This is the explicit, release-only retry; normal stop must not do it silently.
    let retried = pair.host.registry.retry().await;
    assert!(
        matches!(setup, Ok(Ok(()))),
        "real input setup failed: {setup:?}"
    );
    assert!(host_stop.joined && viewer_stop.joined);
    let (initial_stop, terminal) = exchange
        .expect("exchange ran")
        .expect("stop exchange deadline");
    assert!(
        initial_stop.joined && initial_stop.cleanup_pending,
        "{initial_stop:?}"
    );
    assert!(
        initial_stop.errors.is_empty(),
        "terminal report was not acknowledged: {initial_stop:?}"
    );
    let terminal = terminal.expect("failed release must still have a terminal receipt");
    assert!(terminal.ended && terminal.input_blocked);
    let observed = terminal.release.expect("failed release receipt");
    assert_eq!(observed.unreleased_keys, 1);
    assert!(observed.errors.iter().any(|error| error == KEY_UP_FAILURE));
    let retained = viewer_stop
        .input_release
        .expect("retain failed native release after transport join");
    assert_eq!(retained.unreleased_keys, 1);
    assert!(retained.errors.iter().any(|error| error == KEY_UP_FAILURE));
    assert!(
        viewer_stop
            .errors
            .iter()
            .any(|error| error == "The host reported incomplete remote input release")
    );
    assert_eq!(before_retry, (1, true, 1), "no hidden second native key-up");
    assert_eq!(
        pending
            .expect("retained release-only owner")
            .unreleased_keys,
        1
    );
    assert!(retried.joined && !retried.cleanup_pending);
    let release = retried.input_release.expect("explicit retry history");
    assert_eq!((release.released_keys, release.unreleased_keys), (1, 0));
    assert!(release.errors.iter().any(|error| error == KEY_UP_FAILURE));
    assert!(pair.host.registry.status().is_none());
    let trace = pair.host.trace.lock().expect("input trace");
    assert_eq!(trace.presses, vec![30]);
    assert!(trace.held.is_empty());
    assert_eq!((trace.release_attempts, trace.platform_closes), (2, 1));
}

async fn raw_peer(host: &mut HostFixture) -> Result<(TransportSession, StreamBinding), String> {
    let binding = reverse(&host.binding);
    let (mut peer, answer) = match transport::start_viewer(
        binding.clone(),
        config(host.offer.candidates.clone()),
        &host.offer.sdp,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => {
            let cleanup = host.media.stop().await;
            return Err(format!(
                "raw peer start: {error}; host cleanup: {cleanup:?}"
            ));
        }
    };
    if let Err(error) = host
        .media
        .apply_answer(Description {
            sdp: answer.sdp,
            candidates: vec![answer.local_candidate],
        })
        .await
    {
        let (host_cleanup, peer_cleanup) = tokio::join!(host.media.stop(), peer.stop());
        return Err(format!(
            "raw answer: {error}; host cleanup: {host_cleanup:?}; peer cleanup: {peer_cleanup:?}"
        ));
    }
    Ok((peer, binding))
}

async fn establish_raw_key(
    host: &mut HostFixture,
    peer: &TransportSession,
    binding: &StreamBinding,
) -> Result<(), String> {
    let mut ready = peer.encoder_feedback();
    let mut host_ready = false;
    while !host_ready || !ready.borrow().control_ready {
        tokio::select! {
            changed = ready.changed() => { changed.map_err(|_| "raw peer readiness closed")?; }
            event = host.media.next_event() => {
                if matches!(event_is_live(event?)?, MediaEvent::ControlReady(true)) { host_ready = true; }
            }
        }
    }
    for (index, input) in [
        InputEvent::Resume,
        InputEvent::Key {
            code: 30,
            state: KeyState::Pressed,
        },
    ]
    .into_iter()
    .enumerate()
    {
        peer.send_control(
            binding,
            serde_json::to_vec(&InputPacket {
                sequence: index as u64 + 1,
                input,
            })
            .map_err(|error| error.to_string())?,
        )?;
    }
    loop {
        if *host.key_down.borrow() {
            return Ok(());
        }
        tokio::select! {
            changed = host.key_down.changed() => { changed.map_err(|_| "native key observer closed")?; }
            event = host.media.next_event() => { event_is_live(event?)?; }
        }
    }
}

#[tokio::test]
async fn terminal_stop_drains_late_input_without_injection_and_rejects_a_different_acknowledgement()
{
    for withheld_ack in [false, true] {
        let name = if withheld_ack {
            "owned-withheld-terminal-ack"
        } else {
            "owned-wrong-terminal-ack"
        };
        let mut host = host_fixture(name, false, false)
            .await
            .expect("fixture startup joins partial owners");
        let (mut peer, peer_binding) = raw_peer(&mut host)
            .await
            .expect("raw peer startup joins partial owners");
        let setup = tokio::time::timeout(
            Duration::from_secs(10),
            establish_raw_key(&mut host, &peer, &peer_binding),
        )
        .await;
        let exchange = if matches!(&setup, Ok(Ok(()))) {
            Some(
                tokio::time::timeout(Duration::from_secs(8), async {
                    let drive = async {
                        let terminal = loop {
                            let bytes = peer
                                .next_control()
                                .await
                                .ok_or("raw control closed before terminal report")?;
                            if let ControlReply::HostStopping {
                                stop_id,
                                sequence,
                                report,
                            } = decode_reply(&bytes)?
                            {
                                break (stop_id, sequence, report);
                            }
                        };
                        if terminal.0 != 1 || terminal.1 != 2 {
                            return Err(format!("wrong consumed input boundary: {terminal:?}"));
                        }
                        // Simulate an edge already in flight when Stop began. SCTP
                        // order puts it before any terminal acknowledgement.
                        peer.send_control(
                            &peer_binding,
                            serde_json::to_vec(&InputPacket {
                                sequence: 3,
                                input: InputEvent::Key {
                                    code: 31,
                                    state: KeyState::Pressed,
                                },
                            })
                            .map_err(|error| error.to_string())?,
                        )?;
                        if !withheld_ack {
                            peer.send_control(
                                &peer_binding,
                                encode_ack(&ControlAck::HostStopped {
                                    stop_id: terminal.0 + 1,
                                    sequence: terminal.1,
                                })?,
                            )?;
                        }
                        Ok::<_, String>(terminal)
                    };
                    tokio::join!(host.media.stop(), drive)
                })
                .await,
            )
        } else {
            None
        };
        let (host_stop, peer_stop) = tokio::join!(host.media.stop(), peer.stop());
        assert!(matches!(setup, Ok(Ok(()))), "raw setup failed: {setup:?}");
        assert!(host_stop.joined, "{host_stop:?}");
        assert!(
            peer_stop.is_ok()
                || matches!(&peer_stop, Err(error) if error == "desktop media connection closed"),
            "peer cleanup failed: {peer_stop:?}"
        );
        let (initial_stop, terminal) = exchange
            .expect("exchange ran")
            .expect("stop exchange deadline");
        let (_, _, receipt) = terminal.expect("raw peer received actual native release receipt");
        assert_eq!((receipt.released_keys, receipt.unreleased_keys), (1, 0));
        assert!(initial_stop.joined);
        let expected_error = if withheld_ack {
            "did not acknowledge its terminal report in time"
        } else {
            "different terminal acknowledgement"
        };
        assert!(
            initial_stop
                .errors
                .iter()
                .any(|error| error.contains(expected_error)),
            "missing or different ACK must not count as receipt confirmation: {initial_stop:?}"
        );
        let trace = host.trace.lock().expect("input trace");
        assert_eq!(
            trace.presses,
            vec![30],
            "late key must never enter native input"
        );
        assert!(trace.held.is_empty());
        assert_eq!((trace.release_attempts, trace.platform_closes), (1, 1));
    }
}

#[tokio::test]
async fn closed_control_transport_does_not_prevent_the_actual_local_key_release() {
    let binding = StreamBinding {
        local_account: "owned-closed-host".into(),
        remote_account: "owned-closed-viewer".into(),
        session_id: "owned-closed-stop".into(),
        generation: 1,
    };
    let (mut transport, _) = transport::start_host(binding.clone(), config(Vec::new()))
        .await
        .expect("owned loopback transport");
    let transport_closed = transport.stop().await;
    let trace = Arc::new(Mutex::new(InputTrace::default()));
    let (key_down, _observer) = watch::channel(false);
    let mut input = InputHost::new(
        control_binding(&binding),
        BoxedInputSink::new(TracedInput {
            trace: trace.clone(),
            key_down,
            fail_first_release: false,
        }),
        InputGrants {
            keyboard: true,
            pointer: false,
        },
    );
    for (index, event) in [
        InputEvent::Resume,
        InputEvent::Key {
            code: 30,
            state: KeyState::Pressed,
        },
    ]
    .into_iter()
    .enumerate()
    {
        input
            .apply(
                &control_binding(&binding),
                InputPacket {
                    sequence: index as u64 + 1,
                    input: event,
                },
            )
            .await
            .expect("fake local input setup after network owner joined");
    }
    let mut resources = Resources {
        platform: Some(Box::new(TracedPlatform {
            trace: trace.clone(),
            closed: false,
            fail_first_close: false,
        })),
        input: Some(input),
        transport: Some(transport),
        ..Resources::default()
    };
    let (events, _event_rx) = mpsc::channel(8);
    let terminal = graceful_stop(&mut resources, &binding, 2, &events).await;
    let trace_before_cleanup = {
        let trace = trace.lock().expect("input trace");
        (trace.held.is_empty(), trace.release_attempts)
    };
    let cleanup = resources.cleanup().await;
    assert!(
        transport_closed.is_ok(),
        "closed fixture transport: {transport_closed:?}"
    );
    assert!(
        terminal.is_err(),
        "a closed control route cannot confirm terminal delivery"
    );
    assert_eq!(
        trace_before_cleanup,
        (true, 1),
        "release must precede delivery failure"
    );
    assert!(cleanup.joined && !cleanup.cleanup_pending, "{cleanup:?}");
    let report = cleanup
        .input_release
        .expect("actual local release report retained");
    assert_eq!((report.released_keys, report.unreleased_keys), (1, 0));
    assert!(report.errors.is_empty());
}

#[tokio::test]
async fn second_explicit_stop_retries_input_and_capture_after_the_first_stop_retains_its_owner() {
    let mut pair = viewer_pair("owned-explicit-stop-retry", true, true)
        .await
        .expect("fixture startup joins any partially started owners");
    let setup = tokio::time::timeout(Duration::from_secs(10), establish_real_key(&mut pair)).await;
    let exchange = if matches!(&setup, Ok(Ok(()))) {
        Some(
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(pair.host.media.stop(), observe_terminal(&mut pair.viewer))
            })
            .await,
        )
    } else {
        None
    };
    let before_retry = {
        let trace = pair.host.trace.lock().expect("input trace");
        (
            trace.release_attempts,
            trace.held.contains(&30),
            trace.platform_closes,
        )
    };
    let registry_before_retry = pair.host.registry.status();
    // This second explicit method call must reset the terminal-attempt guard,
    // retry the retained key release, and join the still-owned capture session.
    let (second_stop, viewer_stop) = tokio::join!(pair.host.media.stop(), pair.viewer.stop());
    assert!(
        matches!(&setup, Ok(Ok(()))),
        "real input setup failed: {setup:?}"
    );
    assert!(
        second_stop.joined && !second_stop.cleanup_pending,
        "{second_stop:?}"
    );
    assert!(viewer_stop.joined);
    let (initial_stop, terminal) = exchange
        .expect("exchange ran")
        .expect("stop exchange deadline");
    assert!(
        !initial_stop.joined && initial_stop.cleanup_pending,
        "{initial_stop:?}"
    );
    assert!(
        initial_stop
            .errors
            .iter()
            .any(|error| error == CAPTURE_CLOSE_FAILURE)
    );
    let terminal = terminal.expect("viewer receives the first terminal release failure");
    assert!(terminal.ended && terminal.input_blocked);
    assert_eq!(
        terminal.release.expect("terminal receipt").unreleased_keys,
        1
    );
    assert_eq!(
        before_retry,
        (1, true, 1),
        "first stop must retain rather than retry silently"
    );
    assert!(
        registry_before_retry.is_none(),
        "a live capture retains the input owner locally"
    );
    assert!(pair.host.registry.status().is_none());
    let release = second_stop
        .input_release
        .expect("retain both release attempts");
    assert_eq!((release.released_keys, release.unreleased_keys), (1, 0));
    assert!(release.errors.iter().any(|error| error == KEY_UP_FAILURE));
    assert!(
        second_stop
            .errors
            .iter()
            .any(|error| error == CAPTURE_CLOSE_FAILURE)
    );
    assert_eq!(
        viewer_stop
            .input_release
            .expect("viewer preserves its actual received report")
            .unreleased_keys,
        1
    );
    let trace = pair.host.trace.lock().expect("input trace");
    assert_eq!(trace.presses, vec![30]);
    assert!(trace.held.is_empty());
    assert_eq!((trace.release_attempts, trace.platform_closes), (2, 2));
}

#[tokio::test]
async fn simultaneous_host_and_viewer_stop_preserves_the_actual_release_and_joins_both_owners() {
    let mut pair = viewer_pair("owned-simultaneous-stop", false, false)
        .await
        .expect("fixture startup joins any partially started owners");
    let setup = tokio::time::timeout(Duration::from_secs(10), establish_real_key(&mut pair)).await;
    let exchange = if matches!(&setup, Ok(Ok(()))) {
        Some(
            tokio::time::timeout(Duration::from_secs(8), async {
                // The real viewer stop queues ReleaseAll and drives its own receive
                // path while the real host stop closes native input and reports it.
                // This deliberately uses neither observe_terminal nor a mock ACK.
                tokio::join!(pair.host.media.stop(), pair.viewer.stop())
            })
            .await,
        )
    } else {
        None
    };
    let (host_cleanup, viewer_cleanup) = tokio::join!(pair.host.media.stop(), pair.viewer.stop());
    assert!(
        matches!(&setup, Ok(Ok(()))),
        "real input setup failed: {setup:?}"
    );
    assert!(host_cleanup.joined && viewer_cleanup.joined);
    let (host_stop, viewer_stop) = exchange
        .expect("exchange ran")
        .expect("simultaneous stop deadline");
    assert!(host_stop.joined && viewer_stop.joined);
    assert!(!host_stop.cleanup_pending && !viewer_stop.cleanup_pending);
    assert!(
        host_stop.errors.is_empty(),
        "host terminal handshake failed: {host_stop:?}"
    );
    assert!(
        viewer_stop.errors.is_empty(),
        "viewer lost known terminal release: {viewer_stop:?}"
    );
    let release = viewer_stop
        .input_release
        .expect("viewer retains the actual release through simultaneous stop");
    assert_eq!(
        (
            release.released_keys,
            release.unreleased_keys,
            release.unreleased_transient
        ),
        (1, 0, 0)
    );
    assert!(release.errors.is_empty());
    let trace = pair.host.trace.lock().expect("input trace");
    assert_eq!(trace.presses, vec![30]);
    assert!(trace.held.is_empty());
    assert_eq!((trace.release_attempts, trace.platform_closes), (1, 1));
}

// Real RTC/native media owners; only Provider delivery below is an in-process
// fixture. This does not exercise ControllerRoute signaling or SDK/actor IPC.
mod provider_stop_order {
    use super::*;
    use crate::provider_route::{OwnedProviderRoute, RouteIngress};
    use crate::sdk_datagram::{
        APP_ID, DatagramProvider, ProviderFuture, ROUTE_PROTOCOL, RouteBinding, SessionInitiator,
    };
    use centeral_sdk::protocol::{Event, SessionRecord, SessionStatus, SessionTransport};
    use std::sync::atomic::AtomicUsize;

    fn require(ok: bool, message: impl Into<String>) -> Result<(), String> {
        if ok { Ok(()) } else { Err(message.into()) }
    }

    struct Delivery {
        binding: RouteBinding,
        peer: Mutex<Option<(RouteBinding, RouteIngress)>>,
        closes: AtomicUsize,
        close_entries: watch::Sender<usize>,
        wait_for_both: bool,
        ledger: Arc<Mutex<Vec<&'static str>>>,
        label: &'static str,
    }

    impl DatagramProvider for Delivery {
        fn binding(&self) -> &RouteBinding {
            &self.binding
        }

        fn send_datagram(&self, payload: Vec<u8>) -> ProviderFuture<'_, Result<(), String>> {
            Box::pin(async move {
                let (peer, ingress) = self
                    .peer
                    .lock()
                    .map_err(|_| "delivery peer poisoned")?
                    .clone()
                    .ok_or("delivery peer absent")?;
                // SDK delivery completion does not imply the receiving media
                // still accepts packets; preserve the production distinction.
                ingress.event(
                    &peer.provider,
                    &Event::SessionDatagram {
                        session_id: peer.provider_session_id,
                        payload,
                    },
                );
                Ok(())
            })
        }

        fn close(&self) -> ProviderFuture<'_, Result<(), String>> {
            Box::pin(async move {
                self.closes.fetch_add(1, Ordering::SeqCst);
                self.close_entries.send_modify(|count| *count += 1);
                let mut entries = self.close_entries.subscribe();
                if self.wait_for_both {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while *entries.borrow_and_update() < 2 {
                            entries
                                .changed()
                                .await
                                .map_err(|_| "close entry observer ended")?;
                        }
                        Ok::<(), String>(())
                    })
                    .await
                    .map_err(|_| "both local route joins did not enter close")??;
                }
                let (peer, ingress) = self
                    .peer
                    .lock()
                    .map_err(|_| "delivery peer poisoned")?
                    .clone()
                    .ok_or("delivery peer absent")?;
                let record = SessionRecord {
                    id: peer.provider_session_id.clone(),
                    owner_app: APP_ID.into(),
                    target: peer.expected_target(),
                    protocol: ROUTE_PROTOCOL.into(),
                    transport: SessionTransport::Datagram,
                    status: SessionStatus::Closed,
                    metadata: peer.metadata(),
                    created_at: 0,
                };
                ingress.event(&peer.provider, &Event::SessionChanged(record));
                self.ledger
                    .lock()
                    .map_err(|_| "delivery ledger poisoned")?
                    .push(self.label);
                Ok(())
            })
        }
    }

    fn bindings(name: &str) -> (RouteBinding, RouteBinding) {
        let host = RouteBinding {
            provider: ProviderContext {
                account_id: "owned-stop-host".into(),
                generation: 1,
                endpoint: centeral_sdk::Endpoint {
                    port: 1,
                    token: "a".repeat(64),
                },
            },
            stream: StreamBinding {
                local_account: "owned-stop-host".into(),
                remote_account: "owned-stop-viewer".into(),
                session_id: name.into(),
                generation: 1,
            },
            local_device: "host-device".into(),
            remote_device: "viewer-device".into(),
            local_instance: "b".repeat(64),
            remote_instance: "c".repeat(64),
            provider_session_id: "owned-stop-provider-session".into(),
            initiator: SessionInitiator::Local,
            route_nonce: "d".repeat(64),
        };
        let mut viewer = host.clone();
        viewer.provider.account_id = host.stream.remote_account.clone();
        viewer.provider.endpoint.token = "e".repeat(64);
        viewer.stream = reverse(&host.stream);
        viewer.local_device = host.remote_device.clone();
        viewer.remote_device = host.local_device.clone();
        viewer.local_instance = host.remote_instance.clone();
        viewer.remote_instance = host.local_instance.clone();
        viewer.initiator = SessionInitiator::Remote;
        (host, viewer)
    }

    async fn case(stop_before_close: bool) -> Result<(), String> {
        let name = if stop_before_close {
            "owned-route-stop-first"
        } else {
            "owned-route-close-first"
        };
        let (hb, vb) = bindings(name);
        let ledger = Arc::new(Mutex::new(Vec::new()));
        let close_entries = watch::channel(0).0;
        let make = |binding, label| {
            Arc::new(Delivery {
                binding,
                peer: Mutex::new(None),
                closes: AtomicUsize::new(0),
                close_entries: close_entries.clone(),
                wait_for_both: stop_before_close,
                ledger: ledger.clone(),
                label,
            })
        };
        let host_delivery = make(hb.clone(), "host-closed-delivered");
        let viewer_delivery = make(vb.clone(), "viewer-closed-delivered");
        let (mut host_route, host_ingress, host_io) =
            OwnedProviderRoute::start(hb.clone(), host_delivery.clone())?;
        let (mut viewer_route, viewer_ingress, viewer_io) =
            match OwnedProviderRoute::start(vb.clone(), viewer_delivery.clone()) {
                Ok(value) => value,
                Err(error) => {
                    let cleanup = host_route.shutdown_local().await;
                    return Err(format!(
                        "viewer route setup: {error}; host cleanup: {cleanup:?}"
                    ));
                }
            };
        *host_delivery.peer.lock().unwrap() = Some((vb.clone(), viewer_ingress.clone()));
        *viewer_delivery.peer.lock().unwrap() = Some((hb.clone(), host_ingress.clone()));
        let opened =
            viewer_pair_with_provider(name, false, false, Some(host_io), Some(viewer_io)).await;
        let mut pair = match opened {
            Ok(value) => value,
            Err(error) => {
                let cleanup =
                    tokio::join!(host_route.shutdown_local(), viewer_route.shutdown_local());
                return Err(format!("media setup: {error}; route cleanup: {cleanup:?}"));
            }
        };
        let outcome = tokio::time::timeout(Duration::from_secs(22), async {
            tokio::time::timeout(Duration::from_secs(10), establish_real_key(&mut pair))
                .await
                .map_err(|_| "RTC/input setup deadline")??;
            let host_request = host_route.stop_request()?;
            let viewer_request = viewer_route.stop_request()?;
            let early = viewer_route.stopped_reply(
                &vb.provider,
                &hb.stream.local_account,
                &hb.local_device,
                &hb.local_instance,
                host_request.clone(),
                false,
                false,
            )?;
            require(
                !early.joined && !early.input_released,
                "pre-media reply invented completion",
            )?;
            host_route.prepare_media_stop();
            let (host_media, terminal) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(pair.host.media.stop(), observe_terminal(&mut pair.viewer))
            })
            .await
            .map_err(|_| "real terminal handshake deadline")?;
            let terminal = terminal?;
            require(
                host_media.joined && host_media.errors.is_empty() && !host_media.cleanup_pending,
                format!("host media: {host_media:?}"),
            )?;
            require(
                terminal.ended && terminal.input_blocked,
                "terminal receipt did not end input admission",
            )?;
            let release = terminal.release.ok_or("missing actual terminal release")?;
            let input_released = release.released_keys == 1
                && release.unreleased_keys == 0
                && release.unreleased_buttons == 0
                && release.unreleased_transient == 0
                && release.errors.is_empty();
            require(input_released, format!("terminal release: {release:?}"))?;
            let pre_route = host_route.stopped_reply(
                &hb.provider,
                &vb.stream.local_account,
                &vb.local_device,
                &vb.local_instance,
                viewer_request.clone(),
                host_media.joined,
                input_released,
            )?;
            require(
                !pre_route.joined,
                "positive reply preceded actual route joins",
            )?;

            if !stop_before_close {
                let closed = host_route.shutdown_local().await;
                require(
                    closed.local_joined && closed.provider_close_acknowledged,
                    "host route failed to join",
                )?;
            }
            ledger
                .lock()
                .map_err(|_| "delivery ledger poisoned")?
                .push("viewer-stop-delivered");
            // Model ordinary peer Stop by entering the real cleanup path, not
            // by writing an ACK or changing the route's expected-close flags.
            viewer_route.prepare_media_stop();
            let viewer_media = pair.viewer.stop().await;
            let (host_local, viewer_local) =
                tokio::join!(host_route.shutdown_local(), viewer_route.shutdown_local());
            require(
                host_local.local_joined && viewer_local.local_joined,
                "local route jobs remain",
            )?;
            require(
                viewer_media.joined
                    && viewer_media.errors.is_empty()
                    && !viewer_media.cleanup_pending,
                format!("viewer media: {viewer_media:?}"),
            )?;
            let ack_host = viewer_route.stopped_reply(
                &vb.provider,
                &hb.stream.local_account,
                &hb.local_device,
                &hb.local_instance,
                host_request,
                viewer_media.joined,
                input_released,
            )?;
            let ack_viewer = host_route.stopped_reply(
                &hb.provider,
                &vb.stream.local_account,
                &vb.local_device,
                &vb.local_instance,
                viewer_request,
                host_media.joined,
                input_released,
            )?;
            require(
                ack_host.joined
                    && ack_host.input_released
                    && ack_viewer.joined
                    && ack_viewer.input_released,
                "actual completion did not permit positive Stop replies",
            )?;
            host_ingress.peer_stopped(
                &hb.provider,
                &vb.stream.local_account,
                &vb.local_device,
                &vb.local_instance,
                ack_host,
            )?;
            viewer_ingress.peer_stopped(
                &vb.provider,
                &hb.stream.local_account,
                &hb.local_device,
                &hb.local_instance,
                ack_viewer,
            )?;
            let reports = tokio::join!(host_route.wait_peer_stop(), viewer_route.wait_peer_stop());
            for report in [&reports.0, &reports.1] {
                require(
                    report.local_joined
                        && report.provider_close_acknowledged
                        && report.peer_stop_acknowledged
                        && report.peer_joined
                        && report.peer_input_released
                        && !report.cleanup_pending
                        && report.errors.is_empty(),
                    format!("ordinary route close report: {report:?}"),
                )?;
            }
            let events = ledger.lock().map_err(|_| "delivery ledger poisoned")?;
            let closed = events
                .iter()
                .position(|e| *e == "host-closed-delivered")
                .ok_or("host close not observed")?;
            let notified = events
                .iter()
                .position(|e| *e == "viewer-stop-delivered")
                .ok_or("peer cleanup not entered")?;
            require(
                (notified < closed) == stop_before_close,
                format!("required order not exercised: {events:?}"),
            )?;
            Ok::<(), String>(())
        })
        .await;
        // Always retry/join the same original owners before asserting results.
        let media_cleanup = tokio::join!(pair.host.media.stop(), pair.viewer.stop());
        let route_cleanup =
            tokio::join!(host_route.shutdown_local(), viewer_route.shutdown_local());
        require(
            media_cleanup.0.joined
                && media_cleanup.1.joined
                && route_cleanup.0.local_joined
                && route_cleanup.1.local_joined,
            format!(
                "cleanup did not join original owners: {media_cleanup:?}; {route_cleanup:?}; outcome: {outcome:?}"
            ),
        )?;
        if !matches!(&outcome, Ok(Ok(()))) {
            return Err(format!(
                "ordering outcome: {outcome:?}; actual media cleanup: {media_cleanup:?}; actual route cleanup: {route_cleanup:?}"
            ));
        }
        require(
            host_delivery.closes.load(Ordering::SeqCst) == 1
                && viewer_delivery.closes.load(Ordering::SeqCst) == 1,
            "ordinary close replayed a Provider close",
        )?;
        let trace = pair.host.trace.lock().map_err(|_| "input trace poisoned")?;
        require(
            trace.presses == [30]
                && trace.held.is_empty()
                && trace.release_attempts == 1
                && trace.platform_closes == 1,
            "actual input/platform release was not exactly once",
        )?;
        require(
            pair.host.registry.status().is_none(),
            "retained native cleanup debt",
        )
    }

    #[tokio::test]
    async fn confirmed_media_closed_before_peer_stop_keeps_route_reports_clean() {
        let result = case(false).await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn peer_stop_before_provider_close_keeps_route_reports_clean() {
        let result = case(true).await;
        assert!(result.is_ok(), "{result:?}");
    }
}
