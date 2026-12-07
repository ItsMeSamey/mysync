#![forbid(unsafe_code)]

use crate::backend::{
    Capabilities, CaptureSource, ControlCapabilities, Description, InputAdmission,
    InputReleaseReport, LiveMedia, MediaBackend, MediaEvent, ShutdownReport, StartContext,
    StartFailure, StartedHost, StartedViewer, VideoFormat,
};
use crate::controller_route::{
    ControllerRoute, ProviderRouteSignal, RouteDispatch, RouteOutbox, RouteScope,
    SdkRouteSessionFactory, SelectedRoute,
};
use crate::operations::{self, Outbound, OutboxFailure};
use crate::signaling::{self, ChallengeTracker, DiscoveryTracker, Envelope, ReplyBinding, Signal};
use crate::types::{ProviderContext, ReceivedFrame, StreamBinding};
use centeral_sdk::Client;
use centeral_sdk::protocol::{ConnectionStatus, Event, Target};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const COMMAND_CAPACITY: usize = 64;
const HOST_TTL: Duration = Duration::from_secs(30);
const NEGOTIATION_TTL: Duration = Duration::from_secs(60);
const DISCOVERY_WAIT: Duration = Duration::from_secs(15);
const MAX_INCOMING: usize = 16;
const MAX_FRAMES: usize = 3;
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostPeer {
    pub id: String,
    pub account_id: String,
    pub device_id: String,
    pub name: String,
    pub target: Target,
    pub can_host: bool,
    pub can_control: bool,
    pub online: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Incoming {
    pub id: String,
    pub peer: HostPeer,
    pub wants_control: bool,
    /// True when the requester offers its own screen; acceptance is view-only locally.
    pub sharing: bool,
    pub route: SelectedRoute,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionSnapshot {
    pub id: String,
    pub generation: u64,
    pub remote_account: String,
    pub peer_name: String,
    pub hosting: bool,
    pub route: SelectedRoute,
    pub status: String,
    pub source_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub control_permitted: bool,
    pub control_granted: bool,
    pub control_active: bool,
    pub control_ready: bool,
    pub committed_text: bool,
    pub key_repeat: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct WorkspaceSnapshot {
    pub peers: Vec<HostPeer>,
    pub incoming: Vec<Incoming>,
    pub capture_sources: Vec<CaptureSource>,
    pub capabilities: Capabilities,
    pub session: Option<SessionSnapshot>,
    pub phase: String,
    pub error: Option<String>,
    pub release_report: Option<InputReleaseReport>,
    pub metrics: crate::backend::MediaMetrics,
    pub route_report: Option<crate::provider_route::RouteCloseReport>,
}

struct Shared {
    snapshot: Mutex<WorkspaceSnapshot>,
    frames: Mutex<FrameQueue>,
    input_admitted: AtomicBool,
    admitted_pause_epoch: AtomicU64,
    control_requested: AtomicBool,
    session_epoch: AtomicU64,
    closing: AtomicBool,
}

struct FrameQueue {
    frames: VecDeque<ReceivedFrame>,
    needs_keyframe: bool,
}

impl Default for FrameQueue {
    fn default() -> Self {
        Self {
            frames: VecDeque::new(),
            needs_keyframe: true,
        }
    }
}

impl FrameQueue {
    fn clear(&mut self) {
        self.frames.clear();
        self.needs_keyframe = true;
    }

    fn push(&mut self, mut frame: ReceivedFrame) -> bool {
        if frame.bytes.len() > MAX_FRAME_BYTES {
            self.frames.clear();
            self.needs_keyframe = true;
            return true;
        }
        if frame.reset_decoder || self.frames.len() >= MAX_FRAMES {
            self.frames.clear();
            self.needs_keyframe = true;
        }
        if self.needs_keyframe {
            if !frame.keyframe {
                return true;
            }
            frame.reset_decoder = true;
            self.needs_keyframe = false;
        }
        self.frames.push_back(frame);
        false
    }
}

pub struct WorkspaceController {
    shared: Arc<Shared>,
    commands: mpsc::Sender<Command>,
    pause: watch::Sender<u64>,
    pause_epoch: AtomicU64,
}

impl std::fmt::Debug for WorkspaceController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceController")
            .finish_non_exhaustive()
    }
}

pub struct WorkspaceOwner {
    controller: Arc<WorkspaceController>,
    shutdown: watch::Sender<u64>,
    shutdown_attempt: u64,
    results: watch::Receiver<ShutdownAttempt>,
    worker: Option<JoinHandle<()>>,
    closed_report: Option<ShutdownReport>,
    last_report: Option<ShutdownReport>,
    worker_failure: Option<String>,
}

#[derive(Clone, Default)]
struct ShutdownAttempt {
    attempt: u64,
    report: Option<ShutdownReport>,
}

impl WorkspaceOwner {
    pub fn controller(&self) -> Arc<WorkspaceController> {
        self.controller.clone()
    }

    pub fn last_shutdown_report(&self) -> Option<ShutdownReport> {
        self.last_report.clone()
    }

    /// A failed cleanup leaves the worker and native owner available for retry.
    pub async fn shutdown(&mut self) -> Result<ShutdownReport, String> {
        if let Some(report) = &self.closed_report {
            return Ok(report.clone());
        }
        if let Some(error) = &self.worker_failure {
            return Err(error.clone());
        }
        self.controller
            .shared
            .closing
            .store(true, Ordering::Release);
        self.controller
            .shared
            .input_admitted
            .store(false, Ordering::Release);
        let completed = self
            .last_report
            .clone()
            .filter(|r| r.joined)
            .or_else(|| self.results.borrow().report.clone().filter(|r| r.joined));
        let report = if let Some(report) = completed {
            report
        } else {
            self.shutdown_attempt = self.shutdown_attempt.saturating_add(1);
            self.shutdown.send_replace(self.shutdown_attempt);
            loop {
                let result = self.results.borrow_and_update().clone();
                if result.attempt >= self.shutdown_attempt {
                    break result.report.ok_or("Desktop cleanup returned no result")?;
                }
                if self.results.changed().await.is_err() {
                    return Err("Desktop worker ended before completing owned cleanup".into());
                }
            }
        };
        self.last_report = Some(report.clone());
        if !report.joined {
            return Err(report
                .errors
                .first()
                .cloned()
                .unwrap_or_else(|| "Desktop cleanup is incomplete".into()));
        }
        if let Some(worker) = self.worker.as_mut() {
            if worker.await.is_err() {
                let mut failure = report.clone();
                failure.joined = false;
                failure
                    .errors
                    .push("Desktop worker failed while closing".into());
                self.last_report = Some(failure);
                self.worker_failure = Some("Desktop worker failed while closing".into());
                self.worker.take();
                return Err("Desktop worker failed while closing".into());
            }
            self.worker.take();
        }
        self.closed_report = Some(report.clone());
        Ok(report)
    }
}

impl Drop for WorkspaceOwner {
    fn drop(&mut self) {
        // Normal callers must await shutdown. This closes admission and asks the
        // still-owned worker to finish; it never aborts an OS picker.
        self.controller
            .shared
            .closing
            .store(true, Ordering::Release);
        self.controller
            .shared
            .input_admitted
            .store(false, Ordering::Release);
        self.shutdown
            .send_replace(self.shutdown_attempt.saturating_add(1));
    }
}

impl WorkspaceController {
    pub async fn attach(
        provider: ProviderContext,
        backend: Arc<dyn MediaBackend>,
    ) -> Result<WorkspaceOwner, String> {
        let client = Arc::new(
            Client::connect_to_endpoint(crate::APP_ID, provider.endpoint.clone())
                .await
                .map_err(|e| e.to_string())?,
        );
        let (account, _) = client.identity().await.map_err(|e| e.to_string())?;
        if account != provider.account_id {
            return Err("The desktop Provider account changed".into());
        }
        client
            .register_app("Centeral Desktops", vec![signaling::PROTOCOL.into()])
            .await
            .map_err(|e| e.to_string())?;
        let devices = client.devices().await.map_err(|e| e.to_string())?;
        let local = devices
            .iter()
            .find(|d| d.current && !d.revoked)
            .ok_or("The current Provider device is unavailable")?;
        let local_device = local.id.clone();
        let local_name = local.name.clone();
        let event_cursor = event_floor(&client).await?;
        let capabilities = backend.capabilities();
        let shared = Arc::new(Shared {
            snapshot: Mutex::new(WorkspaceSnapshot {
                peers: Vec::new(),
                incoming: Vec::new(),
                capture_sources: Vec::new(),
                capabilities,
                session: None,
                phase: "idle".into(),
                error: None,
                release_report: None,
                metrics: crate::backend::MediaMetrics::default(),
                route_report: None,
            }),
            frames: Mutex::new(FrameQueue::default()),
            input_admitted: AtomicBool::new(false),
            admitted_pause_epoch: AtomicU64::new(0),
            control_requested: AtomicBool::new(false),
            session_epoch: AtomicU64::new(0),
            closing: AtomicBool::new(false),
        });
        let (commands, commands_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (pause, pause_rx) = watch::channel(0);
        let (shutdown, shutdown_rx) = watch::channel(0);
        let (result_tx, results) = watch::channel(ShutdownAttempt::default());
        let controller = Arc::new(Self {
            shared: shared.clone(),
            commands,
            pause,
            pause_epoch: AtomicU64::new(0),
        });
        let (event_tx, event_rx) = mpsc::channel(64);
        let (event_stop, event_stop_rx) = watch::channel(false);
        let (route_dispatch, route_dispatch_rx) = watch::channel(None);
        let event_job = tokio::spawn(read_events(
            client.clone(),
            event_cursor,
            event_stop_rx,
            event_tx,
            route_dispatch_rx,
        ));
        let (critical, critical_rx) = mpsc::channel(8);
        let (discovery_send, discovery_rx) = mpsc::channel(32);
        let (send_failures, failures) = mpsc::channel(64);
        let outbox_job = tokio::spawn(operations::send_messages(
            client.clone(),
            critical_rx,
            discovery_rx,
            event_stop.subscribe(),
            send_failures,
        ));
        let actor = Actor {
            provider,
            client,
            backend,
            shared,
            local_device,
            local_name,
            instance: signaling::fresh_nonce(),
            commands: commands_rx,
            pause: pause_rx,
            shutdown: shutdown_rx,
            result_tx,
            event_rx,
            event_stop,
            event_job: Some(event_job),
            terminal_worker_error: None,
            discoveries: DiscoveryTracker::default(),
            challenges: ChallengeTracker::default(),
            peers: BTreeMap::new(),
            pending: BTreeMap::new(),
            request: None,
            route: None,
            route_dispatch,
            media: None,
            starting: None,
            start_stop: None,
            queued_input: VecDeque::new(),
            last_discovery: None,
            pending_target: None,
            last_pause: 0,
            last_shutdown: 0,
            cleanup_uncertain: false,
            critical,
            discovery_send,
            failures,
            outbox_job: Some(outbox_job),
            discovery_job: None,
            sources_job: None,
            membership_job: None,
            last_membership: Instant::now(),
            last_metadata: Instant::now(),
            discovery_offset: 0,
            retiring: false,
            membership_binding: None,
        };
        let worker = tokio::spawn(actor.run());
        Ok(WorkspaceOwner {
            controller,
            shutdown,
            shutdown_attempt: 0,
            results,
            worker: Some(worker),
            closed_report: None,
            last_report: None,
            worker_failure: None,
        })
    }

    pub fn snapshot(&self) -> WorkspaceSnapshot {
        let stored = self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut snapshot = stored.clone();
        // Local pause closes admission before the actor processes its command.
        // Read the ACK-based gate while holding this session's snapshot lock.
        if let Some(session) = snapshot.session.as_mut().filter(|session| !session.hosting) {
            let admitted_pause_epoch = self.shared.admitted_pause_epoch.load(Ordering::Acquire);
            session.control_active &= !self.shared.closing.load(Ordering::Acquire)
                && self.shared.control_requested.load(Ordering::Acquire)
                && self.shared.input_admitted.load(Ordering::Acquire)
                && admitted_pause_epoch == self.pause_epoch.load(Ordering::Acquire);
        }
        snapshot
    }

    pub fn take_frame(&self) -> Option<ReceivedFrame> {
        self.shared.frames.lock().ok()?.frames.pop_front()
    }

    async fn call(&self, action: Action) -> Result<(), String> {
        if self.shared.closing.load(Ordering::Acquire) {
            return Err("The desktop workspace is closing".into());
        }
        let (reply, receive) = oneshot::channel();
        self.commands
            .send(Command::Action(action, reply))
            .await
            .map_err(|_| "The desktop worker is closed".to_owned())?;
        receive
            .await
            .map_err(|_| "The desktop command did not complete".to_owned())?
    }

    pub async fn refresh_hosts(&self) -> Result<(), String> {
        self.call(Action::Refresh).await
    }
    pub async fn refresh_sources(&self) -> Result<(), String> {
        self.call(Action::Sources).await
    }
    pub async fn request_view(&self, peer: &str, control: bool) -> Result<(), String> {
        self.request_view_via(peer, control, SelectedRoute::Direct)
            .await
    }
    pub async fn request_view_via(
        &self,
        peer: &str,
        control: bool,
        route: SelectedRoute,
    ) -> Result<(), String> {
        self.call(Action::Request {
            peer: peer.into(),
            control,
            sharing: false,
            source: None,
            route,
        })
        .await
    }
    pub async fn request_view_target(&self, target: Target, control: bool) -> Result<(), String> {
        self.request_view_target_via(target, control, SelectedRoute::Direct)
            .await
    }
    pub async fn request_view_target_via(
        &self,
        target: Target,
        control: bool,
        route: SelectedRoute,
    ) -> Result<(), String> {
        self.call(Action::Target {
            target,
            control,
            route,
        })
        .await
    }
    pub async fn request_share(&self, peer: &str, control: bool) -> Result<(), String> {
        self.request_share_source(peer, control, None).await
    }
    pub async fn request_share_source(
        &self,
        peer: &str,
        control: bool,
        source: Option<String>,
    ) -> Result<(), String> {
        self.request_share_source_via(peer, control, source, SelectedRoute::Direct)
            .await
    }
    pub async fn request_share_source_via(
        &self,
        peer: &str,
        control: bool,
        source: Option<String>,
        route: SelectedRoute,
    ) -> Result<(), String> {
        self.call(Action::Request {
            peer: peer.into(),
            control,
            sharing: true,
            source,
            route,
        })
        .await
    }
    pub async fn accept(&self, id: &str, control: bool) -> Result<(), String> {
        self.accept_source(id, control, None).await
    }
    pub async fn accept_source(
        &self,
        id: &str,
        control: bool,
        source: Option<String>,
    ) -> Result<(), String> {
        self.call(Action::Accept {
            id: id.into(),
            control,
            source,
        })
        .await
    }
    pub async fn decline(&self, id: &str) -> Result<(), String> {
        self.call(Action::Decline(id.into())).await
    }
    pub async fn stop_session(&self) -> Result<(), String> {
        self.call(Action::Stop).await
    }

    pub fn pause_control(&self) -> Result<(), String> {
        self.shared.input_admitted.store(false, Ordering::Release);
        self.shared
            .control_requested
            .store(false, Ordering::Release);
        let epoch = self
            .pause_epoch
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        publish_pause_epoch(&self.pause, epoch);
        Ok(())
    }

    pub fn resume_control(&self) -> Result<(), String> {
        self.try_command(Command::Resume {
            epoch: self.pause_epoch.load(Ordering::Acquire),
            session_epoch: self.shared.session_epoch.load(Ordering::Acquire),
        })
    }

    pub fn request_keyframe(&self) -> Result<(), String> {
        self.try_command(Command::Keyframe)
    }

    fn try_command(&self, command: Command) -> Result<(), String> {
        if self.shared.closing.load(Ordering::Acquire) {
            return Err("The desktop workspace is closing".into());
        }
        self.commands
            .try_send(command)
            .map_err(|_| "Desktop command queue is busy or closed".into())
    }

    pub fn try_input_admission(&self, payload: Vec<u8>) -> InputAdmission {
        let epoch = self.pause_epoch.load(Ordering::Acquire);
        let session_epoch = self.shared.session_epoch.load(Ordering::Acquire);
        if self.shared.closing.load(Ordering::Acquire) {
            return InputAdmission::Closed("The desktop workspace is closing".into());
        }
        if !self.shared.input_admitted.load(Ordering::Acquire) {
            return InputAdmission::NotReady;
        }
        if payload.len() > 1024 {
            return InputAdmission::Closed("Desktop input is too large".into());
        }
        let input: crate::input::InputEvent = match serde_json::from_slice(&payload) {
            Ok(event) => event,
            Err(_) => return InputAdmission::Closed("Desktop input could not be decoded".into()),
        };
        let capabilities = self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .map(|session| (session.committed_text, session.key_repeat));
        let Some((committed_text, key_repeat)) = capabilities else {
            return InputAdmission::NotReady;
        };
        match input {
            crate::input::InputEvent::CommittedText { .. } if !committed_text => {
                return InputAdmission::Closed("This host cannot insert committed text".into());
            }
            crate::input::InputEvent::KeyRepeat { .. } if !key_repeat => {
                return InputAdmission::Closed("This host cannot send explicit key repeats".into());
            }
            _ => {}
        }
        if epoch != self.pause_epoch.load(Ordering::Acquire)
            || session_epoch != self.shared.session_epoch.load(Ordering::Acquire)
            || !self.shared.input_admitted.load(Ordering::Acquire)
            || !self.shared.control_requested.load(Ordering::Acquire)
        {
            return InputAdmission::NotReady;
        }
        match self.commands.try_send(Command::Input {
            epoch,
            session_epoch,
            payload,
        }) {
            Ok(()) => InputAdmission::Accepted,
            Err(mpsc::error::TrySendError::Full(_)) => InputAdmission::NotReady,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                InputAdmission::Closed("The desktop worker is closed".into())
            }
        }
    }

    pub fn try_input(&self, payload: Vec<u8>) -> Result<(), String> {
        match self.try_input_admission(payload) {
            InputAdmission::Accepted => Ok(()),
            InputAdmission::NotReady => Err("Desktop control is not ready".into()),
            InputAdmission::Closed(error) => Err(error),
        }
    }
}

enum Action {
    Refresh,
    Sources,
    Stop,
    Target {
        target: Target,
        control: bool,
        route: SelectedRoute,
    },
    Request {
        peer: String,
        control: bool,
        sharing: bool,
        source: Option<String>,
        route: SelectedRoute,
    },
    Accept {
        id: String,
        control: bool,
        source: Option<String>,
    },
    Decline(String),
}
enum Command {
    #[cfg(test)]
    AgeRequestForTest(Duration, Option<Event>, oneshot::Sender<bool>),
    #[cfg(test)]
    ObserveSendFailureForTest(OutboxFailure, oneshot::Sender<()>),
    #[cfg(test)]
    ObserveWorkersForTest {
        close_event_receiver: bool,
        close_outbox_queues: bool,
        reply: oneshot::Sender<(bool, bool)>,
    },
    Action(Action, oneshot::Sender<Result<(), String>>),
    Input {
        epoch: u64,
        session_epoch: u64,
        payload: Vec<u8>,
    },
    Resume {
        epoch: u64,
        session_epoch: u64,
    },
    Keyframe,
}

#[derive(Clone)]
struct KnownPeer {
    peer: HostPeer,
    instance: String,
    seen: Instant,
}
#[derive(Clone)]
struct Request {
    id: String,
    generation: u64,
    peer: KnownPeer,
    want_control: bool,
    sharing: bool,
    route: SelectedRoute,
    outgoing: bool,
    confirmed: bool,
    accepted: bool,
    source: Option<String>,
    created: Instant,
    cancel: watch::Sender<bool>,
}
impl Request {
    fn hosting(&self) -> bool {
        self.sharing == self.outgoing
    }
}
struct PendingTarget {
    target: Target,
    control: bool,
    route: SelectedRoute,
    created: Instant,
}
enum Started {
    Host(StartedHost),
    Viewer(StartedViewer),
}
enum Pump {
    Command(Option<Command>),
    Event(Option<Result<Event, String>>),
    Media(Result<MediaEvent, String>),
    Started(Result<Result<Started, StartFailure>, tokio::task::JoinError>),
    Tick,
    Pause,
    Shutdown,
    Discovery(Result<Result<Vec<Target>, String>, tokio::task::JoinError>),
    Sources(Result<Result<Vec<CaptureSource>, String>, tokio::task::JoinError>),
    Membership(Result<Result<Vec<Target>, String>, tokio::task::JoinError>),
    SendFailure(Option<OutboxFailure>),
}

enum TerminalWorkerFailure {
    OutboxClosed,
    EventClosed,
    EventError(String),
}

impl TerminalWorkerFailure {
    fn priority(&self) -> u8 {
        match self {
            Self::OutboxClosed => 0,
            Self::EventClosed => 1,
            Self::EventError(_) => 2,
        }
    }

    fn message(&self) -> String {
        match self {
            Self::OutboxClosed => "Desktop signaling worker closed".into(),
            Self::EventClosed => "The Provider event stream closed".into(),
            Self::EventError(error) => error.clone(),
        }
    }
}

struct Actor {
    provider: ProviderContext,
    client: Arc<Client>,
    backend: Arc<dyn MediaBackend>,
    shared: Arc<Shared>,
    local_device: String,
    local_name: String,
    instance: String,
    commands: mpsc::Receiver<Command>,
    pause: watch::Receiver<u64>,
    shutdown: watch::Receiver<u64>,
    result_tx: watch::Sender<ShutdownAttempt>,
    event_rx: mpsc::Receiver<Result<Event, String>>,
    event_stop: watch::Sender<bool>,
    event_job: Option<JoinHandle<()>>,
    terminal_worker_error: Option<TerminalWorkerFailure>,
    discoveries: DiscoveryTracker,
    challenges: ChallengeTracker,
    peers: BTreeMap<String, KnownPeer>,
    pending: BTreeMap<String, Request>,
    request: Option<Request>,
    route: Option<ControllerRoute>,
    route_dispatch: watch::Sender<Option<RouteDispatch>>,
    media: Option<Box<dyn LiveMedia>>,
    starting: Option<JoinHandle<Result<Started, StartFailure>>>,
    start_stop: Option<watch::Sender<bool>>,
    queued_input: VecDeque<Vec<u8>>,
    last_discovery: Option<Instant>,
    pending_target: Option<PendingTarget>,
    last_pause: u64,
    last_shutdown: u64,
    cleanup_uncertain: bool,
    critical: mpsc::Sender<Outbound>,
    discovery_send: mpsc::Sender<Outbound>,
    failures: mpsc::Receiver<OutboxFailure>,
    outbox_job: Option<JoinHandle<Vec<String>>>,
    discovery_job: Option<JoinHandle<Result<Vec<Target>, String>>>,
    sources_job: Option<JoinHandle<Result<Vec<CaptureSource>, String>>>,
    membership_job: Option<JoinHandle<Result<Vec<Target>, String>>>,
    last_membership: Instant,
    last_metadata: Instant,
    discovery_offset: usize,
    retiring: bool,
    membership_binding: Option<String>,
}

impl Actor {
    fn edit(&self, edit: impl FnOnce(&mut WorkspaceSnapshot)) {
        edit(
            &mut self
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
    }
    fn phase(&self, phase: &str) {
        self.edit(|s| {
            s.phase = phase.into();
            if let Some(session) = s.session.as_mut() {
                session.status = phase.into();
            }
        });
    }
    fn fail(&self, error: String) {
        self.edit(|s| {
            s.error = Some(error);
            s.phase = "failed".into();
            if let Some(session) = &mut s.session {
                session.status = "failed".into();
            }
        });
    }

    fn fail_worker(&mut self, error: TerminalWorkerFailure) {
        // Provider EOF outranks its dependent outbox EOF; a concrete Provider
        // error outranks both. Preserve the first cause at the same priority.
        if self
            .terminal_worker_error
            .as_ref()
            .is_none_or(|previous| error.priority() > previous.priority())
        {
            self.terminal_worker_error = Some(error);
        }
        if let Some(cause) = self.terminal_worker_error.as_ref() {
            self.fail(cause.message());
        }
    }

    async fn run(mut self) {
        let mut ticker = tokio::time::interval(Duration::from_millis(8));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let shutdown = *self.shutdown.borrow_and_update();
            if shutdown > self.last_shutdown {
                self.last_shutdown = shutdown;
                let report = self.close_workspace().await;
                let joined = report.joined;
                self.result_tx.send_replace(ShutdownAttempt {
                    attempt: shutdown,
                    report: Some(report),
                });
                if joined {
                    return;
                }
            }
            let pause = *self.pause.borrow_and_update();
            if pause > self.last_pause {
                self.last_pause = pause;
                self.pause_input().await;
            }
            let pump = tokio::select! {
                _ = self.shutdown.changed(), if self.shutdown.has_changed().is_ok() => Pump::Shutdown,
                _ = self.pause.changed(), if self.pause.has_changed().is_ok() => Pump::Pause,
                command = self.commands.recv(), if !self.commands.is_closed() || !self.commands.is_empty() => Pump::Command(command),
                event = self.event_rx.recv(), if self.event_job.is_some() => Pump::Event(event),
                failure = self.failures.recv(), if self.outbox_job.is_some() => Pump::SendFailure(failure),
                result = async { match &mut self.discovery_job { Some(job) => job.await, None => std::future::pending().await }} => Pump::Discovery(result),
                result = async { match &mut self.sources_job { Some(job) => job.await, None => std::future::pending().await }} => Pump::Sources(result),
                result = async { match &mut self.membership_job { Some(job) => job.await, None => std::future::pending().await }} => Pump::Membership(result),
                started = async { match self.starting.as_mut() {
                    Some(job) => job.await, None => std::future::pending().await,
                }} => Pump::Started(started),
                media = async { match self.media.as_mut() {
                    Some(media) => media.next_event().await, None => std::future::pending().await,
                }}, if !self.retiring => Pump::Media(media),
                _ = ticker.tick() => Pump::Tick,
            };
            match pump {
                #[cfg(test)]
                Pump::Command(Some(Command::AgeRequestForTest(age, event, reply))) => {
                    let present = self.request.is_some();
                    if let Some(request) = &mut self.request {
                        request.created = Instant::now() - age;
                    }
                    if let Some(route) = &mut self.route {
                        route.age_setup_for_test(age);
                    }
                    if let Some(event) = event
                        && let Err(error) = self.event(event).await
                    {
                        self.fail(error);
                    }
                    self.tick().await;
                    let _ = reply.send(present);
                }
                #[cfg(test)]
                Pump::Command(Some(Command::ObserveSendFailureForTest(failure, reply))) => {
                    self.send_failure(failure).await;
                    let _ = reply.send(());
                }
                #[cfg(test)]
                Pump::Command(Some(Command::ObserveWorkersForTest {
                    close_event_receiver,
                    close_outbox_queues,
                    reply,
                })) => {
                    if close_event_receiver {
                        self.event_rx.close();
                    }
                    if close_outbox_queues {
                        self.critical = mpsc::channel(1).0;
                        self.discovery_send = mpsc::channel(1).0;
                    }
                    let _ = reply.send((self.event_job.is_none(), self.outbox_job.is_none()));
                }
                Pump::Shutdown | Pump::Pause => {}
                Pump::Command(Some(Command::Action(action, reply))) => {
                    let result = self.action(action).await;
                    let _ = reply.send(result);
                }
                Pump::Command(Some(Command::Input {
                    epoch,
                    session_epoch,
                    payload,
                })) => {
                    if epoch == self.last_pause
                        && session_epoch == self.shared.session_epoch.load(Ordering::Acquire)
                        && self.shared.input_admitted.load(Ordering::Acquire)
                    {
                        if self.queued_input.len() < COMMAND_CAPACITY {
                            self.queued_input.push_back(payload);
                        } else {
                            self.fail("Desktop input queue overflowed".into());
                            self.pause_input().await;
                        }
                    }
                }
                Pump::Command(Some(Command::Resume {
                    epoch,
                    session_epoch,
                })) => {
                    if epoch == self.last_pause
                        && session_epoch == self.shared.session_epoch.load(Ordering::Acquire)
                    {
                        self.resume_input();
                    }
                }
                Pump::Command(Some(Command::Keyframe)) => {
                    if let Some(media) = self.media.as_mut()
                        && let Err(error) = media.request_keyframe()
                    {
                        self.fail(error);
                    }
                }
                Pump::Command(None) => {
                    self.shared.closing.store(true, Ordering::Release);
                    let report = self.close_workspace().await;
                    self.result_tx.send_replace(ShutdownAttempt {
                        attempt: self.last_shutdown.saturating_add(1),
                        report: Some(report.clone()),
                    });
                    if report.joined {
                        return;
                    }
                }
                Pump::Event(Some(Ok(event))) => {
                    if let Err(error) = self.event(event).await {
                        self.fail(error);
                    }
                }
                Pump::Event(Some(Err(error))) => {
                    self.fail_worker(TerminalWorkerFailure::EventError(error));
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                }
                Pump::Media(Err(error)) => {
                    self.fail(error);
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                }
                Pump::Event(None) => {
                    self.fail_worker(TerminalWorkerFailure::EventClosed);
                    self.event_stop.send_replace(true);
                    if let Some(job) = self.event_job.take() {
                        let _ = job.await;
                    }
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                }
                Pump::Started(result) => {
                    self.starting.take();
                    self.started(result).await;
                }
                Pump::Media(Ok(event)) => self.media_event(event).await,
                Pump::Tick => self.tick().await,
                Pump::Discovery(result) => {
                    self.discovery_job.take();
                    match result {
                        Ok(Ok(targets)) => {
                            for target in targets {
                                if let Err(error) = self.discover_target(target).await {
                                    self.fail(error);
                                    break;
                                }
                            }
                        }
                        Ok(Err(error)) => {
                            self.pending_target.take();
                            self.fail(error);
                        }
                        Err(_) => {
                            self.pending_target.take();
                            self.fail("Desktop discovery worker failed".into());
                        }
                    }
                }
                Pump::Sources(result) => {
                    self.sources_job.take();
                    match result {
                        Ok(Ok(sources)) => self.edit(|s| s.capture_sources = sources),
                        Ok(Err(error)) => self.edit(|s| s.error = Some(error)),
                        Err(_) => {
                            self.cleanup_uncertain = true;
                            self.fail("Desktop source catalogue worker failed".into());
                        }
                    }
                }
                Pump::Membership(result) => {
                    self.membership_job.take();
                    let applies = self
                        .request
                        .as_ref()
                        .is_some_and(|r| Some(&r.id) == self.membership_binding.as_ref());
                    self.membership_binding.take();
                    if applies && !matches!(result, Ok(Ok(_))) {
                        self.fail(
                            "The desktop account or linked device is no longer available".into(),
                        );
                        let report = self.close_session(false).await;
                        self.retain_report(&report);
                    }
                }
                Pump::SendFailure(Some(failure)) => {
                    self.send_failure(failure).await;
                }
                Pump::SendFailure(None) => {
                    if let Some(job) = self.outbox_job.take() {
                        let _ = job.await;
                    }
                    self.fail_worker(TerminalWorkerFailure::OutboxClosed);
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                }
            }
        }
    }

    async fn action(&mut self, action: Action) -> Result<(), String> {
        if self.shared.closing.load(Ordering::Acquire) {
            return Err("Desktop workspace is closing".into());
        }
        match action {
            Action::Refresh => self.discover_all().await,
            Action::Sources => {
                if self.starting.is_some() || self.media.is_some() {
                    return Err("Stop sharing before refreshing sources".into());
                }
                if self.sources_job.is_some() {
                    return Err("The source catalogue is still loading".into());
                }
                let backend = self.backend.clone();
                let provider = self.provider.clone();
                self.sources_job =
                    Some(tokio::spawn(async move { backend.sources(provider).await }));
                Ok(())
            }
            Action::Target {
                target,
                control,
                route,
            } => {
                self.ensure_idle()?;
                self.start_discovery(Some(target.clone()))?;
                self.pending_target = Some(PendingTarget {
                    target: target.clone(),
                    control,
                    route,
                    created: Instant::now(),
                });
                self.phase("awaiting_approval");
                Ok(())
            }
            Action::Request {
                peer,
                control,
                sharing,
                source,
                route,
            } => {
                self.ensure_idle()?;
                let known = self
                    .peers
                    .get(&peer)
                    .filter(|p| p.seen.elapsed() <= HOST_TTL)
                    .cloned()
                    .ok_or("Refresh desktop availability before connecting")?;
                self.begin_request(known, control, sharing, source, route)
                    .await
            }
            Action::Accept {
                id,
                control,
                source,
            } => {
                self.ensure_idle()?;
                let mut request = self
                    .pending
                    .get(&id)
                    .cloned()
                    .ok_or("The desktop request expired")?;
                if !request.confirmed || request.created.elapsed() > NEGOTIATION_TTL {
                    return Err("The desktop request expired".into());
                }
                let allow = control && request.want_control;
                if !request.sharing {
                    self.validate_source(source.as_deref(), allow)?;
                }
                request.source = source;
                request.accepted = true;
                request.want_control = allow;
                self.send(
                    &request.peer,
                    Signal::Accepted {
                        id: id.clone(),
                        allow_control: allow,
                    },
                )
                .await?;
                self.pending.remove(&id);
                self.activate(request.clone());
                self.request = Some(request.clone());
                self.refresh_incoming();
                self.begin_accepted_media(&request)?;
                Ok(())
            }
            Action::Decline(id) => {
                if let Some(request) = self.pending.remove(&id) {
                    self.send(&request.peer, Signal::Declined { id }).await?;
                }
                self.refresh_incoming();
                Ok(())
            }
            Action::Stop => {
                let report = self.close_session(true).await;
                self.retain_report(&report);
                if report.joined {
                    self.phase("ended");
                    Ok(())
                } else {
                    Err(report
                        .errors
                        .first()
                        .cloned()
                        .unwrap_or("Desktop cleanup is incomplete".into()))
                }
            }
        }
    }

    fn ensure_idle(&self) -> Result<(), String> {
        if self.request.is_some()
            || self.media.is_some()
            || self.starting.is_some()
            || self.pending_target.is_some()
            || self.route.is_some()
        {
            Err("Stop the current desktop session first".into())
        } else {
            Ok(())
        }
    }

    fn validate_source(&self, source: Option<&str>, control: bool) -> Result<(), String> {
        if self.backend.cleanup_status().is_some() {
            return Err("Retry the previous input cleanup before sharing again".into());
        }
        if self.sources_job.is_some() {
            return Err("Wait for the source catalogue to finish loading".into());
        }
        let caps = self.backend.capabilities();
        if !caps.can_host {
            return Err(caps
                .unavailable_reason
                .unwrap_or("Desktop capture is unavailable".into()));
        }
        if caps.uses_system_picker {
            return Ok(());
        }
        let snapshot = self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let choice = snapshot
            .capture_sources
            .iter()
            .find(|s| Some(s.id.as_str()) == source)
            .ok_or("Choose a screen or window to share")?;
        if control && !choice.can_control {
            return Err("The selected source supports viewing only".into());
        }
        Ok(())
    }

    fn start_discovery(&mut self, target: Option<Target>) -> Result<(), String> {
        if self.discovery_job.is_some() {
            return Err("Desktop discovery is already running".into());
        }
        let client = self.client.clone();
        let account = self.provider.account_id.clone();
        let stop = self.event_stop.subscribe();
        let offset = self.discovery_offset;
        if target.is_none() {
            self.discovery_offset = self.discovery_offset.wrapping_add(31);
        }
        self.discovery_job = Some(tokio::spawn(operations::discover_targets_page(
            client, account, target, offset, stop,
        )));
        Ok(())
    }

    async fn discover_all(&mut self) -> Result<(), String> {
        if self
            .last_discovery
            .is_some_and(|last| last.elapsed() < Duration::from_secs(30))
        {
            return Ok(());
        }
        self.start_discovery(None)?;
        self.last_discovery = Some(Instant::now());
        Ok(())
    }

    async fn discover_target(&mut self, target: Target) -> Result<(), String> {
        let nonce = signaling::fresh_nonce();
        let (account, device) = target_identity(&target, &self.provider.account_id)?;
        self.discoveries
            .record(nonce.clone(), account, device, Instant::now())?;
        self.send_raw(target, None, Signal::Discover { nonce })
            .await
    }

    async fn send_raw(
        &mut self,
        target: Target,
        to_instance: Option<String>,
        body: Signal,
    ) -> Result<(), String> {
        let critical = !matches!(&body, Signal::Discover { .. } | Signal::Available { .. });
        let operation_id = match &body {
            Signal::Probe { id, .. }
            | Signal::Challenge { id, .. }
            | Signal::Confirm { id, .. }
            | Signal::Accepted { id, .. }
            | Signal::Offer { id, .. }
            | Signal::Answer { id, .. } => Some(id),
            _ => None,
        };
        let cancel = operation_id
            .and_then(|id| {
                self.request
                    .as_ref()
                    .filter(|r| &r.id == id)
                    .or_else(|| self.pending.get(id))
            })
            .map(|request| request.cancel.subscribe());
        let envelope = Envelope {
            version: 1,
            from_instance: self.instance.clone(),
            to_instance,
            device_id: self.local_device.clone(),
            body,
        };
        let payload = signaling::encode(&envelope)?;
        let queue = if critical {
            &self.critical
        } else {
            &self.discovery_send
        };
        queue
            .try_send(Outbound {
                target,
                payload,
                critical,
                cancel,
                completion: None,
            })
            .map_err(|_| "Desktop signaling queue is busy or closed".to_owned())
    }
    async fn send(&mut self, peer: &KnownPeer, body: Signal) -> Result<(), String> {
        self.send_raw(peer.peer.target.clone(), Some(peer.instance.clone()), body)
            .await
    }

    async fn send_terminal(&mut self, peer: &KnownPeer, body: Signal) -> Result<(), String> {
        let envelope = Envelope {
            version: 1,
            from_instance: self.instance.clone(),
            to_instance: Some(peer.instance.clone()),
            device_id: self.local_device.clone(),
            body,
        };
        let payload = signaling::encode(&envelope)?;
        let (completion, mut receive) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        tokio::time::timeout_at(
            deadline,
            self.critical.send(Outbound {
                target: peer.peer.target.clone(),
                payload,
                critical: true,
                cancel: None,
                completion: Some(completion),
            }),
        )
        .await
        .map_err(|_| "Desktop stop notification was not queued before its deadline".to_owned())?
        .map_err(|_| "Desktop stop notification could not be queued".to_owned())?;
        let mut failures_open = true;
        loop {
            tokio::select! {
                result = &mut receive => return result
                    .map_err(|_| "Desktop stop dispatch ended without a result".to_owned())?,
                failure = self.failures.recv(), if failures_open => match failure {
                    Some(failure) if failure.critical && self.request.as_ref()
                        .is_some_and(|r| Some(&r.id) == failure.operation_id.as_ref()) => self.edit(|s| {
                            if s.error.is_none() { s.error = Some(failure.error); }
                        }),
                    Some(_) => {},
                    None => failures_open = false,
                },
                _ = tokio::time::sleep_until(deadline) => return Err("Desktop stop dispatch timed out; delivery is unconfirmed".into()),
            }
        }
    }

    async fn begin_request(
        &mut self,
        peer: KnownPeer,
        control: bool,
        sharing: bool,
        source: Option<String>,
        route: SelectedRoute,
    ) -> Result<(), String> {
        if !sharing && !peer.peer.can_host {
            return Err("This device cannot share its desktop".into());
        }
        if sharing {
            self.validate_source(source.as_deref(), control)?;
        }
        let request = Request {
            id: signaling::fresh_nonce(),
            generation: signaling::fresh_generation(),
            peer,
            want_control: control,
            sharing,
            route,
            outgoing: true,
            confirmed: false,
            accepted: false,
            source,
            created: Instant::now(),
            cancel: watch::channel(false).0,
        };
        self.request = Some(request.clone());
        if let Err(error) = self
            .send(
                &request.peer,
                Signal::Probe {
                    id: request.id.clone(),
                    generation: request.generation,
                    want_control: control,
                    sharing,
                    route,
                },
            )
            .await
        {
            request.cancel.send_replace(true);
            self.request.take();
            return Err(error);
        }
        self.activate(request.clone());
        self.request = Some(request);
        self.phase("awaiting_approval");
        Ok(())
    }

    fn activate(&self, request: Request) {
        self.shared.session_epoch.fetch_add(1, Ordering::AcqRel);
        self.shared
            .control_requested
            .store(false, Ordering::Release);
        self.shared.input_admitted.store(false, Ordering::Release);
        let hosting = request.hosting();
        let source_name = request.source.as_ref().and_then(|id| {
            self.shared
                .snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .capture_sources
                .iter()
                .find(|source| &source.id == id)
                .map(|source| source.label.clone())
        });
        self.edit(|s| {
            s.error = None;
            s.release_report = None;
            s.route_report = None;
            s.session = Some(SessionSnapshot {
                id: request.id.clone(),
                generation: request.generation,
                remote_account: request.peer.peer.account_id.clone(),
                peer_name: request.peer.peer.name.clone(),
                hosting,
                route: request.route,
                status: "awaiting_approval".into(),
                source_name,
                width: 0,
                height: 0,
                fps: 0,
                control_permitted: false,
                control_granted: false,
                control_active: false,
                control_ready: false,
                committed_text: false,
                key_repeat: false,
            });
        });
        self.shared
            .frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    fn binding(&self, request: &Request) -> StreamBinding {
        StreamBinding {
            local_account: self.provider.account_id.clone(),
            remote_account: request.peer.peer.account_id.clone(),
            session_id: request.id.clone(),
            generation: request.generation,
        }
    }

    fn begin_accepted_media(&mut self, request: &Request) -> Result<(), String> {
        if request.route == SelectedRoute::Direct {
            if request.hosting() {
                self.start_host(request)?;
            }
            return Ok(());
        }
        let scope = RouteScope {
            provider: self.provider.clone(),
            stream: self.binding(request),
            local_device: self.local_device.clone(),
            remote_device: request.peer.peer.device_id.clone(),
            local_instance: self.instance.clone(),
            remote_instance: request.peer.instance.clone(),
            hosting: request.hosting(),
        };
        let outbox = RouteOutbox::new(self.critical.clone(), scope.clone());
        self.route = Some(ControllerRoute::start(
            scope,
            Arc::new(SdkRouteSessionFactory::new(self.client.clone())),
            outbox,
            self.route_dispatch.clone(),
        )?);
        self.phase("connecting_relay");
        Ok(())
    }

    fn take_provider_io(
        &mut self,
        request: &Request,
    ) -> Result<Option<crate::transport::ProviderDatagramIo>, String> {
        if request.route == SelectedRoute::Direct {
            return Ok(None);
        }
        self.route
            .as_mut()
            .and_then(ControllerRoute::take_ready_io)
            .map(Some)
            .ok_or_else(|| "Desktop Provider relay is not ready".into())
    }

    fn start_host(&mut self, request: &Request) -> Result<(), String> {
        let provider_route = self.take_provider_io(request)?;
        let (stop, receiver) = watch::channel(false);
        let context = StartContext {
            provider: self.provider.clone(),
            binding: self.binding(request),
            want_control: request.want_control,
            source_id: request.source.clone(),
            provider_route,
            stop: receiver,
        };
        let backend = self.backend.clone();
        self.start_stop = Some(stop);
        self.starting = Some(tokio::spawn(async move {
            backend.start_host(context).await.map(Started::Host)
        }));
        self.phase("selecting_source");
        Ok(())
    }

    fn start_viewer(
        &mut self,
        request: &Request,
        offer: Description,
        format: VideoFormat,
        control: bool,
    ) -> Result<(), String> {
        let provider_route = self.take_provider_io(request)?;
        let (stop, receiver) = watch::channel(false);
        let context = StartContext {
            provider: self.provider.clone(),
            binding: self.binding(request),
            want_control: request.want_control && control,
            source_id: None,
            provider_route,
            stop: receiver,
        };
        let backend = self.backend.clone();
        self.start_stop = Some(stop);
        self.starting = Some(tokio::spawn(async move {
            backend
                .start_viewer(context, offer, format, control)
                .await
                .map(Started::Viewer)
        }));
        self.phase("negotiating");
        Ok(())
    }

    async fn event(&mut self, event: Event) -> Result<(), String> {
        if let Some(route) = &mut self.route
            && let Err(error) = route.event(&event)
        {
            self.fail(error);
            let report = self.close_session(false).await;
            self.retain_report(&report);
            return Ok(());
        }
        let removed = match &event {
            Event::ConnectionChanged(account) if account.status != ConnectionStatus::Connected => {
                self.peers
                    .retain(|_, peer| peer.peer.account_id != account.public_key);
                self.request
                    .as_ref()
                    .is_some_and(|r| r.peer.peer.account_id == account.public_key)
            }
            Event::DeviceChanged(device) if device.revoked => {
                self.peers.retain(|_, peer| {
                    peer.peer.account_id != self.provider.account_id
                        || peer.peer.device_id != device.id
                });
                self.request.as_ref().is_some_and(|r| {
                    r.peer.peer.account_id == self.provider.account_id
                        && r.peer.peer.device_id == device.id
                })
            }
            _ => false,
        };
        if removed {
            self.fail("The desktop connection or linked device was removed".into());
            let report = self.close_session(false).await;
            self.retain_report(&report);
            self.refresh_peers();
            return Ok(());
        }
        let Event::Message {
            from,
            protocol,
            payload,
            ..
        } = event
        else {
            return Ok(());
        };
        if protocol != signaling::PROTOCOL {
            return Ok(());
        }
        let envelope = match signaling::decode(&payload) {
            Ok(message) => message,
            Err(_) => return Ok(()),
        };
        if envelope.from_instance == self.instance {
            return Ok(());
        }
        if !matches!(envelope.body, Signal::Discover { .. })
            && envelope.to_instance.as_deref() != Some(self.instance.as_str())
        {
            return Ok(());
        }
        let target = if from == self.provider.account_id {
            Target::Device {
                device_id: envelope.device_id.clone(),
            }
        } else {
            Target::AccountDevice {
                public_key: from.clone(),
                device_id: envelope.device_id.clone(),
            }
        };
        let peer = KnownPeer {
            peer: HostPeer {
                id: peer_id(&from, &envelope.device_id),
                account_id: from.clone(),
                device_id: envelope.device_id.clone(),
                name: from.chars().take(8).collect(),
                target,
                can_host: false,
                can_control: false,
                online: true,
            },
            instance: envelope.from_instance.clone(),
            seen: Instant::now(),
        };
        match &envelope.body {
            Signal::Discover { nonce } => {
                self.send(
                    &peer,
                    Signal::Available {
                        nonce: nonce.clone(),
                        capabilities: self.backend.capabilities(),
                        name: self.local_name.clone(),
                    },
                )
                .await?;
            }
            Signal::Available {
                capabilities, name, ..
            } => {
                if !self.discoveries.accept(&from, &envelope, Instant::now()) {
                    return Ok(());
                }
                let mut peer = peer;
                peer.peer.name = name.clone();
                peer.peer.can_host = capabilities.can_host;
                peer.peer.can_control = capabilities.can_control;
                if self.peers.len() < 128 || self.peers.contains_key(&peer.peer.id) {
                    self.peers.insert(peer.peer.id.clone(), peer.clone());
                    self.refresh_peers();
                }
                let matches = self.pending_target.as_ref().is_some_and(|pending| {
                    target_matches(&pending.target, &peer.peer, &self.provider.account_id)
                });
                if matches && peer.peer.can_host {
                    let pending = self.pending_target.take().expect("checked pending target");
                    self.begin_request(peer, pending.control, false, None, pending.route)
                        .await?;
                }
            }
            Signal::Probe {
                id,
                generation,
                want_control,
                sharing,
                route,
            } => {
                if self.pending.len() >= MAX_INCOMING || self.request.is_some() {
                    return Ok(());
                }
                if !sharing && !self.backend.capabilities().can_host {
                    return Ok(());
                }
                let binding = ReplyBinding {
                    account: from,
                    device_id: envelope.device_id.clone(),
                    instance: envelope.from_instance.clone(),
                };
                let nonce = self.challenges.issue(id.clone(), binding, Instant::now())?;
                self.pending.insert(
                    id.clone(),
                    Request {
                        id: id.clone(),
                        generation: *generation,
                        peer: peer.clone(),
                        want_control: *want_control,
                        sharing: *sharing,
                        route: *route,
                        outgoing: false,
                        confirmed: false,
                        accepted: false,
                        source: None,
                        created: Instant::now(),
                        cancel: watch::channel(false).0,
                    },
                );
                self.send(
                    &peer,
                    Signal::Challenge {
                        id: id.clone(),
                        nonce,
                    },
                )
                .await?;
            }
            Signal::Challenge { id, nonce } => {
                let Some(request) = self
                    .match_request(&peer, id)
                    .filter(|r| r.outgoing && !r.confirmed)
                    .cloned()
                else {
                    return Ok(());
                };
                self.send(
                    &request.peer,
                    Signal::Confirm {
                        id: id.clone(),
                        nonce: nonce.clone(),
                    },
                )
                .await?;
                if let Some(request) = &mut self.request {
                    request.confirmed = true;
                }
            }
            Signal::Confirm { id, nonce } => {
                let binding = ReplyBinding {
                    account: from,
                    device_id: envelope.device_id.clone(),
                    instance: envelope.from_instance.clone(),
                };
                if self.challenges.confirm(id, nonce, &binding, Instant::now()) {
                    if let Some(request) = self.pending.get_mut(id) {
                        request.confirmed = true;
                    }
                    self.refresh_incoming();
                }
            }
            Signal::Accepted { id, allow_control } => {
                let Some(mut request) = self
                    .match_request(&peer, id)
                    .filter(|r| {
                        r.outgoing
                            && r.confirmed
                            && !r.accepted
                            && r.created.elapsed() <= NEGOTIATION_TTL
                    })
                    .cloned()
                else {
                    return Ok(());
                };
                request.accepted = true;
                request.want_control &= *allow_control;
                self.request = Some(request.clone());
                self.begin_accepted_media(&request)?;
                if request.route == SelectedRoute::Direct && !request.hosting() {
                    self.phase("negotiating");
                }
            }
            Signal::Offer {
                id,
                description,
                format,
                control_permitted,
                control_capabilities,
            } => {
                let Some(request) = self
                    .match_request(&peer, id)
                    .filter(|r| r.accepted && !r.hosting())
                    .cloned()
                else {
                    return Ok(());
                };
                if self.media.is_some() || self.starting.is_some() {
                    return Ok(());
                }
                format.validate()?;
                let control = *control_permitted && request.want_control;
                self.set_format(format, control, *control_capabilities);
                self.start_viewer(&request, description.clone(), format.clone(), control)?;
            }
            Signal::Answer { id, description } => {
                let Some(request) = self.match_request(&peer, id) else {
                    return Ok(());
                };
                if request.accepted
                    && request.hosting()
                    && let Some(media) = self.media.as_mut()
                {
                    media.apply_answer(description.clone()).await?;
                }
            }
            Signal::ProviderRoute { signal } => {
                let Some(request) = self
                    .match_request(&peer, signal.stream_id())
                    .cloned()
                    .filter(|request| {
                        request.accepted && request.route == SelectedRoute::ProviderRelay
                    })
                else {
                    return Ok(());
                };
                let binding = ReplyBinding {
                    account: peer.peer.account_id.clone(),
                    device_id: peer.peer.device_id.clone(),
                    instance: peer.instance.clone(),
                };
                let stop = match signal {
                    ProviderRouteSignal::Stop { request } => Some(request),
                    ProviderRouteSignal::Stopped { ack } => Some(&ack.request),
                    _ => None,
                };
                if stop.is_some_and(|request| {
                    self.route
                        .as_ref()
                        .is_none_or(|route| !route.matches_stop_request(request))
                }) {
                    return Ok(());
                }
                if let Some(route) = &mut self.route {
                    route.signal(&binding, signal)?;
                }
                if matches!(signal, ProviderRouteSignal::Stop { .. }) {
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                    if report.joined {
                        self.phase("ended");
                    }
                }
                let _ = request;
            }
            Signal::Declined { id } | Signal::Stop { id } => {
                if self.match_request(&peer, id).is_some() {
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                    if report.joined {
                        self.phase("ended");
                        self.edit(|s| {
                            s.error = Some(if matches!(&envelope.body, Signal::Declined { .. }) {
                                "The other device declined the desktop request".into()
                            } else {
                                "The other device stopped the desktop session".into()
                            })
                        });
                    }
                }
                self.pending.remove(id);
                self.refresh_incoming();
            }
        }
        Ok(())
    }

    fn match_request(&self, peer: &KnownPeer, id: &str) -> Option<&Request> {
        self.request.as_ref().filter(|request| {
            request.id == id
                && request.peer.peer.account_id == peer.peer.account_id
                && request.peer.peer.device_id == peer.peer.device_id
                && request.peer.instance == peer.instance
        })
    }

    fn set_format(&self, format: &VideoFormat, control: bool, capabilities: ControlCapabilities) {
        self.edit(|s| {
            if let Some(session) = &mut s.session {
                session.width = format.width;
                session.height = format.height;
                session.fps = format.fps;
                session.control_permitted = control;
                session.control_granted = control;
                session.committed_text = capabilities.committed_text;
                session.key_repeat = capabilities.key_repeat;
            }
        });
    }

    async fn send_failure(&mut self, failure: OutboxFailure) {
        if failure.critical
            && self
                .request
                .as_ref()
                .is_some_and(|r| Some(&r.id) == failure.operation_id.as_ref())
        {
            self.fail(failure.error);
            // A late terminal result must not retry incomplete local cleanup.
            if !self.retiring {
                let notify = self.notify_waiting_viewer();
                let report = self.close_session(notify).await;
                self.retain_report(&report);
            }
        } else if !failure.critical && self.request.is_none() {
            self.edit(|s| s.error = Some(failure.error));
        }
    }

    fn notify_waiting_viewer(&self) -> bool {
        // A terminal send failure while retiring must not trigger another Stop.
        !self.retiring
            && self
                .request
                .as_ref()
                .is_some_and(|request| request.accepted && request.hosting())
    }

    async fn started(
        &mut self,
        result: Result<Result<Started, StartFailure>, tokio::task::JoinError>,
    ) {
        match result {
            Ok(Ok(Started::Host(host))) => {
                let Some(request) = self.request.clone() else {
                    self.media = Some(host.media);
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                    return;
                };
                self.set_format(
                    &host.format,
                    host.control_permitted,
                    host.control_capabilities,
                );
                self.media = Some(host.media);
                let result = self
                    .send(
                        &request.peer,
                        Signal::Offer {
                            id: request.id,
                            description: host.offer,
                            format: host.format,
                            control_permitted: host.control_permitted,
                            control_capabilities: host.control_capabilities,
                        },
                    )
                    .await;
                if let Err(error) = result {
                    self.fail(error);
                    let notify = self.notify_waiting_viewer();
                    let report = self.close_session(notify).await;
                    self.retain_report(&report);
                } else {
                    self.phase("negotiating");
                }
            }
            Ok(Ok(Started::Viewer(viewer))) => {
                let Some(request) = self.request.clone() else {
                    self.media = Some(viewer.media);
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                    return;
                };
                self.media = Some(viewer.media);
                if let Err(error) = self
                    .send(
                        &request.peer,
                        Signal::Answer {
                            id: request.id,
                            description: viewer.answer,
                        },
                    )
                    .await
                {
                    self.fail(error);
                    let report = self.close_session(false).await;
                    self.retain_report(&report);
                } else {
                    self.phase("awaiting_frame");
                }
            }
            Ok(Err(failure)) => {
                self.fail(failure.message);
                self.media = failure.cleanup;
                let notify = self.notify_waiting_viewer();
                let report = self.close_session(notify).await;
                self.retain_report(&report);
            }
            Err(_) => {
                self.cleanup_uncertain = true;
                self.fail(
                    "The desktop start worker panicked; native cleanup cannot be confirmed".into(),
                );
                // Keep the unknown native owner non-quiescent, but tell a Direct
                // viewer that source selection cannot complete. This reports
                // notification failure without pretending ownership was joined.
                if self.notify_waiting_viewer() {
                    let report = self.close_session(true).await;
                    self.retain_report(&report);
                }
            }
        }
    }

    async fn media_event(&mut self, event: MediaEvent) {
        match event {
            MediaEvent::Connected => {
                let hosting = self.request.as_ref().is_some_and(Request::hosting);
                self.phase(if hosting { "live" } else { "awaiting_frame" });
            }
            MediaEvent::ControlReady(ready) => {
                self.edit(|s| {
                    if let Some(session) = &mut s.session {
                        session.control_ready = ready;
                    }
                });
                self.update_input_admission();
            }
            MediaEvent::ControlPermission { permitted, active } => {
                self.edit(|s| {
                    if let Some(session) = &mut s.session {
                        session.control_permitted = permitted;
                        session.control_active = active;
                    }
                });
                self.update_input_admission();
            }
            MediaEvent::InputReleased(report) => {
                self.edit(|s| s.release_report = Some(report));
            }
            MediaEvent::Metrics(metrics) => {
                self.edit(|s| s.metrics = metrics);
            }
            MediaEvent::Format(format) => {
                self.edit(|s| {
                    if let Some(session) = &mut s.session {
                        session.width = format.width;
                        session.height = format.height;
                        session.fps = format.fps;
                    }
                });
            }
            MediaEvent::Frame(frame) => {
                let valid = self
                    .request
                    .as_ref()
                    .is_some_and(|request| frame.binding == self.binding(request));
                if !valid {
                    return;
                }
                let needs_keyframe = self
                    .shared
                    .frames
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(frame);
                if needs_keyframe {
                    if let Some(media) = &mut self.media {
                        let _ = media.request_keyframe();
                    }
                } else {
                    self.phase("live");
                }
            }
            MediaEvent::Failed(error) => {
                self.fail(error);
                let report = self.close_session(false).await;
                self.retain_report(&report);
            }
            MediaEvent::Ended => {
                let report = self.close_session(false).await;
                self.retain_report(&report);
                if report.joined {
                    self.phase("ended");
                }
            }
        }
    }

    fn resume_input(&mut self) {
        let allowed = self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .is_some_and(|s| {
                s.control_ready
                    && if s.hosting {
                        s.control_granted
                    } else {
                        s.control_permitted
                    }
            });
        if !allowed {
            return;
        }
        if let Some(media) = &mut self.media {
            match media.resume_control() {
                Ok(()) => {
                    self.shared.control_requested.store(true, Ordering::Release);
                    // Admission opens only after the host acknowledges Resume.
                }
                Err(error) => self.fail(error),
            }
        }
    }

    fn update_input_admission(&self) {
        let admitted = !self.retiring
            && !self.shared.closing.load(Ordering::Acquire)
            && self.shared.control_requested.load(Ordering::Acquire)
            && self
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session
                .as_ref()
                .is_some_and(|s| {
                    !s.hosting && s.control_ready && s.control_permitted && s.control_active
                });
        self.shared
            .admitted_pause_epoch
            .store(self.last_pause, Ordering::Release);
        self.shared
            .input_admitted
            .store(admitted, Ordering::Release);
    }

    async fn pause_input(&mut self) {
        self.shared.input_admitted.store(false, Ordering::Release);
        self.shared
            .control_requested
            .store(false, Ordering::Release);
        self.queued_input.clear();
        self.edit(|s| {
            if let Some(session) = &mut s.session {
                session.control_active = false;
            }
        });
        if let Some(media) = &mut self.media {
            match media.pause_control().await {
                Ok(report) => self.edit(|s| s.release_report = Some(report)),
                Err(error) => self.edit(|s| s.error = Some(error)),
            }
        }
    }

    async fn tick(&mut self) {
        if !self.retiring {
            let route_result = match self.route.as_mut() {
                Some(route) => route.poll().await,
                None => Ok(()),
            };
            if let Err(error) = route_result {
                self.fail(error);
                let report = self.close_session(false).await;
                self.retain_report(&report);
                return;
            }
            let start_host = self
                .route
                .as_ref()
                .is_some_and(|route| route.is_ready() && route.preparing())
                && self.starting.is_none()
                && self.media.is_none();
            if start_host
                && let Some(request) = self.request.clone().filter(Request::hosting)
                && let Err(error) = self.start_host(&request)
            {
                self.fail(error);
                let report = self.close_session(false).await;
                self.retain_report(&report);
                return;
            }
        }
        if !self.retiring && self.shared.input_admitted.load(Ordering::Acquire) {
            // Move a bounded batch to the backend, whose InputQueue coalesces
            // pointers without crossing key/button ordering boundaries.
            for _ in 0..32 {
                let Some(payload) = self.queued_input.front() else {
                    break;
                };
                let admission = match self.media.as_mut() {
                    Some(media) => media.try_input(payload.clone()),
                    None => break,
                };
                match admission {
                    InputAdmission::Accepted => {
                        self.queued_input.pop_front();
                    }
                    InputAdmission::NotReady => break,
                    InputAdmission::Closed(error) => {
                        self.fail(error);
                        self.pause_input().await;
                        break;
                    }
                }
            }
        }
        let now = Instant::now();
        if now.duration_since(self.last_metadata) >= Duration::from_secs(1) {
            self.last_metadata = now;
            self.pending.retain(|_, request| {
                let keep = now.duration_since(request.created) <= NEGOTIATION_TTL;
                if !keep {
                    request.cancel.send_replace(true);
                }
                keep
            });
            self.peers
                .retain(|_, peer| now.duration_since(peer.seen) <= HOST_TTL * 3);
            self.refresh_incoming();
            self.refresh_peers();
        }
        if !self.retiring
            && self.membership_job.is_none()
            && now.duration_since(self.last_membership) >= Duration::from_secs(5)
            && let Some(request) = &self.request
        {
            self.last_membership = now;
            self.membership_binding = Some(request.id.clone());
            self.membership_job = Some(tokio::spawn(operations::discover_targets(
                self.client.clone(),
                self.provider.account_id.clone(),
                Some(request.peer.peer.target.clone()),
                self.event_stop.subscribe(),
            )));
        }
        if self
            .pending_target
            .as_ref()
            .is_some_and(|p| p.created.elapsed() > DISCOVERY_WAIT)
        {
            self.pending_target.take();
            self.fail("No desktop host answered on the selected device".into());
        }
        let timed_out = !self.retiring
            && self.request.as_ref().is_some_and(|request| {
                request.created.elapsed() > NEGOTIATION_TTL
                    // After consent and route readiness, source selection belongs
                    // to the host. Media connection deadlines start after its Offer.
                    && !(request.accepted && !request.hosting()
                        && (request.route == SelectedRoute::Direct
                            || self.route.as_ref().is_some_and(ControllerRoute::is_ready)))
                    && self.media.is_none()
                    && self.starting.is_none()
            });
        if timed_out {
            self.fail("The desktop request expired".into());
            let report = self.close_session(true).await;
            self.retain_report(&report);
        }
    }

    fn refresh_peers(&self) {
        self.edit(|snapshot| {
            snapshot.peers = self
                .peers
                .values()
                .map(|known| {
                    let mut peer = known.peer.clone();
                    peer.online = known.seen.elapsed() <= HOST_TTL;
                    peer
                })
                .collect()
        });
    }
    fn refresh_incoming(&self) {
        self.edit(|snapshot| {
            snapshot.incoming = self
                .pending
                .values()
                .filter(|r| r.confirmed)
                .map(|r| Incoming {
                    id: r.id.clone(),
                    peer: r.peer.peer.clone(),
                    wants_control: r.want_control,
                    sharing: r.sharing,
                    route: r.route,
                })
                .collect()
        });
    }
    fn retain_report(&self, report: &ShutdownReport) {
        self.edit(|snapshot| {
            if let Some(release) = &report.input_release {
                snapshot.release_report = Some(release.clone());
            }
            if !report.errors.is_empty() && snapshot.error.is_none() {
                snapshot.error = Some(report.errors.join("; "));
            }
        });
    }

    async fn close_session(&mut self, notify: bool) -> ShutdownReport {
        self.retiring = true;
        self.shared.session_epoch.fetch_add(1, Ordering::AcqRel);
        self.shared.input_admitted.store(false, Ordering::Release);
        self.shared
            .control_requested
            .store(false, Ordering::Release);
        self.queued_input.clear();
        self.pending_target.take();
        if let Some(request) = &self.request {
            request.cancel.send_replace(true);
        }
        if let Some(stop) = &self.start_stop {
            stop.send_replace(true);
        }
        let mut report = ShutdownReport {
            joined: true,
            ..Default::default()
        };
        if self.cleanup_uncertain {
            report.joined = false;
            report
                .errors
                .push("Desktop native ownership was lost after a worker panic".into());
        }
        if let Some(job) = self.starting.take() {
            match job.await {
                Ok(Ok(Started::Host(host))) => self.media = Some(host.media),
                Ok(Ok(Started::Viewer(viewer))) => self.media = Some(viewer.media),
                Ok(Err(failure)) => {
                    self.media = failure.cleanup;
                    report.errors.push(failure.message);
                }
                Err(_) => {
                    self.cleanup_uncertain = true;
                    report.joined = false;
                    report.errors.push(
                        "Desktop start worker panicked; native cleanup is unconfirmed".into(),
                    );
                }
            }
        }
        if let Some(route) = &self.route {
            route.prepare_media_stop();
        }
        if let Some(media) = &mut self.media {
            let closed = media.stop().await;
            report.joined &= closed.joined;
            report.cleanup_pending |= closed.cleanup_pending;
            report.input_release = closed.input_release;
            report.errors.extend(closed.errors);
            if closed.joined {
                self.media.take();
            }
        }
        if let Some(pending) = self.backend.cleanup_status() {
            report.cleanup_pending = true;
            report.input_release = Some(pending);
        }
        if report.joined {
            let control_was_granted = self
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session
                .as_ref()
                .is_some_and(|s| s.control_granted);
            let local_input_released = self.request.as_ref().is_none_or(|request| {
                !request.hosting()
                    || !request.want_control
                    || (!control_was_granted
                        && report.input_release.is_none()
                        && !report.cleanup_pending)
                    || report.input_release.as_ref().is_some_and(|release| {
                        release.unreleased_keys == 0
                            && release.unreleased_buttons == 0
                            && release.unreleased_transient == 0
                            && release.errors.is_empty()
                    })
            });
            if let Some(route) = &mut self.route {
                let closed = route.close(report.joined, local_input_released).await;
                report.joined &= closed.local_joined;
                report.cleanup_pending |= closed.cleanup_pending;
                report.errors.extend(closed.errors.clone());
                let locally_joined = closed.local_joined;
                self.edit(|snapshot| snapshot.route_report = Some(closed));
                if locally_joined {
                    self.route_dispatch.send_replace(None);
                    self.route.take();
                }
            }
        }
        if notify
            && let Some(request) = self.request.clone()
            && let Err(error) = self
                .send_terminal(
                    &request.peer,
                    Signal::Stop {
                        id: request.id.clone(),
                    },
                )
                .await
        {
            report.errors.push(error);
        }
        if report.joined {
            self.retiring = false;
            self.request.take();
            self.start_stop.take();
            self.shared
                .frames
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            self.edit(|s| {
                if let Some(session) = &mut s.session {
                    session.control_active = false;
                    session.control_ready = false;
                }
            });
        }
        report
    }

    async fn close_workspace(&mut self) -> ShutdownReport {
        self.phase("stopping");
        for request in self.pending.values() {
            request.cancel.send_replace(true);
        }
        let mut report = self.close_session(true).await;
        if self.route.is_some() {
            // A retained media/route job may still require ingress to finish
            // releasing input. Remote-ACK uncertainty alone never retains it.
            self.retain_report(&report);
            return report;
        }
        self.event_stop.send_replace(true);
        if let Some(job) = self.event_job.take()
            && job.await.is_err()
        {
            report
                .errors
                .push("Desktop Provider event worker failed during closure".into());
        }
        if let Some(job) = self.outbox_job.take() {
            match job.await {
                Ok(errors) => report.errors.extend(errors),
                Err(_) => report
                    .errors
                    .push("Desktop signaling worker failed during closure".into()),
            }
        }
        if let Some(job) = self.discovery_job.take()
            && job.await.is_err()
        {
            report
                .errors
                .push("Desktop discovery worker failed during closure".into());
        }
        if let Some(job) = self.membership_job.take()
            && job.await.is_err()
        {
            report
                .errors
                .push("Desktop membership worker failed during closure".into());
        }
        if let Some(job) = self.sources_job.take()
            && job.await.is_err()
        {
            self.cleanup_uncertain = true;
            report.joined = false;
            report
                .errors
                .push("Desktop source catalogue ownership could not be confirmed".into());
        }
        for request in self.pending.values() {
            request.cancel.send_replace(true);
        }
        self.pending.clear();
        self.refresh_incoming();
        if report.joined {
            self.backend.retire_context(&self.provider);
        }
        self.retain_report(&report);
        self.phase(if report.joined { "ended" } else { "failed" });
        report
    }
}

async fn event_floor(client: &Client) -> Result<u64, String> {
    // Durable invitations are not live discovery. Establish the current local
    // event tail before exposing this new workspace instance.
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut cursor = 0;
        loop {
            let records = client
                .poll_events(cursor, 64)
                .await
                .map_err(|e| e.to_string())?;
            let Some(next) = records.iter().map(|record| record.sequence).max() else {
                return Ok(cursor);
            };
            if next <= cursor {
                return Err("Desktop event cursor did not advance".to_owned());
            }
            cursor = next;
        }
    })
    .await
    .map_err(|_| "Desktop event history could not be reconciled in time".to_owned())?
}

