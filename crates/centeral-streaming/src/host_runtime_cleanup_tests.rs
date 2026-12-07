use super::*;
use crate::input::{BackendInput, InputError, InputGrants, InputPacket, InputSink, KeyState};
use crate::input_cleanup::InputCleanupRegistry;

const RELEASE_FAILURE: &str = "owned key-up was not confirmed";
const CLOSE_FAILURE: &str = "owned capture close was not confirmed";

#[derive(Clone, Debug, PartialEq, Eq)]
enum CleanupStep {
    KeyDown,
    KeyUpFailed,
    KeyUpSucceeded,
    CaptureStop,
    CaptureCloseFailed,
    CaptureCloseSucceeded,
}

#[derive(Default)]
struct CleanupTrace {
    key_held: bool,
    release_attempts: usize,
    close_attempts: usize,
    steps: Vec<CleanupStep>,
}

struct RetryInput {
    trace: Arc<Mutex<CleanupTrace>>,
}

impl InputSink for RetryInput {
    async fn send(&mut self, input: BackendInput) -> Result<(), String> {
        let mut trace = self.trace.lock().expect("cleanup trace");
        match input {
            BackendInput::Key {
                code: 30,
                state: KeyState::Pressed,
            } => {
                assert!(!trace.key_held, "the fixture must press the key only once");
                trace.key_held = true;
                trace.steps.push(CleanupStep::KeyDown);
                Ok(())
            }
            BackendInput::Key {
                code: 30,
                state: KeyState::Released,
            } => {
                assert!(trace.key_held, "do not manufacture an extra key-up");
                trace.release_attempts += 1;
                if trace.release_attempts == 1 {
                    trace.steps.push(CleanupStep::KeyUpFailed);
                    Err(RELEASE_FAILURE.into())
                } else {
                    trace.key_held = false;
                    trace.steps.push(CleanupStep::KeyUpSucceeded);
                    Ok(())
                }
            }
            _ => Err("unexpected input in cleanup fixture".into()),
        }
    }
}

struct RetryPlatform {
    trace: Arc<Mutex<CleanupTrace>>,
    closed: bool,
}

impl HostPlatform for RetryPlatform {
    fn check_current(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn request_stop(&mut self) {
        self.trace
            .lock()
            .expect("cleanup trace")
            .steps
            .push(CleanupStep::CaptureStop);
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut trace = self.trace.lock().expect("cleanup trace");
            trace.close_attempts += 1;
            if trace.close_attempts == 1 {
                trace.steps.push(CleanupStep::CaptureCloseFailed);
                Err(CLOSE_FAILURE.into())
            } else {
                assert!(
                    !trace.key_held,
                    "retry must release input before closing its owner"
                );
                self.closed = true;
                trace.steps.push(CleanupStep::CaptureCloseSucceeded);
                Ok(())
            }
        })
    }

    fn is_quiescent(&self) -> bool {
        self.closed
    }
}

