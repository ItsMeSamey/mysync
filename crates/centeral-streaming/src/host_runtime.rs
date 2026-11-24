#![forbid(unsafe_code)]

//! Shared desktop media runtime. The owner joins codec,
//! capture, transport, and input cleanup before reporting a closed session.

use crate::backend::{
    BoxFuture, ControlCapabilities, Description, InputAdmission, InputReleaseReport, LiveMedia,
    MediaEvent, MediaMetrics, ShutdownReport, StartContext, StartFailure, StartedHost, VideoFormat,
};
use crate::control_reply::{ControlAck, ControlReply, decode_ack, encode_reply};
use crate::host_format::{
    fit_output_dimensions, format_from_first_access_unit, profile_fits_negotiation,
};
use crate::host_platform::{
    BoxedInputSink, FrameSource, HostPlatform, PlatformStartFailure, StartedPlatform,
};
use crate::input::{
    ControlBinding, ControlStatus, InputError, InputEvent, InputHost, ReleaseReport, decode_packet,
};
use crate::input_cleanup::HostReservation;
use crate::portable_codec::{self, EncodedAccessUnit, PackedFrame, PortableEncoder};
use crate::transport::{self, SubmitResult, TransportConfig, TransportSession, TransportState};
use crate::types::{EncodedFrame, PixelFormat, StreamBinding};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const FPS: u32 = 60;
const BITRATE: u32 = 6_000_000;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_ENCODER_AU: usize = 2 * 1024 * 1024;
const HOST_STOP_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const HOST_STOP_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

enum EncoderOutput {
    Ready {
        format: VideoFormat,
        profile: u32,
        frame: EncodedAccessUnit,
    },
    Frame(EncodedAccessUnit),
    Failed(String),
}

struct EncoderWorker {
    stop: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    activated_at: Arc<Mutex<Option<Instant>>>,
    bitrate: Arc<AtomicU32>,
    thread: Option<thread::JoinHandle<Result<(), String>>>,
    joining: Option<JoinHandle<Result<(), String>>>,
}

impl EncoderWorker {
    fn start(
        frames: Arc<dyn FrameSource>,
    ) -> Result<(Self, mpsc::Receiver<EncoderOutput>), String> {
        let stop = Arc::new(AtomicBool::new(false));
        let enabled = Arc::new(AtomicBool::new(false));
        let keyframe = Arc::new(AtomicBool::new(false));
        let activated_at = Arc::new(Mutex::new(None));
        let bitrate = Arc::new(AtomicU32::new(BITRATE));
        let (send, receive) = mpsc::channel(2);
        let flags = (stop.clone(), enabled.clone(), keyframe.clone());
        let controls = (activated_at.clone(), bitrate.clone());
        let thread = thread::Builder::new()
            .name("centeral-video-encoder".into())
            .spawn(move || {
                let result = encode_loop(
                    frames,
                    &send,
                    &flags.0,
                    &flags.1,
                    &flags.2,
                    &controls.0,
                    &controls.1,
                );
                if let Err(error) = &result {
                    let _ = send_output(&send, EncoderOutput::Failed(error.clone()), &flags.0);
                }
                result
            })
            .map_err(|error| format!("Start desktop encoder: {error}"))?;
        Ok((
            Self {
                stop,
                enabled,
                keyframe,
                activated_at,
                bitrate,
                thread: Some(thread),
                joining: None,
            },
            receive,
        ))
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    async fn join(&mut self) -> Result<(), String> {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            self.joining = Some(tokio::task::spawn_blocking(move || {
                thread
                    .join()
                    .map_err(|_| "Desktop encoder panicked".to_string())?
            }));
        }
        if let Some(joining) = self.joining.as_mut() {
            let result = joining.await;
            self.joining = None;
            result.map_err(|_| "Desktop encoder join did not complete".to_string())?
        } else {
            Ok(())
        }
    }
}

