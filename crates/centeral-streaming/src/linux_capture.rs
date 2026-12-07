#![forbid(unsafe_code)]

use super::capture_buffer::{
    CaptureLimits, LatestFrames, PixelFormat, copy_packed_frame, neutral_frame,
};
use super::portal_lifecycle::{
    PortalControl, PortalObserver, PortalSession, PortalState, SelectionError,
};
use ashpd::{
    WindowIdentifier,
    desktop::{
        PersistMode,
        remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions},
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream},
    },
};
use pipewire as pw;
use pw::{properties::properties, spa};
use std::{
    cell::RefCell,
    future::Future,
    io::Cursor,
    os::fd::OwnedFd,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::watch;

pub use crate::types::StreamBinding as CaptureBinding;

/// The portal is never persisted. Only RemoteDesktop sessions can also own input.
#[must_use = "The coordinator must close the portal after input release and capture teardown"]
pub struct PortalSelection {
    pub binding: CaptureBinding,
    pub session: PortalSession,
    pub node_id: u32,
    /// Compositor coordinates from the portal; not negotiated video pixel dimensions.
    pub logical_size: Option<(u32, u32)>,
    pub keyboard_granted: bool,
    pub pointer_granted: bool,
    remote_fd: Option<OwnedFd>,
    closed: bool,
    observer: PortalObserver,
}

impl PortalSelection {
    pub fn take_remote_fd(&mut self) -> Result<OwnedFd, String> {
        self.remote_fd
            .take()
            .ok_or_else(|| "Capture remote was already consumed".into())
    }

    /// Call after input release-all and capture worker stop/join.
    pub async fn close(&mut self) -> Result<(), String> {
        if self.closed {
            return self.observer.shutdown().await;
        }
        self.remote_fd.take();
        if self.observer.state() != PortalState::Closed {
            self.session
                .close()
                .await
                .map_err(|error| format!("Close sharing session: {error}"))?;
        }
        self.closed = true;
        self.observer.shutdown().await
    }

    pub fn permission_changes(&self) -> watch::Receiver<PortalState> {
        self.observer.changes()
    }

    pub fn permission_is_current(&self) -> bool {
        !self.closed && self.observer.state() == PortalState::Active
    }
}

async fn cancellable<T>(
    stop: &mut watch::Receiver<bool>,
    operation: impl Future<Output = ashpd::Result<T>>,
) -> Result<T, String> {
    if *stop.borrow() {
        return Err("Screen sharing cancelled".into());
    }
    tokio::select! {
        biased;
        _ = stop.changed() => Err("Screen sharing cancelled".into()),
        result = operation => result.map_err(|error| format!("Screen sharing portal: {error}")),
    }
}

async fn permission_ended(changes: &mut watch::Receiver<PortalState>) {
    loop {
        if *changes.borrow() != PortalState::Active {
            return;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

/// Opens one ordinary portal picker for one source plus optional keyboard/pointer grants.
/// The caller owns this future until completion; signal stop instead of aborting the task.
pub async fn select_desktop_with_control(
    binding: CaptureBinding,
    want_control: bool,
    identifier: Option<&WindowIdentifier>,
    stop: watch::Receiver<bool>,
) -> Result<PortalSelection, SelectionError> {
    select_with_portals(
        binding,
        want_control,
        identifier,
        stop,
        Screencast::new(),
        RemoteDesktop::new(),
    )
    .await
}

// Lazy proxy futures keep the view-only path independent of RemoteDesktop entirely.
async fn select_with_portals(
    binding: CaptureBinding,
    want_control: bool,
    identifier: Option<&WindowIdentifier>,
    mut stop: watch::Receiver<bool>,
    screencast: impl Future<Output = ashpd::Result<Screencast>>,
    remote: impl Future<Output = ashpd::Result<RemoteDesktop>>,
) -> Result<PortalSelection, SelectionError> {
    if binding.local_account.is_empty()
        || binding.remote_account.is_empty()
        || binding.session_id.is_empty()
    {
        return Err("A current account and desktop session are required"
            .to_string()
            .into());
    }
    let screencast = cancellable(&mut stop, screencast).await?;
    let cursor_modes = cancellable(&mut stop, screencast.available_cursor_modes()).await?;
    if !cursor_modes.contains(CursorMode::Embedded) {
        return Err(
            "The desktop portal cannot include the pointer in the captured image"
                .to_string()
                .into(),
        );
    }
    // Do not cancel CreateSession halfway through: acquire its handle, then close it on stop.
    // A request for control always uses RemoteDesktop consent; failure is never downgraded.
    let session = if want_control {
        let remote = Arc::new(cancellable(&mut stop, remote).await?);
        let session = Arc::new(
            remote
                .create_session(Default::default())
                .await
                .map_err(|error| format!("Create sharing session: {error}"))?,
        );
        PortalSession::RemoteDesktop(PortalControl { remote, session })
    } else {
        let session = Arc::new(
            screencast
                .create_session(Default::default())
                .await
                .map_err(|error| format!("Create sharing session: {error}"))?,
        );
        PortalSession::ScreenCast(session)
    };
    let observer = match session.observe().await {
        Ok(observer) => observer,
        Err(error) => {
            let mut failure = SelectionError::pending(error, session, None);
            if let Err(close_error) = failure.close_pending().await {
                failure.message.push_str(&format!("; {close_error}"));
            }
            return Err(failure);
        }
    };
    let selected = {
        let mut permission = observer.changes();
        let request = async {
            let sources = SelectSourcesOptions::default()
                .set_sources(SourceType::Monitor | SourceType::Window)
                .set_multiple(false)
                .set_cursor_mode(CursorMode::Embedded);
            let (node_id, logical_size, keyboard_granted, pointer_granted) = match &session {
                PortalSession::ScreenCast(session) => {
                    cancellable(
                        &mut stop,
                        screencast
                            .select_sources(session, sources.set_persist_mode(PersistMode::DoNot)),
                    )
                    .await?
                    .response()
                    .map_err(|error| format!("Screen selection: {error}"))?;
                    let response = cancellable(
                        &mut stop,
                        screencast.start(session, identifier, Default::default()),
                    )
                    .await?
                    .response()
                    .map_err(|error| format!("Start screen sharing: {error}"))?;
                    let (node_id, logical_size) = selected_stream(response.streams())?;
                    (node_id, logical_size, false, false)
                }
                PortalSession::RemoteDesktop(control) => {
                    cancellable(
                        &mut stop,
                        control.remote.select_devices(
                            &control.session,
                            SelectDevicesOptions::default()
                                .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
                                .set_persist_mode(PersistMode::DoNot),
                        ),
                    )
                    .await?
                    .response()
                    .map_err(|error| format!("Input selection: {error}"))?;
                    // Combined RemoteDesktop sessions set persistence only in SelectDevices.
                    cancellable(
                        &mut stop,
                        screencast.select_sources(&control.session, sources),
                    )
                    .await?
                    .response()
                    .map_err(|error| format!("Screen selection: {error}"))?;
                    let response = cancellable(
                        &mut stop,
                        control
                            .remote
                            .start(&control.session, identifier, Default::default()),
                    )
                    .await?
                    .response()
                    .map_err(|error| format!("Start screen sharing: {error}"))?;
                    let (node_id, logical_size) = selected_stream(response.streams())?;
                    (
                        node_id,
                        logical_size,
                        response.devices().contains(DeviceType::Keyboard),
                        response.devices().contains(DeviceType::Pointer),
                    )
                }
            };
            let remote_fd = match &session {
                PortalSession::ScreenCast(session) => {
                    cancellable(
                        &mut stop,
                        screencast.open_pipe_wire_remote(session, Default::default()),
                    )
                    .await?
                }
                PortalSession::RemoteDesktop(control) => {
                    cancellable(
                        &mut stop,
                        screencast.open_pipe_wire_remote(&control.session, Default::default()),
                    )
                    .await?
                }
            };
            Ok((
                node_id,
                logical_size,
                keyboard_granted,
                pointer_granted,
                remote_fd,
            ))
        };
        tokio::select! {
            biased;
            _ = permission_ended(&mut permission) => {
                Err("Screen sharing permission ended during selection".into())
            }
            result = request => result,
        }
    };
    let selected = if observer.state() != PortalState::Active || *stop.borrow() {
        Err("Screen sharing permission ended before capture started".into())
    } else {
        selected
    };
    match selected {
        Ok((node_id, logical_size, keyboard_granted, pointer_granted, remote_fd)) => {
            Ok(PortalSelection {
                binding,
                session,
                node_id,
                logical_size,
                keyboard_granted,
                pointer_granted,
                remote_fd: Some(remote_fd),
                closed: false,
                observer,
            })
        }
        Err(error) => {
            let mut failure = SelectionError::pending(error, session, Some(observer));
            if let Err(close_error) = failure.close_pending().await {
                failure.message.push_str(&format!("; {close_error}"));
            }
            Err(failure)
        }
    }
}

fn selected_stream(streams: &[Stream]) -> Result<(u32, Option<(u32, u32)>), String> {
    if streams.len() != 1 {
        return Err("Select exactly one screen or window".into());
    }
    let stream = &streams[0];
    let node_id = stream.pipe_wire_node_id();
    if node_id == u32::MAX {
        return Err("The portal did not return a usable capture stream".into());
    }
    let logical_size = stream
        .size()
        .and_then(|(width, height)| Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?)))
        .filter(|(width, height)| *width > 0 && *height > 0);
    Ok((node_id, logical_size))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureStatus {
    Negotiating,
    Streaming {
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
    },
    Stopped,
    Failed(String),
}

#[must_use = "The coordinator must stop and join the capture worker"]
pub struct CaptureWorker {
    pub binding: CaptureBinding,
    pub frames: LatestFrames,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<CaptureStatus>>,
    control_geometry_valid: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<(), String>>>,
}

impl CaptureWorker {
    pub fn start(
        binding: CaptureBinding,
        remote_fd: OwnedFd,
        node_id: u32,
        limits: CaptureLimits,
    ) -> Result<Self, String> {
        let limits = limits.validate()?;
        let frames = LatestFrames::default();
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(CaptureStatus::Negotiating));
        let control_geometry_valid = Arc::new(AtomicBool::new(true));
        let worker_frames = frames.clone();
        let worker_stop = stop.clone();
        let worker_status = status.clone();
        let worker_geometry = control_geometry_valid.clone();
        let worker = thread::Builder::new()
            .name("centeral-screen-capture".into())
            .spawn(move || {
                let result = capture_worker(
                    remote_fd,
                    node_id,
                    limits,
                    &worker_stop,
                    &worker_frames,
                    &worker_status,
                    &worker_geometry,
                );
                worker_geometry.store(false, Ordering::Release);
                worker_frames.close();
                if let Ok(mut status) = worker_status.lock() {
                    *status = match &result {
                        Ok(()) => CaptureStatus::Stopped,
                        Err(error) => CaptureStatus::Failed(error.clone()),
                    };
                }
                result
            })
            .map_err(|error| format!("Start capture worker: {error}"))?;
        Ok(Self {
            binding,
            frames,
            stop,
            status,
            control_geometry_valid,
            worker: Some(worker),
        })
    }

    pub fn status(&self) -> CaptureStatus {
        self.status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|_| CaptureStatus::Failed("Capture status unavailable".into()))
    }

    /// Resizing invalidates the portal's old input geometry until a fresh selection supplies it.
    pub fn input_geometry_validity(&self) -> Arc<AtomicBool> {
        self.control_geometry_valid.clone()
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.control_geometry_valid.store(false, Ordering::Release);
        self.frames.close();
    }

    /// Blocking join; call on an owned background task, never the UI thread.
    pub fn stop_and_join(mut self) -> Result<(), String> {
        self.request_stop();
        self.join()
    }

    fn join(&mut self) -> Result<(), String> {
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| "Capture worker panicked".to_string())?,
            None => Ok(()),
        }
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.request_stop();
        let _ = self.join();
    }
}