#[tokio::test]
async fn failed_close_retains_input_ledger_and_retries_release_before_owner_retirement() {
    let trace = Arc::new(Mutex::new(CleanupTrace::default()));
    let binding = ControlBinding {
        local_account: "owned-host".into(),
        remote_account: "owned-viewer".into(),
        session_id: "cleanup-regression".into(),
        generation: 1,
    };
    let mut input = InputHost::new(
        binding.clone(),
        BoxedInputSink::new(RetryInput {
            trace: trace.clone(),
        }),
        InputGrants {
            keyboard: true,
            pointer: false,
        },
    );
    input
        .apply(
            &binding,
            InputPacket {
                sequence: 1,
                input: InputEvent::Resume,
            },
        )
        .await
        .expect("start owned control");
    input
        .apply(
            &binding,
            InputPacket {
                sequence: 2,
                input: InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            },
        )
        .await
        .expect("press the owned key");
    assert_eq!(input.held_count(), (1, 0));

    let registry = Arc::new(InputCleanupRegistry::new());
    let reservation = registry.reserve().await.expect("reserve owned host input");
    let mut resources = Resources {
        platform: Some(Box::new(RetryPlatform {
            trace: trace.clone(),
            closed: false,
        })),
        input: Some(input),
        reservation: Some(reservation),
        ..Resources::default()
    };

    let first = resources.cleanup().await;
    assert!(!first.joined, "failed native close must retain its owner");
    assert!(first.cleanup_pending);
    assert!(resources.platform.is_some());
    assert_eq!(
        resources
            .input
            .as_ref()
            .expect("retain failed input ledger")
            .held_count(),
        (1, 0)
    );
    let first_release = first.input_release.expect("failed release report");
    assert_eq!(first_release.unreleased_keys, 1);
    assert_eq!(first_release.released_keys, 0);
    assert!(
        first_release
            .errors
            .iter()
            .any(|error| error == RELEASE_FAILURE)
    );
    assert!(first.errors.iter().any(|error| error == CLOSE_FAILURE));
    {
        let state = trace.lock().expect("cleanup trace");
        assert!(state.key_held);
        assert_eq!((state.release_attempts, state.close_attempts), (1, 1));
        assert_eq!(
            state.steps,
            vec![
                CleanupStep::KeyDown,
                CleanupStep::KeyUpFailed,
                CleanupStep::CaptureStop,
                CleanupStep::CaptureCloseFailed,
            ]
        );
    }

    let second = resources.cleanup().await;
    assert!(
        second.joined,
        "successful retry must retire the joined owner"
    );
    assert!(resources.input.is_none());
    assert!(resources.platform.is_none());
    assert!(!second.cleanup_pending);
    assert!(registry.status().is_none());
    let final_release = second.input_release.expect("retained release history");
    assert_eq!(final_release.unreleased_keys, 0);
    assert_eq!(final_release.released_keys, 1);
    assert!(
        final_release
            .errors
            .iter()
            .any(|error| error == RELEASE_FAILURE),
        "successful retry must retain the original release uncertainty"
    );
    assert!(
        second.errors.iter().any(|error| error == CLOSE_FAILURE),
        "successful retry must retain the original native close failure"
    );

    // Retiring the owner makes later cleanup idempotent, without a duplicate key-up.
    assert!(resources.cleanup().await.joined);
    let state = trace.lock().expect("cleanup trace");
    assert!(!state.key_held);
    assert_eq!((state.release_attempts, state.close_attempts), (2, 2));
    assert_eq!(
        &state.steps[4..],
        &[
            CleanupStep::KeyUpSucceeded,
            CleanupStep::CaptureStop,
            CleanupStep::CaptureCloseSucceeded,
        ]
    );
}

struct NoInputExpected;

impl InputSink for NoInputExpected {
    async fn send(&mut self, _: BackendInput) -> Result<(), String> {
        Err("paused control must not inject input".into())
    }
}