impl Drop for EncoderWorker {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn send_output(
    output: &mpsc::Sender<EncoderOutput>,
    mut message: EncoderOutput,
    stop: &AtomicBool,
) -> bool {
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match output.try_send(message) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
            Err(mpsc::error::TrySendError::Full(pending)) => {
                message = pending;
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

fn encode_loop(
    frames: Arc<dyn FrameSource>,
    output: &mpsc::Sender<EncoderOutput>,
    stop: &AtomicBool,
    enabled: &AtomicBool,
    keyframe: &AtomicBool,
    activated_at: &Mutex<Option<Instant>>,
    bitrate: &AtomicU32,
) -> Result<(), String> {
    let mut encoder: Option<PortableEncoder> = None;
    let mut geometry = None;
    let mut epoch = None;
    let mut previous_pts = 0_u64;
    let mut first = true;
    let mut awaiting_live_frame = true;
    let mut current_bitrate = BITRATE;
    let mut configured_at = Instant::now();
    let mut negotiated_profile = None;
    let mut latest_raw: Option<crate::types::RawFrame> = None;
    while !stop.load(Ordering::Acquire) {
        if !first && !enabled.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(8));
            continue;
        }
        let activation = *activated_at
            .lock()
            .map_err(|_| "Desktop encoder state unavailable")?;
        if awaiting_live_frame && activation.is_some_and(|at| at.elapsed() > FIRST_FRAME_TIMEOUT) {
            return Err(
                "The shared source did not produce a fresh frame after the viewer connected".into(),
            );
        }
        let desired_bitrate = bitrate.load(Ordering::Acquire).clamp(100_000, BITRATE);
        let changed = desired_bitrate.abs_diff(current_bitrate) > current_bitrate / 5;
        let reconfigure = changed && configured_at.elapsed() >= Duration::from_secs(1);
        let (raw, reused) = match frames.wait_latest(Duration::from_millis(25))? {
            Some(raw) => (raw, false),
            None if !first
                && (awaiting_live_frame || keyframe.load(Ordering::Acquire) || reconfigure) =>
            {
                let Some(raw) = latest_raw.clone() else {
                    continue;
                };
                (raw, true)
            }
            None => continue,
        };
        // Damage-driven sources need not publish unchanged pixels again. A new
        // encoder can send their latest known image as an IDR without inventing
        // a new capture timestamp or reusing an old encoded reference chain.
        latest_raw = Some(raw.clone());
        let current_geometry = (raw.width, raw.height);
        if geometry.is_some_and(|prior| prior != current_geometry) {
            return Err("The shared source changed size; stop and select it again".into());
        }
        let epoch = *epoch.get_or_insert(raw.captured_at);
        let pts = u64::try_from(raw.captured_at.saturating_duration_since(epoch).as_micros())
            .unwrap_or(u64::MAX)
            .saturating_mul(9)
            / 100;
        let pts = pts.max(previous_pts.saturating_add(1));
        if encoder.is_none() || reused || reconfigure {
            let (width, height) = fit_output_dimensions(raw.width, raw.height)?;
            encoder = Some(
                PortableEncoder::new(portable_codec::Config {
                    width,
                    height,
                    max_fps: FPS,
                    bitrate: desired_bitrate,
                })
                .map_err(|error| error.to_string())?,
            );
            geometry = Some(current_geometry);
            current_bitrate = desired_bitrate;
            configured_at = Instant::now();
        }
        let codec = encoder.as_mut().ok_or("Desktop encoder is unavailable")?;
        if keyframe.swap(false, Ordering::AcqRel) {
            codec.request_keyframe();
        }
        let frame = codec
            .encode(
                PackedFrame {
                    width: raw.width,
                    height: raw.height,
                    format: match raw.pixel_format {
                        PixelFormat::Rgba => portable_codec::PixelFormat::Rgba,
                        PixelFormat::Bgra => portable_codec::PixelFormat::Bgra,
                    },
                    bytes: &raw.bytes,
                    captured_at: raw.captured_at,
                },
                pts,
            )
            .map_err(|error| error.to_string())?;
        previous_pts = pts;
        let Some(frame) = frame else {
            continue;
        };
        if frame.bytes.len() > MAX_ENCODER_AU {
            return Err("The encoded frame exceeds the supported media packet budget".into());
        }
        if frame.keyframe {
            let (width, height) = fit_output_dimensions(raw.width, raw.height)?;
            let (_, profile) = format_from_first_access_unit(width, height, FPS, &frame.bytes)?;
            if negotiated_profile
                .is_some_and(|expected| !profile_fits_negotiation(expected, profile))
            {
                return Err("The encoder profile changed; reconnect to renegotiate video".into());
            }
            negotiated_profile.get_or_insert(profile);
        }
        let message = if first {
            let (width, height) = fit_output_dimensions(raw.width, raw.height)?;
            let (format, profile) =
                format_from_first_access_unit(width, height, FPS, &frame.bytes)?;
            first = false;
            EncoderOutput::Ready {
                format,
                profile,
                frame,
            }
        } else {
            awaiting_live_frame = false;
            EncoderOutput::Frame(frame)
        };
        // Complete dependent access units retain order. Backpressure leaves only
        // the capture queue replacing raw frames, never arbitrary H.264 deltas.
        if !send_output(output, message, stop) {
            return Ok(());
        }
    }
    Ok(())
}

enum Command {
    Answer(Description, oneshot::Sender<Result<(), String>>),
    Pause(oneshot::Sender<Result<InputReleaseReport, String>>),
    Resume,
}

#[derive(Default)]
struct Resources {
    reservation: Option<HostReservation>,
    platform: Option<Box<dyn HostPlatform>>,
    encoder: Option<EncoderWorker>,
    encoder_output: Option<mpsc::Receiver<EncoderOutput>>,
    transport: Option<TransportSession>,
    input: Option<InputHost<BoxedInputSink>>,
    input_capability_revoked: bool,
    cleanup_transferred: bool,
    terminal_release_completed: bool,
    release: Option<InputReleaseReport>,
    capture_to_encode_us: Option<u64>,
    errors: Vec<String>,
}

fn retain_error(errors: &mut Vec<String>, error: String) {
    if !errors.contains(&error) && errors.len() < 16 {
        errors.push(error);
    }
}

fn release_report(report: &ReleaseReport, before: (usize, usize)) -> InputReleaseReport {
    InputReleaseReport {
        released_keys: before.0.saturating_sub(report.unreleased_keys),
        released_buttons: before.1.saturating_sub(report.unreleased_buttons),
        unreleased_keys: report.unreleased_keys,
        unreleased_buttons: report.unreleased_buttons,
        unreleased_transient: report.unreleased_transient,
        errors: report.errors.clone(),
    }
}

impl Resources {
    fn retain_release(&mut self, report: InputReleaseReport) {
        if let Some(previous) = &mut self.release {
            previous.released_keys = previous.released_keys.saturating_add(report.released_keys);
            previous.released_buttons = previous
                .released_buttons
                .saturating_add(report.released_buttons);
            previous.unreleased_keys = report.unreleased_keys;
            previous.unreleased_buttons = report.unreleased_buttons;
            previous.unreleased_transient = report.unreleased_transient;
            for error in report.errors {
                retain_error(&mut previous.errors, error);
            }
        } else {
            self.release = Some(report);
        }
    }