async fn read_events(
    client: Arc<Client>,
    mut cursor: u64,
    mut stop: watch::Receiver<bool>,
    events: mpsc::Sender<Result<Event, String>>,
    mut route_dispatch: watch::Receiver<Option<crate::controller_route::RouteDispatch>>,
) {
    const MAX_PENDING_EVENTS: usize = 128;
    let mut pending = std::collections::VecDeque::new();
    let mut terminal_error = None;
    loop {
        if *stop.borrow() {
            return;
        }
        // A newly installed route may match records buffered before its setup
        // finished. Consume those without waiting for the actor's normal queue.
        if let Some(dispatch) = route_dispatch.borrow().as_ref() {
            pending.retain(|event| !dispatch.consume(event));
        }
        while let Some(event) = pending.pop_front() {
            match events.try_send(Ok(event)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(Ok(event))) => {
                    pending.push_front(event);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(Err(_))) => unreachable!(),
            }
        }
        if let Some(error) = terminal_error.take() {
            // Preserve already accepted event order and the actual failure.
            // Intentional owner shutdown must still be able to join this task.
            while let Some(event) = pending.pop_front() {
                tokio::select! {
                    biased;
                    _ = stop.changed() => return,
                    sent = events.send(Ok(event)) => if sent.is_err() { return; },
                }
            }
            tokio::select! {
                biased;
                _ = stop.changed() => {}
                _ = events.send(Err(error)) => {}
            }
            return;
        }
        let next = client.wait_events(cursor, 64, Duration::from_secs(1));
        tokio::pin!(next);
        let next = loop {
            // Keep the same SDK request alive while delivering buffered ordinary
            // events. A full actor queue never prevents receipt of route ACKs.
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                changed = route_dispatch.changed(), if route_dispatch.has_changed().is_ok() => {
                    if changed.is_ok()
                        && let Some(dispatch) = route_dispatch.borrow().as_ref()
                    {
                        pending.retain(|event| !dispatch.consume(event));
                    }
                }
                result = &mut next => break result,
                permit = events.reserve(), if !pending.is_empty() => {
                    let Ok(permit) = permit else { return; };
                    if let Some(event) = pending.pop_front() {
                        let consumed = route_dispatch
                            .borrow()
                            .as_ref()
                            .is_some_and(|dispatch| dispatch.consume(&event));
                        if !consumed {
                            permit.send(Ok(event));
                        }
                    }
                }
            }
        };
        match next {
            Ok(records) => {
                for record in records {
                    if record.sequence <= cursor {
                        continue;
                    }
                    cursor = record.sequence;
                    let consumed = route_dispatch
                        .borrow()
                        .as_ref()
                        .is_some_and(|dispatch| dispatch.consume(&record.event));
                    if consumed {
                        continue;
                    }
                    if pending.len() < MAX_PENDING_EVENTS {
                        pending.push_back(record.event);
                    } else if terminal_error.is_none() {
                        terminal_error = Some(
                            "Desktop Provider event backlog exceeded its bound; event delivery is incomplete"
                                .to_owned(),
                        );
                    }
                }
            }
            Err(error) => terminal_error = Some(error.to_string()),
        }
    }
}