#[tokio::test]
async fn local_pause_raced_resume_preserves_media_owner_but_sequence_gap_still_fails() {
    let binding = StreamBinding {
        local_account: "owned-host".into(),
        remote_account: "owned-viewer".into(),
        session_id: "pause-race-regression".into(),
        generation: 1,
    };
    let mut input = InputHost::new(
        control_binding(&binding),
        BoxedInputSink::new(NoInputExpected),
        InputGrants {
            keyboard: true,
            pointer: false,
        },
    );
    assert!(input.pause_locally().await.is_complete());
    let (transport, _) = transport::start_host(
        binding.clone(),
        TransportConfig {
            bind_addr: "127.0.0.1:0".parse().expect("loopback socket"),
            peer_routes: Vec::new(),
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 500_000,
        },
    )
    .await
    .expect("owned loopback media owner");
    let mut resources = Resources {
        transport: Some(transport),
        input: Some(input),
        ..Resources::default()
    };
    let (events, mut received) = mpsc::channel(8);
    let mut last_sequence = 0;
    let resume = serde_json::to_vec(&InputPacket {
        sequence: 1,
        input: InputEvent::Resume,
    })
    .expect("resume packet");
    let raced_resume = apply_control(
        &mut resources,
        &binding,
        resume,
        &events,
        false,
        &mut last_sequence,
    )
    .await;
    let paused_status = resources.input.as_ref().map(InputHost::status);
    let inactive = received.try_recv();
    let media_still_owned = resources.transport.is_some();
    let media_state = resources
        .transport
        .as_ref()
        .map(|transport| transport.state().borrow().clone());
    let consumed_sequence = last_sequence;

    let gap = serde_json::to_vec(&InputPacket {
        sequence: 3,
        input: InputEvent::Resume,
    })
    .expect("gap packet");
    let gap_result = apply_control(
        &mut resources,
        &binding,
        gap,
        &events,
        false,
        &mut last_sequence,
    )
    .await;
    let failed_status = resources.input.as_ref().map(InputHost::status);
    // Join the actual owned transport before asserting the regression outcomes.
    let shutdown = resources.cleanup().await;

    assert!(
        raced_resume.is_ok(),
        "local pause must reject control without closing media: {raced_resume:?}"
    );
    assert_eq!(paused_status, Some(ControlStatus::Paused));
    assert!(matches!(
        inactive,
        Ok(MediaEvent::ControlPermission {
            permitted: false,
            active: false
        })
    ));
    assert!(media_still_owned);
    assert!(matches!(media_state, Some(TransportState::Negotiating)));
    assert_eq!(consumed_sequence, 1);
    assert_eq!(gap_result, Err(InputError::Sequence.to_string()));
    assert_eq!(failed_status, Some(ControlStatus::Failed));
    assert!(shutdown.joined);
    assert!(!shutdown.cleanup_pending);
    assert!(resources.transport.is_none());
}

struct ImmediateGlobalClose {
    trace: Arc<Mutex<CleanupTrace>>,
    closed: bool,
}

impl HostPlatform for ImmediateGlobalClose {
    fn check_current(&mut self) -> Result<(), String> {
        if self.closed {
            Err("capture closed".into())
        } else {
            Ok(())
        }
    }

    fn request_stop(&mut self) {
        self.trace
            .lock()
            .expect("cleanup trace")
            .steps
            .push(CleanupStep::CaptureStop);
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut trace = self.trace.lock().expect("cleanup trace");
            trace.close_attempts += 1;
            trace.steps.push(CleanupStep::CaptureCloseSucceeded);
            self.closed = true;
            Ok(())
        })
    }

    fn is_quiescent(&self) -> bool {
        self.closed
    }
}

#[tokio::test]
async fn closed_capture_keeps_failed_global_key_release_available_for_retry() {
    let trace = Arc::new(Mutex::new(CleanupTrace::default()));
    let binding = ControlBinding {
        local_account: "owned-host".into(),
        remote_account: "owned-viewer".into(),
        session_id: "global-input-cleanup-regression".into(),
        generation: 1,
    };
    let mut input = InputHost::new(
        binding.clone(),
        BoxedInputSink::new(RetryInput {
            trace: trace.clone(),
        }),
        InputGrants {
            keyboard: true,
            pointer: false,
        },
    );
    input
        .apply(
            &binding,
            InputPacket {
                sequence: 1,
                input: InputEvent::Resume,
            },
        )
        .await
        .expect("start owned control");
    input
        .apply(
            &binding,
            InputPacket {
                sequence: 2,
                input: InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            },
        )
        .await
        .expect("press the owned key");
    let registry = Arc::new(InputCleanupRegistry::new());
    let reservation = registry
        .reserve()
        .await
        .expect("reserve owned global input");
    let mut resources = Resources {
        platform: Some(Box::new(ImmediateGlobalClose {
            trace: trace.clone(),
            closed: false,
        })),
        input: Some(input),
        reservation: Some(reservation),
        ..Resources::default()
    };

    let first = resources.cleanup().await;
    assert!(first.joined, "all capture and media jobs actually joined");
    assert!(
        first.cleanup_pending,
        "global input still needs owned cleanup"
    );
    assert!(resources.platform.is_none(), "native capture really closed");
    assert!(
        resources.input.is_none(),
        "the registry now owns the failed input ledger"
    );
    assert_eq!(
        registry
            .status()
            .expect("retained global input ledger")
            .unreleased_keys,
        1
    );
    let first_release = first.input_release.expect("first release report");
    assert_eq!(first_release.unreleased_keys, 1);
    assert!(
        first_release
            .errors
            .iter()
            .any(|error| error == RELEASE_FAILURE)
    );
    {
        let state = trace.lock().expect("cleanup trace");
        assert!(state.key_held);
        assert_eq!((state.release_attempts, state.close_attempts), (1, 1));
    }

    let second = registry.retry().await;
    assert!(second.joined);
    assert!(!second.cleanup_pending);
    assert!(registry.status().is_none());
    assert!(resources.input.is_none());
    assert!(resources.platform.is_none());
    let final_release = second.input_release.expect("retained release history");
    assert_eq!(final_release.unreleased_keys, 0);
    assert_eq!(final_release.released_keys, 1);
    assert!(
        final_release
            .errors
            .iter()
            .any(|error| error == RELEASE_FAILURE)
    );
    assert!(second.errors.is_empty(), "capture closure itself succeeded");
    let state = trace.lock().expect("cleanup trace");
    assert!(!state.key_held);
    assert_eq!((state.release_attempts, state.close_attempts), (2, 1));
    assert_eq!(
        state.steps,
        vec![
            CleanupStep::KeyDown,
            CleanupStep::KeyUpFailed,
            CleanupStep::CaptureStop,
            CleanupStep::CaptureCloseSucceeded,
            CleanupStep::KeyUpSucceeded,
        ]
    );
}