    async fn cleanup(&mut self) -> ShutdownReport {
        // Stop media admission before a potentially slow key-release attempt.
        // Capture permission stays alive until input cleanup has completed.
        if let Some(encoder) = &self.encoder {
            encoder.request_stop();
        }
        self.encoder_output.take();
        if let Some(transport) = &self.transport
            && let Err(error) = transport.stop_sending_media(transport.binding())
        {
            retain_error(&mut self.errors, error);
        }
        if !self.terminal_release_completed
            && let Some(input) = &mut self.input
        {
            let before = input.held_count();
            let report = input.shutdown().await;
            let complete = report.is_complete();
            self.retain_release(release_report(&report, before));
            if complete {
                self.input = None;
            }
        }
        // Even a failed or stalled peer must not delay the native release
        // attempt. The synchronous admission close above already stops video.
        if let Some(transport) = &mut self.transport
            && let Err(error) = transport.stop().await
        {
            retain_error(&mut self.errors, error);
        }
        self.transport = None;
        if let Some(platform) = &mut self.platform {
            platform.request_stop();
        }
        if let Some(encoder) = &mut self.encoder
            && let Err(error) = encoder.join().await
        {
            retain_error(&mut self.errors, error);
        }
        self.encoder = None;
        if let Some(platform) = &mut self.platform {
            if let Err(error) = platform.close().await {
                retain_error(&mut self.errors, error);
            }
            if platform.is_quiescent() {
                self.input_capability_revoked = platform.input_revoked_on_close();
                self.platform = None;
            }
        }
        // Capture closure alone does not release keys injected through global
        // APIs. Keep that ledger for another cleanup attempt. Only a confirmed
        // session revocation makes its input API unavailable for further retry.
        if self.input_capability_revoked {
            self.input = None;
        }
        let jobs_joined =
            self.platform.is_none() && self.encoder.is_none() && self.transport.is_none();
        let mut transfer_failed = false;
        if jobs_joined && self.input.is_some() {
            let report = self.release.clone().unwrap_or_default();
            let transfer = match &mut self.reservation {
                Some(reservation) => reservation.retain(&mut self.input, report),
                None => Err("Native input cleanup has no reserved owner".into()),
            };
            match transfer {
                Ok(()) => self.cleanup_transferred = true,
                Err(error) => {
                    transfer_failed = true;
                    retain_error(
                        &mut self.errors,
                        format!("Native input cleanup owner transfer failed: {error}"),
                    );
                }
            }
        }
        if jobs_joined && self.input.is_none() {
            self.reservation = None;
        }
        ShutdownReport {
            // Transfer failure is an internal ownership error: retain this owner
            // instead of allowing its still-live input ledger to be discarded.
            joined: jobs_joined && !transfer_failed,
            cleanup_pending: !jobs_joined || self.input.is_some() || self.cleanup_transferred,
            input_release: self.release.clone(),
            errors: self.errors.clone(),
        }
    }
}

struct Completion {
    resources: Resources,
    report: ShutdownReport,
}

struct NativeHostMedia {
    commands: mpsc::Sender<Command>,
    events: mpsc::Receiver<MediaEvent>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Completion>>,
    resources: Option<Resources>,
    keyframe: Option<Arc<AtomicBool>>,
    report: ShutdownReport,
}

impl NativeHostMedia {
    fn cleanup_owner(resources: Resources) -> Self {
        let (commands, _) = mpsc::channel(1);
        let (_, events) = mpsc::channel(1);
        let (stop, _) = watch::channel(true);
        Self {
            commands,
            events,
            stop,
            task: None,
            resources: Some(resources),
            keyframe: None,
            report: ShutdownReport::default(),
        }
    }

    async fn fail(resources: Resources, mut message: String) -> StartFailure {
        let mut owner = Self::cleanup_owner(resources);
        owner.report = owner
            .resources
            .as_mut()
            .expect("cleanup resources")
            .cleanup()
            .await;
        if !owner.report.errors.is_empty() {
            message.push_str("; cleanup: ");
            message.push_str(&owner.report.errors.join("; "));
        }
        if let Some(release) = &owner.report.input_release
            && (release.unreleased_keys + release.unreleased_buttons + release.unreleased_transient
                != 0
                || !release.errors.is_empty())
        {
            message.push_str(&format!(
                "; input release incomplete ({} keys, {} buttons, {} transient): {}",
                release.unreleased_keys,
                release.unreleased_buttons,
                release.unreleased_transient,
                release.errors.join("; ")
            ));
        }
        let cleanup = if owner.report.joined {
            None
        } else {
            Some(Box::new(owner) as Box<dyn LiveMedia>)
        };
        StartFailure { message, cleanup }
    }
}

impl LiveMedia for NativeHostMedia {
    fn next_event(&mut self) -> BoxFuture<'_, Result<MediaEvent, String>> {
        Box::pin(async move { Ok(self.events.recv().await.unwrap_or(MediaEvent::Ended)) })
    }