struct UserData {
    format: Option<(u32, u32, PixelFormat, bool)>,
    received_frame: bool,
    terminal: Rc<RefCell<Option<String>>>,
    frames: LatestFrames,
    limits: CaptureLimits,
    control_geometry_valid: Arc<AtomicBool>,
}

impl UserData {
    fn fail(&self, message: String) {
        self.control_geometry_valid.store(false, Ordering::Release);
        *self.terminal.borrow_mut() = Some(message);
    }
}

fn capture_worker(
    remote_fd: OwnedFd,
    node_id: u32,
    limits: CaptureLimits,
    stop: &AtomicBool,
    frames: &LatestFrames,
    status: &Arc<Mutex<CaptureStatus>>,
    control_geometry_valid: &Arc<AtomicBool>,
) -> Result<(), String> {
    let main_loop = pw::main_loop::MainLoopBox::new(None)
        .map_err(|error| format!("Initialize PipeWire: {error}"))?;
    let context = pw::context::ContextBox::new(main_loop.loop_(), None)
        .map_err(|error| format!("Create capture context: {error}"))?;
    let core = context
        .connect_fd(remote_fd, None)
        .map_err(|error| format!("Connect selected capture remote: {error}"))?;
    let terminal = Rc::new(RefCell::new(None));
    let core_terminal = terminal.clone();
    let core_geometry = control_geometry_valid.clone();
    let core_listener = core
        .add_listener_local()
        .error(move |_, _, _, message| {
            core_geometry.store(false, Ordering::Release);
            *core_terminal.borrow_mut() = Some(format!("The capture connection failed: {message}"));
        })
        .register();
    let stream = pw::stream::StreamBox::new(
        &core,
        "Centeral desktop sharing",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|error| format!("Create selected capture stream: {error}"))?;
    let status_for_frame = status.clone();
    let listener = stream
        .add_local_listener_with_user_data(UserData {
            format: None,
            received_frame: false,
            terminal: terminal.clone(),
            frames: frames.clone(),
            limits,
            control_geometry_valid: control_geometry_valid.clone(),
        })
        .state_changed(|_, data, old, new| {
            use pw::stream::StreamState;
            match new {
                StreamState::Error(error) => {
                    data.fail(format!("Capture source: {error}"));
                }
                StreamState::Unconnected if !matches!(old, StreamState::Unconnected) => {
                    data.fail("The selected capture source was closed".into());
                }
                StreamState::Paused if data.received_frame => {
                    data.fail("The selected capture source stopped producing frames".into());
                }
                _ => {}
            }
        })
        .param_changed(|_, data, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                data.format = None;
                if data.received_frame {
                    data.fail("The selected source stopped publishing its video format".into());
                }
                return;
            };
            let mut raw = spa::param::video::VideoInfoRaw::default();
            if raw.parse(param).is_err() {
                data.fail("The source returned an unsupported video format".into());
                return;
            }
            use spa::param::video::VideoFormat;
            let (pixel_format, unused_alpha) = match raw.format() {
                VideoFormat::BGRA => (PixelFormat::Bgra, false),
                VideoFormat::BGRx => (PixelFormat::Bgra, true),
                VideoFormat::RGBA => (PixelFormat::Rgba, false),
                VideoFormat::RGBx => (PixelFormat::Rgba, true),
                _ => {
                    data.fail("The source cannot provide mapped RGB video".into());
                    return;
                }
            };
            let size = raw.size();
            if let Err(error) = data.limits.packed_len(size.width, size.height) {
                data.fail(error);
                return;
            }
            if data
                .format
                .is_some_and(|(width, height, _, _)| width != size.width || height != size.height)
            {
                data.control_geometry_valid.store(false, Ordering::Release);
            }
            data.format = Some((size.width, size.height, pixel_format, unused_alpha));
        })
        .process(move |stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            // Return older raw buffers promptly; bound the work if the producer remains busy.
            for _ in 0..63 {
                let Some(newer) = stream.dequeue_buffer() else {
                    break;
                };
                buffer = newer;
            }
            if data.terminal.borrow().is_some() {
                return;
            }
            let Some((width, height, pixel_format, unused_alpha)) = data.format else {
                return;
            };
            let planes = buffer.datas_mut();
            if planes.len() != 1 {
                data.fail("The source returned an unsupported multi-plane image".into());
                return;
            }
            let plane = &mut planes[0];
            let chunk = plane.chunk();
            if chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) {
                return;
            }
            let offset = chunk.offset() as usize;
            let chunk_size = chunk.size() as usize;
            let stride = chunk.stride();
            // SPA's EMPTY bit means neutral (black) media; libspa 0.10 retains but does not name it.
            const SPA_CHUNK_EMPTY: i32 = 1 << 1;
            let empty = chunk.flags().bits() & SPA_CHUNK_EMPTY != 0;
            let frame = if empty {
                neutral_frame(width, height, pixel_format, data.limits)
            } else {
                if chunk_size == 0 {
                    return;
                }
                let Some(mapped) = plane.data() else {
                    data.fail("The capture source does not expose CPU-mapped frames".into());
                    return;
                };
                copy_packed_frame(
                    mapped,
                    offset,
                    chunk_size,
                    stride,
                    width,
                    height,
                    pixel_format,
                    unused_alpha,
                    data.limits,
                )
            };
            match frame {
                Ok(frame) => {
                    data.received_frame = true;
                    if let Err(error) = data.frames.put(frame) {
                        data.fail(error);
                    } else if let Ok(mut status) = status_for_frame.lock() {
                        *status = CaptureStatus::Streaming {
                            width,
                            height,
                            pixel_format,
                        };
                    }
                }
                Err(error) => data.fail(error),
            }
        })
        .register()
        .map_err(|error| format!("Observe capture stream: {error}"))?;

    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::RGBA,
            spa::param::video::VideoFormat::RGBx
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: limits.max_width.min(1280),
                height: limits.max_height.min(720)
            },
            spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            spa::utils::Rectangle {
                width: limits.max_width,
                height: limits.max_height
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction {
                num: limits.max_fps,
                denom: 1
            },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction {
                num: limits.max_fps,
                denom: 1
            }
        )
    );
    let serialized = spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &spa::pod::Value::Object(format),
    )
    .map_err(|error| format!("Prepare video negotiation: {error:?}"))?
    .0
    .into_inner();
    let pod = spa::pod::Pod::from_bytes(&serialized).ok_or("Invalid video negotiation")?;
    let mut params = [pod];
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::DONT_RECONNECT,
            &mut params,
        )
        .map_err(|error| format!("Connect selected screen: {error}"))?;
    let started = Instant::now();
    let result = loop {
        if stop.load(Ordering::Acquire) {
            break Ok(());
        }
        if let Some(error) = terminal.borrow_mut().take() {
            break Err(error);
        }
        if started.elapsed() > Duration::from_secs(15)
            && matches!(status.lock().as_deref(), Ok(CaptureStatus::Negotiating))
        {
            break Err("The selected source did not deliver a video frame".into());
        }
        let dispatched = main_loop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(25)));
        if dispatched < 0 {
            break Err("The capture connection closed".into());
        }
    };
    let disconnected = stream
        .disconnect()
        .map_err(|error| format!("Disconnect capture stream: {error}"));
    drop(listener);
    drop(core_listener);
    result.and(disconnected)
}