#[tokio::test]
async fn missing_cleanup_reservation_keeps_failed_input_owned_and_reports_the_transfer_error() {
    let trace = Arc::new(Mutex::new(CleanupTrace::default()));
    let binding = ControlBinding {
        local_account: "owned-host".into(),
        remote_account: "owned-viewer".into(),
        session_id: "missing-reservation-regression".into(),
        generation: 1,
    };
    let mut input = InputHost::new(
        binding.clone(),
        BoxedInputSink::new(RetryInput {
            trace: trace.clone(),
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
                &binding,
                InputPacket {
                    sequence: index as u64 + 1,
                    input: event,
                },
            )
            .await
            .expect("owned setup input");
    }
    let mut resources = Resources {
        platform: Some(Box::new(ImmediateGlobalClose {
            trace: trace.clone(),
            closed: false,
        })),
        input: Some(input),
        // Deliberately violate the startup invariant to exercise owner retention.
        reservation: None,
        ..Resources::default()
    };
    let first = resources.cleanup().await;
    assert!(
        !first.joined,
        "transfer failure must keep its owning media handle alive"
    );
    assert!(first.cleanup_pending);
    assert!(resources.platform.is_none());
    assert_eq!(
        resources
            .input
            .as_ref()
            .expect("retain the untransferred input owner")
            .held_count(),
        (1, 0)
    );
    assert!(first.errors.iter().any(|error| error == "Native input cleanup owner transfer failed: Native input cleanup has no reserved owner"));

    let retry = resources.cleanup().await;
    assert!(retry.joined);
    assert!(!retry.cleanup_pending);
    assert!(resources.input.is_none());
    assert!(
        retry
            .errors
            .iter()
            .any(|error| error.contains("owner transfer failed")),
        "retain the original invariant failure"
    );
    let release = retry.input_release.expect("retained release history");
    assert_eq!((release.released_keys, release.unreleased_keys), (1, 0));
    assert!(release.errors.iter().any(|error| error == RELEASE_FAILURE));
    let state = trace.lock().expect("cleanup trace");
    assert!(!state.key_held);
    assert_eq!((state.release_attempts, state.close_attempts), (2, 1));
}

struct EmptyFrames;

impl FrameSource for EmptyFrames {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<crate::types::RawFrame>, String> {
        std::thread::sleep(timeout);
        Ok(None)
    }
}

#[tokio::test]
async fn local_resume_command_preserves_already_active_input_status() {
    let binding = StreamBinding {
        local_account: "owned-host".into(),
        remote_account: "owned-viewer".into(),
        session_id: "local-resume-status-regression".into(),
        generation: 1,
    };
    let input = InputHost::new(
        control_binding(&binding),
        BoxedInputSink::new(NoInputExpected),
        InputGrants {
            keyboard: true,
            pointer: false,
        },
    );
    let (transport, _) = transport::start_host(
        binding.clone(),
        TransportConfig {
            bind_addr: "127.0.0.1:0".parse().expect("loopback socket"),
            peer_routes: Vec::new(),
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 500_000,
        },
    )
    .await
    .expect("owned loopback media owner");
    let mut transport = transport;
    let (encoder, output) = match EncoderWorker::start(Arc::new(EmptyFrames)) {
        Ok(worker) => worker,
        Err(error) => {
            let cleanup = transport.stop().await;
            panic!("start owned encoder: {error}; transport cleanup: {cleanup:?}");
        }
    };
    let mut resources = Resources {
        platform: Some(Box::new(ImmediateGlobalClose {
            trace: Arc::new(Mutex::new(CleanupTrace::default())),
            closed: false,
        })),
        input: Some(input),
        transport: Some(transport),
        encoder: Some(encoder),
        encoder_output: Some(output),
        ..Resources::default()
    };
    let (commands, mut command_rx) = mpsc::channel(2);
    let (events, mut event_rx) = mpsc::channel(8);
    let (stop, mut stop_rx) = watch::channel(false);
    let (_external_stop, mut external_stop_rx) = watch::channel(false);
    let now = Instant::now();
    // host_loop discards this argument before processing commands. This test
    // sends no media and makes no codec, frame, or decoder qualification claim.
    let unused_negotiation_frame = EncodedAccessUnit {
        bytes: Arc::from(Vec::<u8>::new()),
        pts90k: 0,
        keyframe: false,
        captured_at: now,
        encoded_at: now,
    };
    // Start the input idle clock after potentially slow crypto/thread setup.
    let setup = resources
        .input
        .as_mut()
        .expect("owned input fixture")
        .apply(
            &control_binding(&binding),
            InputPacket {
                sequence: 1,
                input: InputEvent::Resume,
            },
        )
        .await;
    if let Err(error) = setup {
        let cleanup = resources.cleanup().await;
        panic!("establish controlling state: {error}; cleanup: {cleanup:?}");
    }
    let run = host_loop(
        &mut resources,
        &binding,
        unused_negotiation_frame,
        true,
        &mut command_rx,
        &events,
        &mut stop_rx,
        &mut external_stop_rx,
    );
    let drive = async move {
        let sent = commands.send(Command::Resume).await.is_ok();
        let observed = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(event) = event_rx.recv().await {
                if matches!(
                    event,
                    MediaEvent::ControlPermission {
                        permitted: true,
                        active: true
                    }
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        stop.send_replace(true);
        (sent, observed)
    };
    let (run_result, (sent, observed)) = tokio::join!(run, drive);
    let input_retired = resources.input.is_none();
    let terminal_release_completed = resources.terminal_release_completed;
    let release = resources.release.clone();
    // Both the real UDP owner and empty encoder thread join before assertions.
    let shutdown = resources.cleanup().await;
    assert!(sent);
    assert!(
        run_result.is_ok(),
        "owned host command loop failed: {run_result:?}"
    );
    assert!(
        observed,
        "a repeated local Resume must not announce active=false"
    );
    // Active control was observed before Stop. Stop must then release and
    // retire the input owner, not leave a controlling instance behind.
    assert!(input_retired);
    assert!(terminal_release_completed);
    let release = release.expect("Stop retains its completed input release");
    assert_eq!(release.unreleased_keys, 0);
    assert_eq!(release.unreleased_buttons, 0);
    assert_eq!(release.unreleased_transient, 0);
    assert!(release.errors.is_empty());
    assert!(shutdown.joined);
    assert!(!shutdown.cleanup_pending);
    assert!(resources.encoder.is_none());
    assert!(resources.transport.is_none());
    assert!(resources.platform.is_none());
}