    fn apply_answer(&mut self, answer: Description) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let (reply, receive) = oneshot::channel();
            self.commands
                .send(Command::Answer(answer, reply))
                .await
                .map_err(|_| "Desktop sharing is closed")?;
            receive
                .await
                .map_err(|_| "Desktop answer was not applied")?
        })
    }

    fn try_input(&mut self, _: Vec<u8>) -> InputAdmission {
        InputAdmission::Closed("This device is sharing its desktop".into())
    }

    fn request_keyframe(&mut self) -> Result<(), String> {
        let flag = self.keyframe.as_ref().ok_or("Desktop sharing is closed")?;
        flag.store(true, Ordering::Release);
        Ok(())
    }

    fn resume_control(&mut self) -> Result<(), String> {
        self.commands
            .try_send(Command::Resume)
            .map_err(|_| "Desktop control is busy or closed".into())
    }

    fn pause_control(&mut self) -> BoxFuture<'_, Result<InputReleaseReport, String>> {
        Box::pin(async move {
            let (reply, receive) = oneshot::channel();
            self.commands
                .send(Command::Pause(reply))
                .await
                .map_err(|_| "Desktop sharing is closed")?;
            receive
                .await
                .map_err(|_| "Desktop input release was not confirmed")?
        })
    }

    fn stop(&mut self) -> BoxFuture<'_, ShutdownReport> {
        Box::pin(async move {
            self.stop.send_replace(true);
            if let Some(task) = self.task.as_mut() {
                let result = task.await;
                self.task = None;
                match result {
                    Ok(completion) => {
                        self.report = completion.report;
                        self.resources = (!self.report.joined).then_some(completion.resources);
                        // run_host already completed this stop attempt. Do not
                        // retry native releases after sending its terminal report.
                        return self.report.clone();
                    }
                    Err(_) => {
                        self.report.joined = false;
                        retain_error(
                            &mut self.report.errors,
                            "Desktop sharing owner did not complete cleanup".into(),
                        );
                        return self.report.clone();
                    }
                }
            }
            if let Some(resources) = &mut self.resources {
                // A later explicit retry may still own a failed capture close
                // and its input capability; retry those releases before closure.
                resources.terminal_release_completed = false;
                self.report = resources.cleanup().await;
                if self.report.joined {
                    self.resources = None;
                }
            }
            self.report.clone()
        })
    }
}