fn publish_pause_epoch(pause: &watch::Sender<u64>, epoch: u64) {
    pause.send_modify(|current| *current = (*current).max(epoch));
}

fn peer_id(account: &str, device: &str) -> String {
    format!("{account}:{device}")
}
fn target_identity(
    target: &Target,
    local_account: &str,
) -> Result<(String, Option<String>), String> {
    match target {
        Target::Account { public_key } => Ok((public_key.clone(), None)),
        Target::AccountDevice {
            public_key,
            device_id,
        } => Ok((public_key.clone(), Some(device_id.clone()))),
        Target::Device { device_id } => Ok((local_account.into(), Some(device_id.clone()))),
        Target::Group { .. } => Err("Desktop discovery requires an account or device".into()),
    }
}
fn target_matches(target: &Target, peer: &HostPeer, local_account: &str) -> bool {
    match target {
        Target::Account { public_key } => peer.account_id.eq_ignore_ascii_case(public_key),
        Target::AccountDevice {
            public_key,
            device_id,
        } => peer.account_id.eq_ignore_ascii_case(public_key) && peer.device_id == *device_id,
        Target::Device { device_id } => {
            peer.account_id.eq_ignore_ascii_case(local_account) && peer.device_id == *device_id
        }
        Target::Group { .. } => false,
    }
}

#[cfg(test)]
#[path = "controller_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "controller_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(all(test, feature = "provider-route"))]
#[path = "controller_provider_tests.rs"]
mod provider_tests;

#[cfg(test)]
#[path = "controller_admission_tests.rs"]
mod admission_tests;