// Private-bus protocol regressions do not qualify native capture.
#[cfg(test)]
mod private_portal_protocol_tests {
    use super::*;
    use ashpd::zbus::{
        self,
        connection::Builder,
        fdo,
        message::Header,
        zvariant::{OwnedObjectPath, OwnedValue, Value},
    };
    use std::{
        collections::HashMap,
        fs, io,
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
        process::{Child, Command, Stdio},
        sync::atomic::AtomicUsize,
    };

    type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
    type Options = HashMap<String, OwnedValue>;
    const DESKTOP: &str = "/org/freedesktop/portal/desktop";
    const DESTINATION: &str = "org.freedesktop.portal.Desktop";

    // No standard session-bus configuration, includes, service directories, or activation.
    // Both clients use the exact address below; the process environment is untouched.
    struct PrivateBus {
        directory: PathBuf,
        address: String,
        child: Option<Child>,
        removed: bool,
    }

    struct TerminateHelper(Child);
    impl Drop for TerminateHelper {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            let _ = self.0.kill();
            if !matches!(
                PrivateBus::reap(&mut self.0, Duration::from_secs(2)),
                Ok(true)
            ) {
                eprintln!(
                    "PRIVATE_PORTAL_TERMINATE_HELPER_NOT_REAPED: pid={}",
                    self.0.id()
                );
            }
        }
    }

    impl PrivateBus {
        fn start() -> TestResult<Self> {
            static SERIAL: AtomicUsize = AtomicUsize::new(0);
            let directory = PathBuf::from(format!(
                "/tmp/centeral-portal-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&directory)?;
            let mut bus = Self {
                address: format!("unix:path={}/bus", directory.display()),
                directory,
                child: None,
                removed: false,
            };
            let config = bus.directory.join("bus.conf");
            fs::write(
                &config,
                format!(
                    r#"<busconfig>
<type>session</type><listen>{}</listen><auth>EXTERNAL</auth>
<policy context="default"><allow user="*"/><allow own="*"/>
<allow send_destination="*"/><allow receive_sender="*"/></policy>
</busconfig>"#,
                    bus.address
                ),
            )?;
            let errors = fs::File::create(bus.directory.join("daemon.stderr"))?;
            bus.child = Some(
                Command::new("dbus-daemon")
                    .arg("--nofork")
                    .arg("--nopidfile")
                    .arg(format!("--config-file={}", config.display()))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(errors)
                    .spawn()?,
            );
            Ok(bus)
        }

        async fn connect(&mut self) -> TestResult<zbus::Connection> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = self.child.as_mut().expect("owned daemon").try_wait()? {
                    return Err(format!(
                        "private daemon exited {status}: {}",
                        fs::read_to_string(self.directory.join("daemon.stderr"))?
                    )
                    .into());
                }
                match tokio::time::timeout(
                    Duration::from_millis(200),
                    Builder::address(self.address.as_str())?.build(),
                )
                .await
                {
                    Ok(Ok(connection)) => return Ok(connection),
                    _ if Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    result => return Err(format!("private bus not ready: {result:?}").into()),
                }
            }
        }

        fn reap(child: &mut Child, duration: Duration) -> io::Result<bool> {
            let deadline = Instant::now() + duration;
            loop {
                if child.try_wait()?.is_some() {
                    return Ok(true);
                }
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn stop(&mut self) -> TestResult<()> {
            let Some(child) = self.child.as_mut() else {
                return Ok(());
            };
            if child.try_wait()?.is_some() {
                self.child = None;
                return Ok(());
            }
            // The unreaped Child pins this exact PID. Never signal a name or process group.
            let normal: TestResult<()> = (|| {
                let mut terminate = TerminateHelper(
                    Command::new("/bin/kill")
                        .arg("-TERM")
                        .arg(child.id().to_string())
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()?,
                );
                if !Self::reap(&mut terminate.0, Duration::from_secs(2))? {
                    return Err("normal termination helper timed out".into());
                }
                if !Self::reap(child, Duration::from_secs(2))? {
                    return Err("private daemon missed normal shutdown".into());
                }
                Ok(())
            })();
            if normal.is_ok() {
                self.child = None;
                return Ok(());
            }
            let pid = child.id();
            let signal = child.kill();
            let joined = Self::reap(child, Duration::from_secs(2));
            if matches!(&joined, Ok(true)) {
                self.child = None;
            }
            Err(format!("private daemon {pid} normal shutdown failed: {normal:?}; emergency signal={signal:?}, joined={joined:?}").into())
        }

        fn finish(&mut self) -> TestResult<()> {
            self.stop()?;
            fs::remove_dir_all(&self.directory)?;
            self.removed = true;
            Ok(())
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            if let Err(error) = self.stop() {
                eprintln!("PRIVATE_PORTAL_CLEANUP_FAILED: {error}");
            }
            if self.child.is_none() && !self.removed {
                if let Err(error) = fs::remove_dir_all(&self.directory) {
                    eprintln!("PRIVATE_PORTAL_DIRECTORY_CLEANUP_FAILED: {error}");
                }
            } else if self.child.is_some() {
                eprintln!(
                    "PRIVATE_PORTAL_CHILD_NOT_REAPED: directory={}",
                    self.directory.display()
                );
            }
        }
    }

    #[derive(Default)]
    struct Trace {
        calls: Vec<&'static str>,
        sessions: Vec<String>,
        closes: Vec<String>,
        source_options: Vec<(u32, bool, u32, u32)>,
        fail_start: bool,
        fail_close: bool,
    }
    struct FakeScreenCast(Arc<Mutex<Trace>>);
    struct FakeSession {
        path: String,
        trace: Arc<Mutex<Trace>>,
    }

    fn invalid(error: impl std::fmt::Display) -> fdo::Error {
        fdo::Error::Failed(error.to_string())
    }

    fn token_path(
        header: &Header<'_>,
        options: &Options,
        kind: &str,
        token: &str,
    ) -> fdo::Result<OwnedObjectPath> {
        let sender = header.sender().ok_or_else(|| invalid("missing sender"))?;
        let token = <&str>::try_from(
            options
                .get(token)
                .ok_or_else(|| invalid("missing handle token"))?,
        )
        .map_err(invalid)?;
        OwnedObjectPath::try_from(format!(
            "{DESKTOP}/{kind}/{}/{token}",
            sender.as_str().trim_start_matches(':').replace('.', "_")
        ))
        .map_err(invalid)
    }

    async fn respond(
        connection: &zbus::Connection,
        header: &Header<'_>,
        options: &Options,
        code: u32,
        results: HashMap<&str, Value<'_>>,
    ) -> fdo::Result<OwnedObjectPath> {
        let path = token_path(header, options, "request", "handle_token")?;
        connection
            .emit_signal(
                header.sender().map(|name| name.as_str()),
                path.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(code, results),
            )
            .await
            .map_err(invalid)?;
        Ok(path)
    }

    #[zbus::interface(name = "org.freedesktop.portal.Session", crate = "ashpd::zbus")]
    impl FakeSession {
        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            1
        }

        async fn close(
            &self,
            #[zbus(connection)] connection: &zbus::Connection,
        ) -> fdo::Result<()> {
            let fail = {
                let mut trace = self.trace.lock().unwrap();
                trace.closes.push(self.path.clone());
                std::mem::take(&mut trace.fail_close)
            };
            if fail {
                return Err(invalid("injected first Close failure"));
            }
            connection
                .emit_signal(
                    None::<&str>,
                    self.path.as_str(),
                    "org.freedesktop.portal.Session",
                    "Closed",
                    &HashMap::<String, OwnedValue>::new(),
                )
                .await
                .map_err(invalid)
        }
    }

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast", crate = "ashpd::zbus")]
    impl FakeScreenCast {
        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            4
        }
        #[zbus(property)]
        fn available_cursor_modes(&self) -> u32 {
            2
        }
        #[zbus(property)]
        fn available_source_types(&self) -> u32 {
            3
        }

        async fn create_session(
            &self,
            options: Options,
            #[zbus(header)] header: Header<'_>,
            #[zbus(connection)] connection: &zbus::Connection,
        ) -> fdo::Result<OwnedObjectPath> {
            let session = token_path(&header, &options, "session", "session_handle_token")?;
            {
                let mut trace = self.0.lock().unwrap();
                trace.calls.push("CreateSession");
                trace.sessions.push(session.to_string());
            }
            connection
                .object_server()
                .at(
                    session.as_str(),
                    FakeSession {
                        path: session.to_string(),
                        trace: self.0.clone(),
                    },
                )
                .await
                .map_err(invalid)?;
            respond(
                connection,
                &header,
                &options,
                0,
                HashMap::from([("session_handle", Value::from(session.as_str()))]),
            )
            .await
        }

        async fn select_sources(
            &self,
            session: OwnedObjectPath,
            options: Options,
            #[zbus(header)] header: Header<'_>,
            #[zbus(connection)] connection: &zbus::Connection,
        ) -> fdo::Result<OwnedObjectPath> {
            let number = |name| {
                u32::try_from(
                    options
                        .get(name)
                        .ok_or_else(|| invalid("missing source option"))?,
                )
                .map_err(invalid)
            };
            let multiple = bool::try_from(
                options
                    .get("multiple")
                    .ok_or_else(|| invalid("missing multiple"))?,
            )
            .map_err(invalid)?;
            let configuration = (
                number("types")?,
                multiple,
                number("cursor_mode")?,
                number("persist_mode")?,
            );
            {
                let mut trace = self.0.lock().unwrap();
                if !trace.sessions.iter().any(|path| path == session.as_str()) {
                    return Err(invalid("unexpected session"));
                }
                trace.calls.push("SelectSources");
                trace.source_options.push(configuration);
            }
            respond(connection, &header, &options, 0, HashMap::new()).await
        }

        async fn start(
            &self,
            session: OwnedObjectPath,
            parent_window: String,
            options: Options,
            #[zbus(header)] header: Header<'_>,
            #[zbus(connection)] connection: &zbus::Connection,
        ) -> fdo::Result<OwnedObjectPath> {
            let fail = {
                let mut trace = self.0.lock().unwrap();
                if !parent_window.is_empty()
                    || !trace.sessions.iter().any(|path| path == session.as_str())
                {
                    return Err(invalid("unexpected Start binding"));
                }
                trace.calls.push("Start");
                trace.fail_start
            };
            if fail {
                return respond(connection, &header, &options, 2, HashMap::new()).await;
            }
            let properties = HashMap::from([
                ("size", Value::from((640_i32, 480_i32))),
                ("source_type", Value::from(1_u32)),
            ]);
            let streams = Value::from(vec![(71_u32, properties)]);
            respond(
                connection,
                &header,
                &options,
                0,
                HashMap::from([("streams", streams)]),
            )
            .await
        }

        async fn open_pipe_wire_remote(
            &self,
            session: OwnedObjectPath,
            _options: Options,
        ) -> fdo::Result<zbus::zvariant::OwnedFd> {
            {
                let mut trace = self.0.lock().unwrap();
                if !trace.sessions.iter().any(|path| path == session.as_str()) {
                    return Err(invalid("unexpected remote binding"));
                }
                trace.calls.push("OpenPipeWireRemote");
            }
            // Inert descriptor tests ownership only. It never reaches CaptureWorker.
            let fd: OwnedFd = fs::File::open("/dev/null").map_err(invalid)?.into();
            Ok(fd.into())
        }
    }

    fn binding() -> CaptureBinding {
        CaptureBinding {
            local_account: "owned-local".into(),
            remote_account: "owned-remote".into(),
            session_id: "owned-protocol".into(),
            generation: 1,
        }
    }

    async fn checks(client: &zbus::Connection, trace: &Arc<Mutex<Trace>>) -> TestResult<()> {
        let (stop, stopped) = watch::channel(false);
        let remote_polls = AtomicUsize::new(0);
        let remote = async {
            remote_polls.fetch_add(1, Ordering::Relaxed);
            Err::<RemoteDesktop, ashpd::Error>(
                zbus::Error::Failure("RemoteDesktop must not be polled for view-only".into())
                    .into(),
            )
        };
        let mut selected = select_with_portals(
            binding(),
            false,
            None,
            stopped.clone(),
            Screencast::with_connection(client.clone()),
            remote,
        )
        .await?;
        assert_eq!(remote_polls.load(Ordering::Relaxed), 0);
        assert_eq!(selected.node_id, 71);
        assert_eq!(selected.logical_size, Some((640, 480)));
        assert!(!selected.keyboard_granted && !selected.pointer_granted);
        assert!(selected.session.control().is_none());
        let weak = match &selected.session {
            PortalSession::ScreenCast(session) => Arc::downgrade(session),
            PortalSession::RemoteDesktop(_) => panic!("view-only acquired RemoteDesktop"),
        };
        assert!(selected.permission_is_current());
        let permission = selected.permission_changes();
        trace.lock().unwrap().fail_close = true;
        assert!(selected.close().await.is_err());
        assert!(weak.upgrade().is_some());
        assert!(selected.permission_is_current());
        assert!(permission.has_changed().is_ok());
        selected.close().await?;
        assert!(!selected.permission_is_current());
        assert!(
            permission.has_changed().is_err(),
            "observer sender survives completed shutdown"
        );
        drop(selected);
        assert!(
            weak.upgrade().is_none(),
            "session owner survives closure and drop"
        );
        {
            let state = trace.lock().unwrap();
            assert_eq!(
                state.calls,
                [
                    "CreateSession",
                    "SelectSources",
                    "Start",
                    "OpenPipeWireRemote"
                ]
            );
            assert_eq!(state.source_options, [(3, false, 2, 0)]);
            assert_eq!(
                state.closes,
                [state.sessions[0].clone(), state.sessions[0].clone()]
            );
        }

        // Selection failure must retain the very same session when its first Close fails.
        {
            let mut state = trace.lock().unwrap();
            state.fail_start = true;
            state.fail_close = true;
        }
        let mut failure = match select_with_portals(
            binding(),
            false,
            None,
            stopped.clone(),
            Screencast::with_connection(client.clone()),
            async { panic!("view-only polled RemoteDesktop") },
        )
        .await
        {
            Ok(mut unexpected) => {
                unexpected.close().await?;
                return Err("injected Start failure unexpectedly succeeded".into());
            }
            Err(error) => error,
        };
        assert!(failure.needs_close());
        failure.close_pending().await?;
        assert!(!failure.needs_close());
        failure.close_pending().await?;
        {
            let state = trace.lock().unwrap();
            assert_eq!(state.sessions.len(), 2);
            assert_eq!(
                &state.closes[2..],
                &[state.sessions[1].clone(), state.sessions[1].clone()]
            );
            assert_eq!(
                state
                    .calls
                    .iter()
                    .filter(|call| **call == "OpenPipeWireRemote")
                    .count(),
                1
            );
        }

        // Control failure is explicit; no standalone CreateSession fallback is permitted.
        let control_polls = AtomicUsize::new(0);
        let failure = match select_with_portals(
            binding(),
            true,
            None,
            stopped,
            Screencast::with_connection(client.clone()),
            async {
                control_polls.fetch_add(1, Ordering::Relaxed);
                Err::<RemoteDesktop, ashpd::Error>(
                    zbus::Error::Failure("injected control proxy failure".into()).into(),
                )
            },
        )
        .await
        {
            Ok(mut unexpected) => {
                unexpected.close().await?;
                return Err("control proxy failure unexpectedly succeeded".into());
            }
            Err(error) => error,
        };
        assert_eq!(control_polls.load(Ordering::Relaxed), 1);
        assert!(failure.message.contains("injected control proxy failure"));
        assert!(!failure.needs_close());
        assert_eq!(trace.lock().unwrap().sessions.len(), 2);
        drop(stop);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires owned dbus-daemon and /bin/kill; run explicitly, protocol evidence only"]
    async fn owned_private_bus_view_only_selection_and_close_retry() -> TestResult<()> {
        let mut bus = PrivateBus::start()?;
        let service = bus.connect().await?;
        let trace = Arc::new(Mutex::new(Trace::default()));
        service
            .object_server()
            .at(DESKTOP, FakeScreenCast(trace.clone()))
            .await?;
        service.request_name(DESTINATION).await?;
        let client = bus.connect().await?;
        let result = tokio::time::timeout(Duration::from_secs(15), checks(&client, &trace)).await;
        // Preserve the checks result while closing both explicitly owned connections.
        let client_close = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
        let service_close = tokio::time::timeout(Duration::from_secs(2), service.close()).await;
        let daemon_close = bus.finish();
        let failures = [
            (
                "checks",
                matches!(&result, Ok(Ok(()))),
                format!("{result:?}"),
            ),
            (
                "client close",
                matches!(&client_close, Ok(Ok(()))),
                format!("{client_close:?}"),
            ),
            (
                "service close",
                matches!(&service_close, Ok(Ok(()))),
                format!("{service_close:?}"),
            ),
            (
                "daemon/directory close",
                daemon_close.is_ok(),
                format!("{daemon_close:?}"),
            ),
        ]
        .into_iter()
        .filter(|(_, passed, _)| !passed)
        .map(|(stage, _, error)| format!("{stage}: {error}"))
        .collect::<Vec<_>>();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; ").into())
        }
    }
}