impl Drop for NativeHostMedia {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// The caller awaits platform startup without dropping its future, then forwards
/// the owned result here even when cancellation or route discovery has failed.
pub async fn start_shared_host(
    context: StartContext,
    bind_ip: IpAddr,
    platform: Result<StartedPlatform, PlatformStartFailure>,
    reservation: HostReservation,
) -> Result<StartedHost, StartFailure> {
    let mut resources = Resources {
        reservation: Some(reservation),
        ..Resources::default()
    };
    let started = match platform {
        Ok(started) => started,
        Err(failure) => {
            resources.platform = failure.cleanup;
            return Err(NativeHostMedia::fail(resources, failure.message).await);
        }
    };
    resources.platform = Some(started.owner);
    let binding = context.binding.clone();
    let mut external_stop = context.stop.clone();
    let control_permitted = context.want_control
        && started.input.is_some()
        && (started.grants.keyboard || started.grants.pointer);
    resources.input = started
        .input
        .map(|sink| InputHost::new(control_binding(&binding), sink, started.grants));
    let frames = started.frames;
    if bind_ip.is_unspecified() || bind_ip.is_multicast() {
        return Err(NativeHostMedia::fail(
            resources,
            "Select an available local media route".into(),
        )
        .await);
    }
    if context.provider.account_id != binding.local_account
        || *external_stop.borrow()
        || external_stop.has_changed().is_err()
    {
        return Err(NativeHostMedia::fail(
            resources,
            "The sharing account is no longer current".into(),
        )
        .await);
    }
    if !context.want_control && resources.input.is_some() {
        return Err(NativeHostMedia::fail(
            resources,
            "The capture adapter returned unexpected input permission".into(),
        )
        .await);
    }
    if let Err(error) = resources
        .platform
        .as_mut()
        .expect("platform owner")
        .check_current()
    {
        return Err(NativeHostMedia::fail(resources, error).await);
    }
    let control_capabilities = resources
        .input
        .as_ref()
        .map(|input| {
            let capability = input.capabilities();
            ControlCapabilities {
                committed_text: capability.committed_text,
                key_repeat: capability.key_repeat,
            }
        })
        .unwrap_or_default();
    let (encoder, output) = match EncoderWorker::start(frames) {
        Ok(value) => value,
        Err(error) => return Err(NativeHostMedia::fail(resources, error).await),
    };
    let keyframe = encoder.keyframe.clone();
    resources.encoder = Some(encoder);
    resources.encoder_output = Some(output);
    let first = wait_first_frame(&mut resources, &mut external_stop).await;
    let (format, profile, first_frame) = match first {
        Ok(value) => value,
        Err(error) => return Err(NativeHostMedia::fail(resources, error).await),
    };
    if let Err(error) = resources
        .platform
        .as_mut()
        .expect("platform owner")
        .check_current()
    {
        return Err(NativeHostMedia::fail(resources, error).await);
    }
    if *external_stop.borrow() || external_stop.has_changed().is_err() {
        return Err(NativeHostMedia::fail(resources, "Screen sharing cancelled".into()).await);
    }
    let config = TransportConfig {
        bind_addr: SocketAddr::new(bind_ip, 0),
        peer_routes: Vec::new(),
        h264_profile_level_id: profile,
        initial_bitrate_bps: u64::from(BITRATE),
    };
    // The workspace retains the Provider route owner. This actor receives only
    // its single-consumer datagram channels and joins RTC before route shutdown.
    #[cfg(feature = "provider-route")]
    let transport_start = {
        let mut context = context;
        match context.provider_route.take() {
            Some(io) => transport::start_host_with_provider(binding.clone(), config, io).await,
            None => transport::start_host(binding.clone(), config).await,
        }
    };
    #[cfg(not(feature = "provider-route"))]
    let transport_start = transport::start_host(binding.clone(), config).await;
    let (transport, signal) = match transport_start {
        Ok(value) => value,
        Err(error) => return Err(NativeHostMedia::fail(resources, error).await),
    };
    resources.transport = Some(transport);
    if *external_stop.borrow() || external_stop.has_changed().is_err() {
        return Err(NativeHostMedia::fail(resources, "Screen sharing cancelled".into()).await);
    }
    if let Err(error) = resources
        .platform
        .as_mut()
        .expect("platform owner")
        .check_current()
    {
        return Err(NativeHostMedia::fail(resources, error).await);
    }
    let offer = Description {
        sdp: signal.sdp,
        candidates: vec![signal.local_candidate],
    };
    let (commands, receive) = mpsc::channel(8);
    let (events, event_receive) = mpsc::channel(16);
    let (stop, stop_receive) = watch::channel(false);
    let task = tokio::spawn(run_host(
        resources,
        binding,
        first_frame,
        control_permitted,
        receive,
        events,
        stop_receive,
        external_stop,
    ));
    Ok(StartedHost {
        media: Box::new(NativeHostMedia {
            commands,
            events: event_receive,
            stop,
            task: Some(task),
            resources: None,
            keyframe: Some(keyframe),
            report: ShutdownReport::default(),
        }),
        offer,
        format,
        control_permitted,
        control_capabilities,
    })
}

async fn wait_first_frame(
    resources: &mut Resources,
    stop: &mut watch::Receiver<bool>,
) -> Result<(VideoFormat, u32, EncodedAccessUnit), String> {
    let deadline = tokio::time::Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *stop.borrow() || stop.has_changed().is_err() {
            return Err("Screen sharing cancelled".into());
        }
        resources
            .platform
            .as_mut()
            .ok_or("Missing desktop capture")?
            .check_current()?;
        tokio::select! {
            biased;
            _ = stop.changed() => return Err("Screen sharing cancelled".into()),
            _ = tokio::time::sleep_until(deadline) => return Err("The selected source did not produce a usable frame in time".into()),
            _ = tick.tick() => {}
            output = resources.encoder_output.as_mut().ok_or("Missing encoder output")?.recv() => {
                return match output {
                    Some(EncoderOutput::Ready { format, profile, frame }) => Ok((format, profile, frame)),
                    Some(EncoderOutput::Failed(error)) => Err(error),
                    _ => Err("Desktop encoder closed before its first frame".into()),
                };
            }
        }
    }
}

fn control_binding(binding: &StreamBinding) -> ControlBinding {
    ControlBinding {
        local_account: binding.local_account.clone(),
        remote_account: binding.remote_account.clone(),
        session_id: binding.session_id.clone(),
        generation: binding.generation,
    }
}

fn encoded_frame(binding: &StreamBinding, frame: EncodedAccessUnit) -> EncodedFrame {
    EncodedFrame {
        binding: binding.clone(),
        bytes: frame.bytes,
        pts90k: frame.pts90k,
        keyframe: frame.keyframe,
        captured_at: frame.captured_at,
        encoded_at: frame.encoded_at,
    }
}

fn emit(events: &mpsc::Sender<MediaEvent>, event: MediaEvent) -> Result<(), String> {
    events
        .try_send(event)
        .map_err(|_| "Desktop status consumer stopped or fell behind".into())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep independent lifecycle channels and resources explicit at the task ownership boundary"
)]
async fn run_host(
    mut resources: Resources,
    binding: StreamBinding,
    first_frame: EncodedAccessUnit,
    control_permitted: bool,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<MediaEvent>,
    mut stop: watch::Receiver<bool>,
    mut external_stop: watch::Receiver<bool>,
) -> Completion {
    let result = host_loop(
        &mut resources,
        &binding,
        first_frame,
        control_permitted,
        &mut commands,
        &events,
        &mut stop,
        &mut external_stop,
    )
    .await;
    if let Err(error) = result {
        retain_error(&mut resources.errors, error.clone());
        let _ = emit(&events, MediaEvent::Failed(error));
    }
    let report = resources.cleanup().await;
    let _ = emit(&events, MediaEvent::Ended);
    Completion { resources, report }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Borrow lifecycle channels separately so cancellation and resource cleanup remain explicit"
)]
async fn host_loop(
    resources: &mut Resources,
    binding: &StreamBinding,
    first_frame: EncodedAccessUnit,
    control_permitted: bool,
    commands: &mut mpsc::Receiver<Command>,
    events: &mpsc::Sender<MediaEvent>,
    stop: &mut watch::Receiver<bool>,
    external_stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let mut state = resources
        .transport
        .as_ref()
        .ok_or("Missing desktop transport")?
        .state();
    let mut feedback = resources
        .transport
        .as_ref()
        .ok_or("Missing desktop transport")?
        .encoder_feedback();
    // The negotiation frame supplies SPS/PPS only. The encoder sends a new IDR
    // from the latest known source pixels after connection setup.
    drop(first_frame);
    let mut was_connected = false;
    let mut control_ready = false;
    let mut keyframe_requests = 0;
    let mut last_input_sequence = 0;
    let mut locally_permitted = control_permitted;
    let mut metrics_emitted_at = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    emit(
        events,
        MediaEvent::ControlPermission {
            permitted: control_permitted,
            active: false,
        },
    )?;
    loop {
        if *stop.borrow() || *external_stop.borrow() {
            return graceful_stop(resources, binding, last_input_sequence, events).await;
        }
        let current = state.borrow().clone();
        match current {
            TransportState::Connected if !was_connected => {
                was_connected = true;
                emit(events, MediaEvent::Connected)?;
                let encoder = resources
                    .encoder
                    .as_ref()
                    .ok_or("Missing desktop encoder")?;
                *encoder
                    .activated_at
                    .lock()
                    .map_err(|_| "Desktop encoder state unavailable")? = Some(Instant::now());
                encoder.keyframe.store(true, Ordering::Release);
                encoder.enabled.store(true, Ordering::Release);
            }
            TransportState::Failed(error) => return Err(error),
            TransportState::Closed => return Ok(()),
            _ => {}
        }
        let current_feedback = feedback.borrow().clone();
        if let Some(estimate) = current_feedback.bitrate_bps {
            // Keep headroom for transport overhead; changes recreate the encoder
            // at most once per second and start a complete fresh IDR chain.
            let bitrate = estimate.saturating_mul(4) / 5;
            resources
                .encoder
                .as_ref()
                .ok_or("Missing desktop encoder")?
                .bitrate
                .store(
                    bitrate.clamp(100_000, u64::from(BITRATE)) as u32,
                    Ordering::Release,
                );
        }
        if control_ready != current_feedback.control_ready {
            control_ready = current_feedback.control_ready;
            emit(
                events,
                MediaEvent::ControlReady(control_ready && control_permitted),
            )?;
            if control_ready {
                let active = resources
                    .input
                    .as_ref()
                    .is_some_and(|input| input.status() == ControlStatus::Controlling);
                announce_control(
                    resources,
                    binding,
                    last_input_sequence,
                    locally_permitted,
                    active,
                    events,
                )?;
            }
        }
        if keyframe_requests != current_feedback.keyframe_requests {
            keyframe_requests = current_feedback.keyframe_requests;
            resources
                .encoder
                .as_ref()
                .ok_or("Missing desktop encoder")?
                .keyframe
                .store(true, Ordering::Release);
        }
        enum Wake {
            Stop,
            State,
            Feedback,
            ObserverClosed,
            Tick,
            Control(Option<Vec<u8>>),
            Encode(Option<EncoderOutput>),
            Command(Option<Command>),
        }
        let wake = {
            let transport = resources
                .transport
                .as_ref()
                .ok_or("Missing desktop transport")?;
            let output = resources
                .encoder_output
                .as_mut()
                .ok_or("Missing encoder output")?;
            tokio::select! {
                biased;
                _ = stop.changed() => Wake::Stop,
                _ = external_stop.changed() => Wake::Stop,
                changed = state.changed() => if changed.is_ok() { Wake::State } else { Wake::ObserverClosed },
                command = commands.recv() => Wake::Command(command),
                control = transport.next_control() => Wake::Control(control),
                _ = tick.tick() => Wake::Tick,
                changed = feedback.changed() => if changed.is_ok() { Wake::Feedback } else { Wake::ObserverClosed },
                frame = output.recv() => Wake::Encode(frame),
            }
        };
        match wake {
            Wake::Stop => {
                return graceful_stop(resources, binding, last_input_sequence, events).await;
            }
            Wake::ObserverClosed => return Err("Desktop session observation closed".into()),
            Wake::State | Wake::Feedback => {}
            Wake::Tick => {
                resources
                    .platform
                    .as_mut()
                    .ok_or("Missing desktop capture")?
                    .check_current()?;
                if metrics_emitted_at.elapsed() >= Duration::from_millis(500) {
                    metrics_emitted_at = Instant::now();
                    let feedback = feedback.borrow().clone();
                    emit(
                        events,
                        MediaEvent::Metrics(MediaMetrics {
                            capture_to_encode_us: resources.capture_to_encode_us,
                            send_queue_age_us: feedback.last_send_queue_age.map(duration_micros),
                            receive_to_decode_us: None,
                            dropped_frames: feedback.dropped_frames,
                            transport: feedback.diagnostics.metrics(Instant::now()),
                        }),
                    )?;
                }
                if let Some(input) = &mut resources.input {
                    let before = input.held_count();
                    if let Some(report) = input.tick(Instant::now()).await {
                        let report = release_report(&report, before);
                        resources.retain_release(report.clone());
                        emit(events, MediaEvent::InputReleased(report))?;
                        announce_control(
                            resources,
                            binding,
                            last_input_sequence,
                            locally_permitted,
                            false,
                            events,
                        )?;
                    }
                }
            }
            Wake::Control(Some(bytes)) => {
                apply_control(
                    resources,
                    binding,
                    bytes,
                    events,
                    locally_permitted,
                    &mut last_input_sequence,
                )
                .await?
            }
            Wake::Control(None) => return Err("Desktop control channel closed".into()),
            Wake::Encode(Some(EncoderOutput::Frame(frame))) => {
                submit_frame(resources, binding, frame)?
            }
            Wake::Encode(Some(EncoderOutput::Failed(error))) => return Err(error),
            Wake::Encode(Some(EncoderOutput::Ready { .. })) => {
                return Err("Desktop encoder restarted unexpectedly".into());
            }
            Wake::Encode(None) => return Err("Desktop encoder stopped".into()),
            Wake::Command(Some(Command::Answer(answer, reply))) => {
                let result = resources
                    .transport
                    .as_ref()
                    .ok_or("Missing desktop transport")?
                    .apply_answer(binding, &answer.sdp, answer.candidates)
                    .await;
                let failed = result.clone().err();
                let _ = reply.send(result);
                if let Some(error) = failed {
                    return Err(error);
                }
            }
            Wake::Command(Some(Command::Pause(reply))) => {
                locally_permitted = false;
                if let Some(input) = &mut resources.input {
                    let before = input.held_count();
                    let report = input.pause_locally().await;
                    let report = release_report(&report, before);
                    resources.retain_release(report.clone());
                    let _ = reply.send(Ok(report.clone()));
                    emit(events, MediaEvent::InputReleased(report))?;
                } else {
                    let _ = reply.send(Ok(InputReleaseReport::default()));
                }
                announce_control(
                    resources,
                    binding,
                    last_input_sequence,
                    false,
                    false,
                    events,
                )?;
            }
            Wake::Command(Some(Command::Resume)) => {
                let input = resources
                    .input
                    .as_mut()
                    .ok_or("Desktop control was not granted")?;
                input.enable_locally().map_err(|error| error.to_string())?;
                let active = input.status() == ControlStatus::Controlling;
                locally_permitted = true;
                announce_control(
                    resources,
                    binding,
                    last_input_sequence,
                    true,
                    active,
                    events,
                )?;
            }
            Wake::Command(None) => return Ok(()),
        }
    }
}

/// Stop capture publication and release local input before waiting for the
/// peer. A terminal receipt describes this exact release attempt; later explicit
/// cleanup retries remain separate from this already reported attempt.
async fn graceful_stop(
    resources: &mut Resources,
    binding: &StreamBinding,
    last_input_sequence: u64,
    events: &mpsc::Sender<MediaEvent>,
) -> Result<(), String> {
    if let Some(encoder) = &resources.encoder {
        encoder.request_stop();
    }
    resources.encoder_output.take();
    let media_error = match resources.transport.as_ref() {
        Some(transport) => transport.stop_sending_media(binding).err(),
        None => Some("Desktop media transport is unavailable".into()),
    };

    // No network acknowledgement or flush precedes actual local releases.
    let mut input_was_used = last_input_sequence != 0;
    let report = if let Some(input) = &mut resources.input {
        let before = input.held_count();
        input_was_used |= before.0 != 0 || before.1 != 0;
        let native_report = input.shutdown().await;
        let report = release_report(&native_report, before);
        let complete = native_report.is_complete();
        resources.retain_release(report.clone());
        if complete {
            resources.input = None;
        }
        report
    } else {
        InputReleaseReport::default()
    };
    resources.terminal_release_completed = true;
    let _ = emit(events, MediaEvent::InputReleased(report.clone()));
    let _ = emit(
        events,
        MediaEvent::ControlPermission {
            permitted: false,
            active: false,
        },
    );
    if let Some(error) = media_error {
        return Err(format!(
            "Desktop video stop failed after the local input release attempt: {error}"
        ));
    }
    let transport = resources
        .transport
        .as_ref()
        .ok_or("Desktop media transport is unavailable after the local input release attempt")?;
    if !transport.encoder_feedback().borrow().control_ready {
        // A cancelled offer or never-ready view has no remote input debt.
        return if input_was_used {
            Err("The local input release attempt finished, but the peer could not receive its terminal report".into())
        } else {
            Ok(())
        };
    }

    // Exactly one terminal handshake exists in this authenticated RTC session.
    // This identifier does not consume or reset the ordered InputPacket sequence.
    let stop_id = 1;
    transport
        .send_control(
            binding,
            encode_reply(&ControlReply::HostStopping {
                stop_id,
                sequence: last_input_sequence,
                report,
            })?,
        )
        .map_err(|error| format!("The local input release attempt finished; terminal report delivery is unconfirmed: {error}"))?;
    let deadline = tokio::time::Instant::now() + HOST_STOP_ACK_TIMEOUT;
    let mut drained_sequence = last_input_sequence;
    loop {
        let bytes = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                return Err("The local input release attempt finished; the peer did not acknowledge its terminal report in time".into());
            }
            // Drain already received terminal acknowledgements even if the
            // transport closes immediately afterwards. No input is admitted.
            bytes = transport.next_retained_control() => bytes.ok_or("The local input release attempt finished; the control channel closed before its terminal report was acknowledged")?,
        };
        if let Ok(ControlAck::HostStopped {
            stop_id: received,
            sequence,
        }) = decode_ack(&bytes)
        {
            if received != stop_id || sequence != last_input_sequence {
                return Err("The local input release attempt finished; the peer returned a different terminal acknowledgement".into());
            }
            transport.send_control(
                binding,
                encode_reply(&ControlReply::HostStopConfirmed {
                    stop_id,
                    sequence: last_input_sequence,
                })?,
            )?;
            // This barrier reports local control flushing only. The viewer
            // observes the actual confirmation or retains a delivery warning.
            transport
                .flush_control(binding, HOST_STOP_FLUSH_TIMEOUT)
                .await?;
            return Ok(());
        }
        // A viewer may already have sent input edges before learning of Stop.
        // Drain them in their original order, but never admit input after the
        // local host has closed its input capability and produced the receipt.
        let packet = decode_packet(&bytes)
            .map_err(|error| format!("Terminal acknowledgement was not recognized: {error}"))?;
        let next = drained_sequence
            .checked_add(1)
            .ok_or("Terminal input sequence was exhausted")?;
        if packet.sequence != next {
            return Err("Terminal input sequence was interrupted".into());
        }
        drained_sequence = packet.sequence;
    }
}

fn submit_frame(
    resources: &mut Resources,
    binding: &StreamBinding,
    frame: EncodedAccessUnit,
) -> Result<(), String> {
    resources.capture_to_encode_us = frame
        .encoded_at
        .checked_duration_since(frame.captured_at)
        .map(duration_micros);
    match resources
        .transport
        .as_ref()
        .ok_or("Missing desktop transport")?
        .submit_h264(binding, encoded_frame(binding, frame))?
    {
        SubmitResult::Queued => Ok(()),
        SubmitResult::NeedKeyframe => {
            resources
                .encoder
                .as_ref()
                .ok_or("Missing desktop encoder")?
                .keyframe
                .store(true, Ordering::Release);
            Ok(())
        }
        SubmitResult::Closed => Err("Desktop media queue closed".into()),
    }
}

async fn apply_control(
    resources: &mut Resources,
    binding: &StreamBinding,
    bytes: Vec<u8>,
    events: &mpsc::Sender<MediaEvent>,
    control_permitted: bool,
    last_input_sequence: &mut u64,
) -> Result<(), String> {
    let packet = decode_packet(&bytes).map_err(|error| error.to_string())?;
    let is_resume = matches!(packet.input, InputEvent::Resume);
    *last_input_sequence = packet.sequence;
    let release_sequence =
        matches!(packet.input, InputEvent::ReleaseAll).then_some(packet.sequence);
    let input = resources
        .input
        .as_mut()
        .ok_or("Desktop control was not granted")?;
    let before = input.held_count();
    let prior_status = input.status();
    let result = input.apply(&control_binding(binding), packet).await;
    let status = input.status();
    // A local pause can race a Resume already queued by the viewer. The host
    // permission remains paused while the video and ordered sequence continue.
    if is_resume
        && !control_permitted
        && status == ControlStatus::Paused
        && matches!(result, Err(InputError::NotGranted))
    {
        announce_control(
            resources,
            binding,
            *last_input_sequence,
            false,
            false,
            events,
        )?;
        return Ok(());
    }
    let report = input
        .cleanup_report()
        .map(|report| release_report(report, before));
    if (release_sequence.is_some() || result.is_err())
        && let Some(report) = report.clone()
    {
        resources.retain_release(report.clone());
        emit(events, MediaEvent::InputReleased(report))?;
    }
    if let Some(sequence) = release_sequence {
        let report = report.unwrap_or_default();
        let bytes = encode_reply(&ControlReply::InputReleased { sequence, report })?;
        resources
            .transport
            .as_ref()
            .ok_or("Missing desktop transport")?
            .send_control(binding, bytes)?;
    }
    if status != prior_status {
        announce_control(
            resources,
            binding,
            *last_input_sequence,
            control_permitted,
            status == ControlStatus::Controlling,
            events,
        )?;
    }
    result.map_err(|error| error.to_string())
}

fn announce_control(
    resources: &Resources,
    binding: &StreamBinding,
    sequence: u64,
    permitted: bool,
    active: bool,
    events: &mpsc::Sender<MediaEvent>,
) -> Result<(), String> {
    emit(events, MediaEvent::ControlPermission { permitted, active })?;
    let transport = resources
        .transport
        .as_ref()
        .ok_or("Missing desktop transport")?;
    if transport.encoder_feedback().borrow().control_ready {
        let payload = encode_reply(&ControlReply::ControlState {
            sequence,
            permitted,
            active,
        })?;
        transport.send_control(binding, payload)?;
    }
    Ok(())
}

fn duration_micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "native_host_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "host_runtime_cleanup_tests.rs"]
mod cleanup_tests;

#[cfg(test)]
#[path = "host_stop_tests.rs"]
mod host_stop_tests;
