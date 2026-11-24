//! Embedded desktop workspace. The adapter owns all media and provider jobs.
#![forbid(unsafe_code)]

#[path = "desktops/accessibility.rs"]
pub(crate) mod accessibility;

use super::super::{keyboard, muted_text_style, primary_button_style, surface_style};
use super::Context;
use iced::advanced::input_method;
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use iced::widget::{button, checkbox, column, container, image, responsive, row, scrollable, text};
use iced::{
    ContentFit, Element, Event, Length, Point, Rectangle, Size, Subscription, Task, Theme, Vector,
    alignment,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

pub type OperationFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// The concrete adapter binds its IPC client to this exact provider/account.
/// Attaching may observe requests, but must never start capture or grant control.
pub trait Backend: std::fmt::Debug + Send + Sync {
    fn attach(&self, context: Context) -> OperationFuture<Result<Arc<dyn Controller>, String>>;
    fn cleanup_status(&self) -> Option<centeral_streaming::backend::InputReleaseReport>;
    fn retry_cleanup(&self) -> OperationFuture<ShutdownOutcome>;
}

/// The owned actor orders commands, but Stop/shutdown must cancel a pending
/// picker or handshake instead of queueing behind it. Shutdown is idempotent
/// and resolves only after input, media, capture and listeners join.
pub trait Controller: std::fmt::Debug + Send + Sync {
    fn snapshot(&self) -> Snapshot;
    fn command(&self, command: Command) -> OperationFuture<Result<(), String>>;
    fn try_input(&self, event: ViewInput) -> Result<(), String>;
    fn shutdown(&self) -> OperationFuture<Result<ShutdownOutcome, String>>;
}

#[derive(Clone, Debug)]
pub struct ShutdownOutcome {
    pub joined: bool,
    pub cleanup_pending: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub online: bool,
    pub can_host: bool,
    pub can_control: bool,
}
impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = if self.name.trim().is_empty() {
            "Unnamed connection"
        } else {
            self.name.as_str()
        };
        let short: String = self.account_id.chars().take(8).collect();
        write!(
            f,
            "{name} ({short}){}",
            if self.online { "" } else { " - refresh needed" }
        )
    }
}

#[derive(Clone, Debug)]
pub struct Incoming {
    pub id: String,
    pub peer: Peer,
    pub wants_control: bool,
    pub offering: bool,
    pub route: RouteChoice,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RouteChoice {
    #[default]
    Direct,
    CenteralRelay,
}

impl RouteChoice {
    const ALL: [Self; 2] = [Self::Direct, Self::CenteralRelay];

    fn description(self) -> &'static str {
        match self {
            Self::Direct => "For devices that can reach each other directly.",
            Self::CenteralRelay => {
                "Compatibility route through your Centeral connection. Latency has not been measured."
            }
        }
    }
}

impl std::fmt::Display for RouteChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Direct => "Direct",
            Self::CenteralRelay => "Centeral relay",
        })
    }
}

impl From<centeral_streaming::controller_route::SelectedRoute> for RouteChoice {
    fn from(route: centeral_streaming::controller_route::SelectedRoute) -> Self {
        use centeral_streaming::controller_route::SelectedRoute;
        match route {
            SelectedRoute::Direct => Self::Direct,
            SelectedRoute::ProviderRelay => Self::CenteralRelay,
        }
    }
}

impl From<RouteChoice> for centeral_streaming::controller_route::SelectedRoute {
    fn from(route: RouteChoice) -> Self {
        match route {
            RouteChoice::Direct => Self::Direct,
            RouteChoice::CenteralRelay => Self::ProviderRelay,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    pub can_view: bool,
    pub can_share: bool,
    pub can_control: bool,
    pub can_share_control: bool,
    pub view_unavailable: Option<String>,
    pub share_unavailable: Option<String>,
    pub uses_system_picker: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureSource {
    pub id: String,
    pub label: String,
    pub can_control: bool,
}
impl std::fmt::Display for CaptureSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    SelectingSource,
    AwaitingApproval,
    Negotiating,
    AwaitingFrame,
    Live,
    Stopping,
    Ended,
    Failed,
}
impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "Ready",
            Self::SelectingSource => "Choose a screen or window",
            Self::AwaitingApproval => "Waiting for the other device",
            Self::Negotiating => "Connecting",
            Self::AwaitingFrame => "Waiting for the first frame",
            Self::Live => "Live",
            Self::Stopping => "Stopping and releasing controls",
            Self::Ended => "Session ended",
            Self::Failed => "Session interrupted",
        }
    }
    fn active(self) -> bool {
        !matches!(self, Self::Idle | Self::Ended | Self::Failed)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlState {
    #[default]
    ViewOnly,
    AwaitingPermission,
    Available,
    Active,
    Paused,
}

#[derive(Clone)]
pub struct Frame {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub handle: image::Handle,
}
impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("sequence", &self.sequence)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}
impl Frame {
    /// The decoder transfers ownership once; subsequent UI snapshots clone only
    /// the image handle. No PNG encoding or full-frame copy occurs in view().
    pub fn from_rgba(
        sequence: u64,
        width: u32,
        height: u32,
        rgba: impl Into<bytes::Bytes>,
    ) -> Result<Self, String> {
        let rgba = rgba.into();
        let expected = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or("Frame dimensions overflow")?;
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || expected > 64 * 1024 * 1024
            || expected != rgba.len() as u64
        {
            return Err("The decoded frame has invalid dimensions or byte length".into());
        }
        Ok(Self {
            sequence,
            width,
            height,
            handle: image::Handle::from_rgba(width, height, rgba),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub session_generation: u64,
    pub peers: Vec<Peer>,
    pub capture_sources: Vec<CaptureSource>,
    pub incoming: Vec<Incoming>,
    pub capabilities: Capabilities,
    pub phase: Phase,
    pub peer_name: Option<String>,
    pub route: Option<RouteChoice>,
    pub sharing: bool,
    pub control: ControlState,
    pub committed_text: bool,
    pub key_repeat: bool,
    pub source_name: Option<String>,
    pub frame: Option<Frame>,
    pub codec: Option<String>,
    pub actual_fps: Option<f32>,
    pub network_rtt_ms: Option<u32>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Command {
    RequestView {
        peer_id: String,
        with_control: bool,
        route: RouteChoice,
    },
    Share {
        peer_id: String,
        with_control: bool,
        source_id: Option<String>,
        route: RouteChoice,
    },
    Accept {
        request_id: String,
        with_control: bool,
        source_id: Option<String>,
    },
    Decline {
        request_id: String,
    },
    StopSession,
    PauseControl,
    ResumeControl,
    RefreshSources,
    RefreshHosts,
}

#[derive(Clone, Copy, Debug)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}
#[derive(Clone)]
pub enum ViewInput {
    PointerMove {
        x: u16,
        y: u16,
    },
    Button {
        button: PointerButton,
        pressed: bool,
    },
    Key {
        evdev: u16,
        pressed: bool,
    },
    KeyRepeat {
        evdev: u16,
    },
    CommittedText(String),
    Scroll {
        horizontal: bool,
        steps: i8,
    },
    ReleaseAll,
    Heartbeat,
}

impl std::fmt::Debug for ViewInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CommittedText(text) => formatter
                .debug_struct("CommittedText")
                .field("byte_len", &text.len())
                .finish(),
            Self::PointerMove { x, y } => formatter
                .debug_struct("PointerMove")
                .field("x", x)
                .field("y", y)
                .finish(),
            Self::Button { button, pressed } => formatter
                .debug_struct("Button")
                .field("button", button)
                .field("pressed", pressed)
                .finish(),
            Self::Key { evdev, pressed } => formatter
                .debug_struct("Key")
                .field("code", evdev)
                .field("pressed", pressed)
                .finish(),
            Self::KeyRepeat { evdev } => formatter
                .debug_struct("KeyRepeat")
                .field("code", evdev)
                .finish(),
            Self::Scroll { horizontal, steps } => formatter
                .debug_struct("Scroll")
                .field("horizontal", horizontal)
                .field("steps", steps)
                .finish(),
            Self::ReleaseAll => formatter.write_str("ReleaseAll"),
            Self::Heartbeat => formatter.write_str("Heartbeat"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionStamp {
    workspace: u64,
    session: u64,
}

#[derive(Clone, Debug)]
pub struct Pending {
    id: u64,
    context: Context,
}

#[derive(Clone, Debug)]
pub enum Message {
    Poll,
    SelectPeer(Peer),
    SelectSource(CaptureSource),
    SelectRoute(u64, RouteChoice),
    RefreshSources,
    RefreshHosts,
    SetControlRequested(u64, bool),
    RetryAttach,
    RequestView(u64),
    Share(u64),
    Accept(u64, String, bool),
    Decline(u64, String),
    Stop(SessionStamp),
    ResumeControl(SessionStamp),
    PauseControl(SessionStamp),
    Input(SessionStamp, ViewInput),
    InputError(SessionStamp, String),
    Attached(Pending, Result<Arc<dyn Controller>, String>),
    CommandFinished(u64, Context, Result<(), String>),
    Retired(u64, Result<ShutdownOutcome, String>),
    BackendCleaned(u64, ShutdownOutcome),
    RetryCleanup,
    DismissError,
}

pub struct State {
    backend: Option<Arc<dyn Backend>>,
    context: Option<Context>,
    controller: Option<(Pending, Arc<dyn Controller>)>,
    attaching: BTreeMap<u64, Context>,
    retiring: BTreeMap<u64, Arc<dyn Controller>>,
    retirement_running: BTreeSet<u64>,
    commands: BTreeSet<u64>,
    sequence: u64,
    snapshot: Snapshot,
    selected_peer: Option<Peer>,
    selected_source: Option<CaptureSource>,
    consumed_sources: BTreeSet<String>,
    selected_route: RouteChoice,
    error: Option<String>,
    cleanup_error: Option<String>,
    cleanup_warning: Option<String>,
    backend_cleanup: Option<centeral_streaming::backend::InputReleaseReport>,
    backend_cleanup_error: Option<String>,
    backend_retry_running: bool,
    backend_retry_id: Option<u64>,
    backend_unjoined: bool,
    exit_cleanup_requested: bool,
    exit_cleanup_attempted: bool,
    visible: bool,
    focused: bool,
    pause_pending: bool,
    stop_pending: bool,
    control_activation: u64,
    local_control: bool,
    control_requested: bool,
}
impl Default for State {
    fn default() -> Self {
        Self {
            backend: Some(Arc::new(NativeBackend::default())),
            context: None,
            controller: None,
            attaching: BTreeMap::new(),
            retiring: BTreeMap::new(),
            retirement_running: BTreeSet::new(),
            commands: BTreeSet::new(),
            sequence: 0,
            snapshot: Snapshot::default(),
            selected_peer: None,
            selected_source: None,
            consumed_sources: BTreeSet::new(),
            selected_route: RouteChoice::default(),
            error: None,
            cleanup_error: None,
            cleanup_warning: None,
            backend_cleanup: None,
            backend_cleanup_error: None,
            backend_retry_running: false,
            backend_retry_id: None,
            backend_unjoined: false,
            exit_cleanup_requested: false,
            exit_cleanup_attempted: false,
            visible: false,
            focused: true,
            pause_pending: false,
            stop_pending: false,
            control_activation: 0,
            local_control: false,
            control_requested: false,
        }
    }
}

pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    if state.context == context {
        return Task::none();
    }
    state.context = context;
    state.local_control = false;
    state.control_requested = false;
    state.snapshot = Snapshot::default();
    state.selected_peer = None;
    state.selected_source = None;
    state.consumed_sources.clear();
    state.selected_route = RouteChoice::default();
    state.error = None;
    let retiring = retire_current(state);
    Task::batch([retiring, maybe_attach(state)])
}

pub fn is_quiescent(state: &State) -> bool {
    state.controller.is_none()
        && state.attaching.is_empty()
        && state.retiring.is_empty()
        && state.commands.is_empty()
        && !state.backend_retry_running
        && !state.backend_unjoined
}

pub fn shutdown_error(state: &State) -> Option<&str> {
    state
        .backend_cleanup_error
        .as_deref()
        .or(state.cleanup_error.as_deref())
}

/// Actual local native input-release debt retained after all media jobs join.
/// Historical errors and an unconfirmed remote release are not local debt.
/// The shell must still check `is_quiescent` before admitting an exit decision.
pub fn input_release_debt(
    state: &State,
) -> Option<&centeral_streaming::backend::InputReleaseReport> {
    state.backend_cleanup.as_ref()
}

/// Synthetic shell-reducer fixture only; no capture, session, or worker is started.
#[cfg(test)]
pub(crate) fn exit_test_state(
    debt: Option<centeral_streaming::backend::InputReleaseReport>,
    retry_running: bool,
    historical_warning: Option<String>,
) -> State {
    State {
        backend: None,
        backend_cleanup_error: debt.as_ref().map(release_summary),
        backend_cleanup: debt,
        backend_retry_running: retry_running,
        backend_retry_id: retry_running.then_some(1),
        sequence: u64::from(retry_running),
        cleanup_warning: historical_warning,
        ..State::default()
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum WorkspaceTestScene {
    IdleError,
    IdleChoices,
    IdleLoading,
    IdleEmpty,
    IncomingControlRequest,
    IncomingControlOffer,
    ActiveViewer,
    ActiveViewerEmptyPeers(ControlState),
}

#[cfg(test)]
#[derive(Debug)]
struct WorkspaceTestBackend;

#[cfg(test)]
impl Backend for WorkspaceTestBackend {
    fn attach(&self, _: Context) -> OperationFuture<Result<Arc<dyn Controller>, String>> {
        Box::pin(async { Err("The render fixture cannot attach to a Provider".into()) })
    }

    fn cleanup_status(&self) -> Option<centeral_streaming::backend::InputReleaseReport> {
        None
    }

    fn retry_cleanup(&self) -> OperationFuture<ShutdownOutcome> {
        Box::pin(async {
            ShutdownOutcome {
                joined: false,
                cleanup_pending: false,
                error: Some("The render fixture cannot execute native cleanup".into()),
            }
        })
    }
}

#[cfg(test)]
#[derive(Debug)]
struct WorkspaceTestController(Snapshot);

#[cfg(test)]
impl Controller for WorkspaceTestController {
    fn snapshot(&self) -> Snapshot {
        self.0.clone()
    }

    fn command(&self, _: Command) -> OperationFuture<Result<(), String>> {
        Box::pin(async { Err("The render fixture cannot execute desktop commands".into()) })
    }

    fn try_input(&self, _: ViewInput) -> Result<(), String> {
        Err("The render fixture cannot deliver remote input".into())
    }

    fn shutdown(&self) -> OperationFuture<Result<ShutdownOutcome, String>> {
        Box::pin(async { Err("The render fixture has no live controller to shut down".into()) })
    }
}

/// A presentation fixture for real widgets and emitted local intents only.
/// No native backend, SDK client, media session, or worker is constructed.
#[cfg(test)]
pub(crate) fn workspace_test_state(scene: WorkspaceTestScene) -> State {
    let context = Context {
        account_id: "00".repeat(32),
        generation: 1,
        endpoint: centeral_sdk::Endpoint {
            port: 0,
            token: "render-fixture-not-an-endpoint".into(),
        },
        config_dir: std::path::PathBuf::from("render-fixture-unused"),
    };
    let peer = Peer {
        id: "render-fixture-peer".into(),
        account_id: "11".repeat(32),
        name: "Fixture workstation with a long descriptive device name".into(),
        online: !matches!(scene, WorkspaceTestScene::IdleError),
        can_host: true,
        can_control: true,
    };
    let active = matches!(
        scene,
        WorkspaceTestScene::ActiveViewer | WorkspaceTestScene::ActiveViewerEmptyPeers(_)
    );
    let choices = matches!(scene, WorkspaceTestScene::IdleChoices);
    let loading = matches!(scene, WorkspaceTestScene::IdleLoading);
    let directory_only = loading || matches!(scene, WorkspaceTestScene::IdleEmpty);
    let incoming = matches!(
        scene,
        WorkspaceTestScene::IncomingControlRequest | WorkspaceTestScene::IncomingControlOffer
    );
    let frame = active.then(|| {
        let mut pixels = vec![0_u8; 320 * 180 * 4];
        for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = index % 320;
            let y = index / 320;
            let color = if (156..164).contains(&x) && (20..160).contains(&y) {
                [235, 238, 245, 255]
            } else {
                [17, 91, 203, 255]
            };
            pixel.copy_from_slice(&color);
        }
        Frame::from_rgba(1, 320, 180, pixels).expect("bounded in-memory fixture frame")
    });
    let snapshot = Snapshot {
        session_generation: u64::from(active),
        peers: if directory_only || matches!(scene, WorkspaceTestScene::ActiveViewerEmptyPeers(_)) {
            Vec::new()
        } else {
            vec![peer.clone()]
        },
        incoming: if incoming {
            vec![Incoming {
                id: "render-fixture-incoming".into(),
                peer: peer.clone(),
                wants_control: true,
                offering: matches!(scene, WorkspaceTestScene::IncomingControlOffer),
                route: RouteChoice::Direct,
            }]
        } else { Vec::new() },
        capture_sources: if choices {
            vec![
                CaptureSource { id: "fixture-screen".into(), label: "Fixture screen".into(), can_control: true },
                CaptureSource { id: "fixture-window".into(), label: "Fixture window".into(), can_control: true },
            ]
        } else { Vec::new() },
        capabilities: Capabilities {
            can_view: true,
            can_share: true,
            can_control: true,
            can_share_control: true,
            uses_system_picker: !choices,
            ..Capabilities::default()
        },
        phase: if active { Phase::Live } else { Phase::Idle },
        peer_name: active.then(|| peer.name.clone()),
        route: active.then_some(RouteChoice::CenteralRelay),
        source_name: active.then(|| "Fixture shared desktop - long source label at 1920 x 1080".into()),
        control: match scene {
            WorkspaceTestScene::ActiveViewerEmptyPeers(control) => control,
            _ if active => ControlState::Active,
            _ => ControlState::ViewOnly,
        },
        committed_text: active,
        key_repeat: active,
        frame,
        codec: active.then(|| "H.264".into()),
        actual_fps: active.then_some(59.2),
        network_rtt_ms: active.then_some(26),
        error: (!active && !directory_only && !incoming).then(|| {
            let guidance = "Fixture connection error: the desktop did not answer the request. Check that Desktops is open on the other device, refresh the device list, and send a new request. DESKTOPS_ERROR_TAIL";
            if matches!(scene, WorkspaceTestScene::IdleError) {
                // Synthetic target, matching the attributed discovery-error format.
                format!("Discovery probe to account aaaaaaaaaaaa… failed: Centeral rejected the request (network): no peer target provided. {guidance}")
            } else {
                guidance.into()
            }
        }),
        ..Snapshot::default()
    };
    let controller: Arc<dyn Controller> = Arc::new(WorkspaceTestController(snapshot.clone()));
    State {
        backend: Some(Arc::new(WorkspaceTestBackend)),
        context: Some(context.clone()),
        controller: (!loading).then(|| {
            (
                Pending {
                    id: 1,
                    context: context.clone(),
                },
                controller,
            )
        }),
        // Inert request metadata only; no attach future or worker is created.
        attaching: if loading {
            BTreeMap::from([(1, context)])
        } else {
            BTreeMap::new()
        },
        retiring: BTreeMap::new(),
        retirement_running: BTreeSet::new(),
        commands: BTreeSet::new(),
        sequence: 1,
        snapshot,
        selected_peer: active.then_some(peer),
        selected_source: None,
        consumed_sources: BTreeSet::new(),
        selected_route: RouteChoice::default(),
        error: None,
        cleanup_error: None,
        cleanup_warning: None,
        backend_cleanup: None,
        backend_cleanup_error: None,
        backend_retry_running: false,
        backend_retry_id: None,
        backend_unjoined: false,
        exit_cleanup_requested: false,
        exit_cleanup_attempted: false,
        visible: true,
        focused: true,
        pause_pending: false,
        stop_pending: false,
        control_activation: u64::from(active),
        local_control: active,
        control_requested: false,
    }
}

/// Called once from app closing, after admitting no further feature actions.
pub fn prepare_exit(state: &mut State) -> Task<Message> {
    state.exit_cleanup_requested = true;
    let stop = set_context(state, None);
    Task::batch([stop, maybe_exit_cleanup(state)])
}

/// Cancel only an accepted app-close attempt; the shell restores its live context.
pub fn cancel_exit(state: &mut State) -> Task<Message> {
    state.exit_cleanup_requested = false;
    state.exit_cleanup_attempted = false;
    maybe_attach(state)
}

fn refresh_backend_cleanup(state: &mut State) {
    state.backend_cleanup = state
        .backend
        .as_ref()
        .and_then(|backend| backend.cleanup_status());
    if let Some(report) = &state.backend_cleanup {
        state.backend_cleanup_error = Some(release_summary(report));
    } else if !state.backend_unjoined {
        state.backend_cleanup_error = None;
    }
}

fn retry_backend_cleanup(state: &mut State) -> Task<Message> {
    // A retiring media owner may still be depositing its final input ledger.
    // Join that owner before retrying the separate, inert release registry.
    if state.backend_retry_running || !state.retiring.is_empty() {
        return Task::none();
    }
    refresh_backend_cleanup(state);
    if state.backend_cleanup.is_none() && !state.backend_unjoined {
        return Task::none();
    }
    let Some(backend) = state.backend.clone() else {
        return Task::none();
    };
    let Some(id) = next_id(state) else {
        return Task::none();
    };
    state.backend_retry_running = true;
    state.backend_retry_id = Some(id);
    Task::perform(backend.retry_cleanup(), move |outcome| {
        Message::BackendCleaned(id, outcome)
    })
}

fn maybe_exit_cleanup(state: &mut State) -> Task<Message> {
    if !state.exit_cleanup_requested
        || state.exit_cleanup_attempted
        || state.controller.is_some()
        || !state.attaching.is_empty()
        || !state.retiring.is_empty()
        || !state.commands.is_empty()
    {
        return Task::none();
    }
    state.exit_cleanup_attempted = true;
    retry_backend_cleanup(state)
}

pub fn focus_changed(state: &mut State, focused: bool) -> Task<Message> {
    state.focused = focused;
    if focused || currently_hosting(state) {
        Task::none()
    } else {
        pause_input(state)
    }
}

pub fn set_visible(state: &mut State, visible: bool) -> Task<Message> {
    state.visible = visible;
    if visible {
        maybe_attach(state)
    } else if currently_hosting(state) {
        Task::none()
    } else {
        pause_input(state)
    }
}

fn next_id(state: &mut State) -> Option<u64> {
    match state.sequence.checked_add(1) {
        Some(id) => {
            state.sequence = id;
            Some(id)
        }
        None => {
            state.error = Some("Restart Centeral before starting another desktop session.".into());
            None
        }
    }
}

fn maybe_attach(state: &mut State) -> Task<Message> {
    if state.exit_cleanup_requested
        || !state.visible
        || state.controller.is_some()
        || !state.attaching.is_empty()
        || !state.retiring.is_empty()
        || !state.commands.is_empty()
    {
        return Task::none();
    }
    let (Some(context), Some(backend)) = (state.context.clone(), state.backend.clone()) else {
        return Task::none();
    };
    let Some(id) = next_id(state) else {
        return Task::none();
    };
    state.attaching.insert(id, context.clone());
    let pending = Pending { id, context };
    Task::perform(backend.attach(pending.context.clone()), move |result| {
        Message::Attached(pending.clone(), result)
    })
}

fn retire_current(state: &mut State) -> Task<Message> {
    if let Some((pending, controller)) = state.controller.take() {
        state.retiring.insert(pending.id, controller);
        retire(state, pending.id)
    } else {
        Task::none()
    }
}

fn retire(state: &mut State, id: u64) -> Task<Message> {
    if state.retirement_running.contains(&id) {
        return Task::none();
    }
    let Some(controller) = state.retiring.get(&id).cloned() else {
        return Task::none();
    };
    state.retirement_running.insert(id);
    Task::perform(controller.shutdown(), move |result| {
        Message::Retired(id, result)
    })
}

fn command(state: &mut State, request: Command) -> Task<Message> {
    let Some((pending, controller)) = state.controller.clone() else {
        return Task::none();
    };
    if state.context.as_ref() != Some(&pending.context) {
        return Task::none();
    }
    let Some(id) = next_id(state) else {
        return Task::none();
    };
    state.commands.insert(id);
    Task::perform(controller.command(request), move |result| {
        Message::CommandFinished(id, pending.context.clone(), result)
    })
}

fn pause_input(state: &mut State) -> Task<Message> {
    state.local_control = false;
    if state.pause_pending || state.controller.is_none() {
        return Task::none();
    }
    if let Some((_, controller)) = state.controller.as_ref() {
        // Admission closes synchronously before the async release completes.
        if let Err(error) = controller.try_input(ViewInput::ReleaseAll) {
            state.error = Some(format!("Control paused: {error}"));
        }
    }
    state.pause_pending = true;
    command(state, Command::PauseControl)
}

fn workspace_id(state: &State) -> Option<u64> {
    state.controller.as_ref().map(|(pending, _)| pending.id)
}

fn session_stamp(state: &State) -> Option<SessionStamp> {
    workspace_id(state).map(|workspace| SessionStamp {
        workspace,
        session: state.snapshot.session_generation,
    })
}

fn current_stamp(state: &State, stamp: SessionStamp) -> bool {
    session_stamp(state) == Some(stamp)
}

fn source_ready(state: &State) -> bool {
    state.snapshot.capabilities.uses_system_picker
        || state.selected_source.as_ref().is_some_and(|source| {
            !state.consumed_sources.contains(&source.id)
                && state
                    .snapshot
                    .capture_sources
                    .iter()
                    .any(|current| current.id == source.id)
        })
}

fn consume_selected_source(state: &mut State) {
    if let Some(source) = state.selected_source.take() {
        // Catalogue choices are single-use. A retry needs a fresh local choice.
        state.consumed_sources.insert(source.id);
    }
}

fn currently_hosting(state: &State) -> bool {
    state
        .controller
        .as_ref()
        .is_some_and(|(_, controller)| controller.snapshot().sharing)
}

fn share_control_available(state: &State) -> bool {
    state.snapshot.capabilities.can_share_control
        && (state.snapshot.capabilities.uses_system_picker
            || state
                .selected_source
                .as_ref()
                .is_some_and(|source| source.can_control))
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::Attached(pending, result) => {
            if state.attaching.remove(&pending.id).is_none() {
                return Task::none();
            }
            match result {
                Ok(controller)
                    if state.context.as_ref() == Some(&pending.context)
                        && state.controller.is_none() =>
                {
                    state.snapshot = controller.snapshot();
                    state.controller = Some((pending, controller));
                    state.error = None;
                }
                Ok(controller) => {
                    state.retiring.insert(pending.id, controller);
                    return retire(state, pending.id);
                }
                Err(error) if state.context.as_ref() == Some(&pending.context) => {
                    state.error = Some(error)
                }
                Err(_) => return Task::batch([maybe_attach(state), maybe_exit_cleanup(state)]),
            }
        }
        Message::Retired(id, result) => {
            state.retirement_running.remove(&id);
            match result {
                Ok(outcome) if outcome.joined => {
                    state.retiring.remove(&id);
                    state.cleanup_warning = outcome.error.or_else(|| state.cleanup_warning.take());
                    if state.retiring.is_empty() {
                        state.cleanup_error = None;
                    }
                    refresh_backend_cleanup(state);
                    return Task::batch([maybe_attach(state), maybe_exit_cleanup(state)]);
                }
                Ok(outcome) => {
                    state.cleanup_error = Some(
                        outcome
                            .error
                            .unwrap_or_else(|| "Desktop cleanup is still running".into()),
                    )
                }
                Err(error) => state.cleanup_error = Some(error),
            }
        }
        Message::BackendCleaned(id, outcome) => {
            if state.backend_retry_id != Some(id) {
                return Task::none();
            }
            state.backend_retry_id = None;
            state.backend_retry_running = false;
            state.backend_unjoined = !outcome.joined;
            refresh_backend_cleanup(state);
            if outcome.joined {
                state.cleanup_warning = outcome.error.or_else(|| state.cleanup_warning.take());
            } else if let Some(error) = outcome.error {
                state.backend_cleanup_error = Some(error);
            }
            if outcome.cleanup_pending && state.backend_cleanup.is_none() {
                state.backend_cleanup_error = Some(
                    "Remote input cleanup is still pending; its retained status is unavailable."
                        .into(),
                );
                state.backend_unjoined = true;
            }
        }
        Message::CommandFinished(id, context, result) => {
            state.commands.remove(&id);
            if state.context.as_ref() == Some(&context)
                && let Err(error) = result
            {
                state.local_control = false;
                state.error = Some(error);
            }
            if state.commands.is_empty() {
                state.pause_pending = false;
                state.stop_pending = false;
            }
            return Task::batch([maybe_attach(state), maybe_exit_cleanup(state)]);
        }
        Message::RetryCleanup => {
            let ids: Vec<_> = state.retiring.keys().copied().collect();
            let owned = Task::batch(ids.into_iter().map(|id| retire(state, id)));
            return Task::batch([owned, retry_backend_cleanup(state)]);
        }
        Message::Poll => {
            refresh_backend_cleanup(state);
            if let Some((pending, controller)) = state.controller.as_ref()
                && state.context.as_ref() == Some(&pending.context)
            {
                let snapshot = controller.snapshot();
                if snapshot.session_generation != state.snapshot.session_generation
                    || snapshot.phase != Phase::Live
                {
                    state.local_control = false;
                }
                state.snapshot = snapshot;
                state.consumed_sources.retain(|id| {
                    state
                        .snapshot
                        .capture_sources
                        .iter()
                        .any(|source| &source.id == id)
                });
                if let Some(selected) = state.selected_peer.as_ref() {
                    state.selected_peer = state
                        .snapshot
                        .peers
                        .iter()
                        .find(|peer| peer.id == selected.id)
                        .cloned();
                }
            }
        }
        Message::SelectSource(source) => {
            if !state.snapshot.phase.active()
                && state.commands.is_empty()
                && !state.consumed_sources.contains(&source.id)
                && state.snapshot.capture_sources.contains(&source)
            {
                state.selected_source = Some(source);
            }
        }
        Message::SelectRoute(workspace, route) => {
            if workspace_id(state) == Some(workspace)
                && !state.snapshot.phase.active()
                && state.commands.is_empty()
            {
                state.selected_route = route;
            }
        }
        Message::RefreshSources => {
            if !state.snapshot.phase.active() && state.commands.is_empty() {
                return command(state, Command::RefreshSources);
            }
        }
        Message::RefreshHosts => {
            if !state.snapshot.phase.active() && state.commands.is_empty() {
                return command(state, Command::RefreshHosts);
            }
        }
        Message::RetryAttach => {
            state.error = None;
            return maybe_attach(state);
        }
        Message::SelectPeer(peer) => {
            if !state.snapshot.phase.active() && state.snapshot.peers.contains(&peer) {
                state.selected_peer = Some(peer);
            }
        }
        Message::SetControlRequested(workspace, enabled) => {
            if workspace_id(state) == Some(workspace)
                && !state.snapshot.phase.active()
                && state.commands.is_empty()
                && state.snapshot.capabilities.can_control
            {
                state.control_requested = enabled;
            }
        }
        Message::RequestView(workspace) | Message::Share(workspace) => {
            if workspace_id(state) != Some(workspace) {
                return Task::none();
            }
            if !state.commands.is_empty() || state.snapshot.phase.active() {
                return Task::none();
            }
            let Some(peer) = state.selected_peer.as_ref().filter(|peer| peer.online) else {
                return Task::none();
            };
            let sharing = matches!(message, Message::Share(_));
            if sharing && !source_ready(state) {
                return Task::none();
            }
            if sharing
                && (state.backend_cleanup.is_some()
                    || state.backend_retry_running
                    || state.backend_unjoined)
            {
                state.error = Some(
                    "Finish releasing the previous remote controls before sharing again.".into(),
                );
                return Task::none();
            }
            if state.control_requested
                && !(if sharing {
                    share_control_available(state)
                } else {
                    peer.can_control
                })
            {
                state.error = Some("Keyboard and mouse control is unavailable for this source. Turn off Request keyboard and mouse control to continue viewing.".into());
                return Task::none();
            }
            if !(if sharing {
                state.snapshot.capabilities.can_share
            } else {
                state.snapshot.capabilities.can_view && peer.can_host
            }) {
                return Task::none();
            }
            let request = if sharing {
                Command::Share {
                    peer_id: peer.id.clone(),
                    with_control: state.control_requested
                        && state.snapshot.capabilities.can_control,
                    source_id: state
                        .selected_source
                        .as_ref()
                        .map(|source| source.id.clone()),
                    route: state.selected_route,
                }
            } else {
                Command::RequestView {
                    peer_id: peer.id.clone(),
                    with_control: state.control_requested
                        && state.snapshot.capabilities.can_control,
                    route: state.selected_route,
                }
            };
            if sharing {
                consume_selected_source(state);
            }
            state.error = None;
            return command(state, request);
        }
        Message::Accept(workspace, id, with_control) => {
            if workspace_id(state) != Some(workspace) {
                return Task::none();
            }
            if state.snapshot.phase.active() || !state.commands.is_empty() {
                return Task::none();
            }
            let Some(request) = state
                .snapshot
                .incoming
                .iter()
                .find(|request| request.id == id)
            else {
                return Task::none();
            };
            if (!request.offering
                && (!state.snapshot.capabilities.can_share
                    || !source_ready(state)
                    || state.backend_cleanup.is_some()
                    || state.backend_retry_running
                    || state.backend_unjoined))
                || (with_control
                    && (!request.wants_control
                        || !(if request.offering {
                            request.peer.can_control
                        } else {
                            share_control_available(state)
                        })))
            {
                return Task::none();
            }
            let source_id = state
                .selected_source
                .as_ref()
                .map(|source| source.id.clone());
            if !request.offering {
                consume_selected_source(state);
            }
            return command(
                state,
                Command::Accept {
                    request_id: id,
                    with_control,
                    source_id,
                },
            );
        }
        Message::Decline(workspace, id) => {
            if workspace_id(state) != Some(workspace) {
                return Task::none();
            }
            if state
                .snapshot
                .incoming
                .iter()
                .any(|request| request.id == id)
            {
                return command(state, Command::Decline { request_id: id });
            }
        }
        Message::Stop(stamp) => {
            if !current_stamp(state, stamp) || state.stop_pending {
                return Task::none();
            }
            state.stop_pending = true;
            state.local_control = false;
            if let Some((_, controller)) = state.controller.as_ref()
                && let Err(error) = controller.try_input(ViewInput::ReleaseAll)
            {
                state.error = Some(format!("Releasing controls: {error}"));
            }
            return command(state, Command::StopSession);
        }
        Message::PauseControl(stamp) => {
            if current_stamp(state, stamp) {
                return pause_input(state);
            }
        }
        Message::ResumeControl(stamp) => {
            if !current_stamp(state, stamp) || !state.commands.is_empty() {
                return Task::none();
            }
            if state.visible
                && state.focused
                && state.snapshot.phase == Phase::Live
                && matches!(
                    state.snapshot.control,
                    ControlState::Available | ControlState::Paused | ControlState::Active
                )
            {
                let Some(activation) = state.control_activation.checked_add(1) else {
                    state.error = Some("Restart Centeral before enabling control again.".into());
                    return Task::none();
                };
                state.control_activation = activation;
                state.local_control = true;
                return command(state, Command::ResumeControl);
            }
        }
        Message::Input(stamp, event) => {
            if !current_stamp(state, stamp) || state.pause_pending || state.stop_pending {
                return Task::none();
            }
            if state.local_control
                && !state.snapshot.sharing
                && state.visible
                && state.focused
                && state.snapshot.phase == Phase::Live
                && state.snapshot.control == ControlState::Active
                && let Some((_, controller)) = state.controller.as_ref()
                && let Err(error) = controller.try_input(event)
            {
                state.error = Some(format!("Control paused: {error}"));
                return pause_input(state);
            }
        }
        Message::InputError(stamp, error) => {
            if current_stamp(state, stamp) && !state.snapshot.sharing {
                state.error = Some(error);
                return pause_input(state);
            }
        }
        Message::DismissError => state.error = None,
    }
    Task::none()
}

pub fn subscription(state: &State) -> Subscription<Message> {
    if state.controller.is_some()
        || state.backend_cleanup.is_some()
        || state.backend_retry_running
        || state.backend_unjoined
    {
        let period = if state.visible && state.snapshot.phase == Phase::Live {
            16
        } else {
            100
        };
        iced::time::every(Duration::from_millis(period)).map(|_| Message::Poll)
    } else {
        Subscription::none()
    }
}

fn action<'a>(
    access: Option<&accessibility::Ui<'_>>,
    label: &'a str,
    id: impl AsRef<str>,
    message: Option<Message>,
) -> Element<'a, Message> {
    let key = id.as_ref();
    let semantic_message = message.clone();
    let content = keyboard::keyboard_control(
        format!("centeral-desktops-{}", key),
        message.clone(),
        button(label)
            .on_press_maybe(message)
            .padding([8, 12])
            .style(primary_button_style),
    );
    match access {
        Some(access) => access.wrap(
            key,
            label.to_owned(),
            accessibility::button(),
            semantic_message.as_ref(),
            content,
        ),
        None => content,
    }
}

fn choice(
    access: Option<&accessibility::Ui<'_>>,
    label: impl Into<String>,
    id: impl AsRef<str>,
    selected: bool,
    message: Option<Message>,
) -> Element<'static, Message> {
    let label = label.into();
    let semantic_label = label.clone();
    let semantic_message = message.clone();
    let key = id.as_ref();
    let label = if selected {
        format!("Selected: {label}")
    } else {
        label
    };
    let content = keyboard::keyboard_control(
        format!("centeral-desktops-{}", key),
        message.clone(),
        button(text(label).size(14).wrapping(text::Wrapping::WordOrGlyph))
            .width(Length::Fill)
            .padding([8, 12])
            .on_press_maybe(message)
            .style(move |theme, status| {
                if selected {
                    primary_button_style(theme, status)
                } else {
                    button::secondary(theme, status)
                }
            }),
    );
    match access {
        Some(access) => access.wrap(
            key,
            semantic_label,
            accessibility::choice(selected),
            semantic_message.as_ref(),
            content,
        ),
        None => content,
    }
}

#[cfg(test)]
pub fn view(state: &State) -> Element<'_, Message> {
    responsive(move |size| workspace(state, size, None)).into()
}

pub fn view_with_accessibility<'a>(
    state: &'a State,
    owner: &'a crate::app::semantics::Accessibility,
) -> Element<'a, Message> {
    responsive(move |size| workspace(state, size, Some(owner))).into()
}

// Deliberate ordinary displayed guidance only; no hidden snapshot/value harvesting.
fn semantic_guidance<'a>(
    key: impl Into<iced::advanced::widget::Id>,
    value: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(
        key,
        iced_winit::accessibility::TextRole::Paragraph,
        value,
        false,
        content,
    )
}

fn workspace<'a>(
    state: &'a State,
    size: Size,
    owner: Option<&'a crate::app::semantics::Accessibility>,
) -> Element<'a, Message> {
    let compact = size.width < 680.0;
    let access = owner.map(|owner| accessibility::Ui::new(owner, state, compact));
    let access = access.as_ref();
    let workspace = workspace_id(state).unwrap_or(0);
    let mut controls = column![].spacing(8);
    if compact {
        controls = controls.push(text("Your connections").size(12).style(muted_text_style));
    }
    let can_start = !state.snapshot.phase.active()
        && state.commands.is_empty()
        && state.retiring.is_empty()
        && state.attaching.is_empty();
    let can_share_start = can_start
        && state.backend_cleanup.is_none()
        && !state.backend_retry_running
        && !state.backend_unjoined;
    controls = controls.push(text("Connection route").size(12).style(muted_text_style));
    if can_start {
        for route in RouteChoice::ALL {
            controls = controls.push(choice(
                access,
                route.to_string(),
                format!("route-{route:?}"),
                state.selected_route == route,
                Some(Message::SelectRoute(workspace, route)),
            ));
        }
        controls = controls.push(
            text(state.selected_route.description())
                .size(12)
                .style(muted_text_style),
        );
    } else {
        controls = controls.push(
            text(
                state
                    .snapshot
                    .route
                    .unwrap_or(state.selected_route)
                    .to_string(),
            )
            .size(14),
        );
    }
    if state.snapshot.phase == Phase::Failed && state.snapshot.route == Some(RouteChoice::Direct) {
        controls = controls.push(text("To try Centeral relay, select it and send a new request. Sharing must be approved again.").size(12));
    }
    controls = controls.push(
        text("Choose a connected device or person")
            .size(12)
            .style(muted_text_style),
    );
    for peer in &state.snapshot.peers {
        controls = controls.push(choice(
            access,
            peer.to_string(),
            format!("peer-{}", peer.id),
            state
                .selected_peer
                .as_ref()
                .is_some_and(|selected| selected.id == peer.id),
            can_start.then(|| Message::SelectPeer(peer.clone())),
        ));
    }
    if let Some(peer) = &state.selected_peer {
        controls = controls.push(
            text(&peer.account_id)
                .size(11)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(muted_text_style),
        );
    }
    let peer_ready = state.selected_peer.as_ref().is_some_and(|peer| peer.online);
    let view_action = action(
        access,
        "View desktop",
        "view",
        (can_start
            && peer_ready
            && state.snapshot.capabilities.can_view
            && state
                .selected_peer
                .as_ref()
                .is_some_and(|peer| peer.can_host))
        .then_some(Message::RequestView(workspace)),
    );
    let share_action = action(
        access,
        "Share this screen",
        "share",
        (can_share_start
            && peer_ready
            && state.snapshot.capabilities.can_share
            && source_ready(state))
        .then_some(Message::Share(workspace)),
    );
    let actions: Element<'_, Message> = if compact {
        row![view_action, share_action].spacing(8).into()
    } else {
        column![view_action, share_action].spacing(8).into()
    };
    controls = controls.push(actions);
    if state.snapshot.capabilities.can_share && !state.snapshot.capabilities.uses_system_picker {
        controls = controls.push(
            text("Screen or window to share")
                .size(12)
                .style(muted_text_style),
        );
        for source in state
            .snapshot
            .capture_sources
            .iter()
            .filter(|source| !state.consumed_sources.contains(&source.id))
        {
            controls = controls.push(choice(
                access,
                source.label.clone(),
                format!("source-{}", source.id),
                state
                    .selected_source
                    .as_ref()
                    .is_some_and(|selected| selected.id == source.id),
                can_start.then(|| Message::SelectSource(source.clone())),
            ));
        }
        controls = controls.push(action(
            access,
            "Refresh sources",
            "refresh-sources",
            can_start.then_some(Message::RefreshSources),
        ));
    }
    let control_request_message = (can_start && state.snapshot.capabilities.can_control).then_some(
        Message::SetControlRequested(workspace, !state.control_requested),
    );
    let control_request = keyboard::keyboard_control(
        "centeral-desktops-request-control".to_owned(),
        (can_start && state.snapshot.capabilities.can_control).then_some(
            Message::SetControlRequested(workspace, !state.control_requested),
        ),
        checkbox(state.control_requested)
            .label("Request keyboard and mouse control")
            .text_wrapping(text::Wrapping::WordOrGlyph)
            .width(Length::Fill)
            .on_toggle_maybe(
                (can_start && state.snapshot.capabilities.can_control)
                    .then_some(move |enabled| Message::SetControlRequested(workspace, enabled)),
            ),
    );
    controls = controls.push(match access {
        Some(access) => access.wrap(
            "request-control",
            "Request keyboard and mouse control".into(),
            accessibility::checkbox(state.control_requested),
            control_request_message.as_ref(),
            control_request,
        ),
        None => control_request,
    });
    if state.control_requested {
        let guidance = "Control needs system support and permission on the sharing computer. Turn off Request keyboard and mouse control to view only.";
        controls = controls.push(semantic_guidance(
            "desktops-control-request-guidance",
            guidance.into(),
            text(guidance).size(12).style(muted_text_style),
        ));
    }

    if state.context.is_none() {
        controls = controls.push(semantic_guidance(
            "desktops-open-account",
            "Open your account to connect to a desktop.".into(),
            text("Open your account to connect to a desktop.").size(14),
        ));
    } else if state.backend.is_none() {
        controls = controls.push(semantic_guidance(
            "desktops-unavailable",
            "Desktop streaming is not available in this build.".into(),
            text("Desktop streaming is not available in this build.").size(14),
        ));
    } else if !state.attaching.is_empty() {
        controls = controls.push(semantic_guidance(
            "desktops-loading",
            "Loading your connected devices...".into(),
            text("Loading your connected devices...").size(14),
        ));
    } else if state.controller.is_none() && state.retiring.is_empty() && state.error.is_some() {
        controls = controls.push(action(
            access,
            "Retry connection",
            "retry-attach",
            Some(Message::RetryAttach),
        ));
    } else if state.snapshot.peers.is_empty()
        && state.controller.is_some()
        && !state.snapshot.phase.active()
    {
        controls = controls.push(semantic_guidance(
            "desktops-no-peers",
            "No desktops are responding. Open Desktops on a connected device, then refresh.".into(),
            text("No desktops are responding. Open Desktops on a connected device, then refresh.")
                .size(14),
        ));
    }
    if compact && state.controller.is_some() {
        controls = controls.push(action(
            access,
            "Refresh devices",
            "refresh-hosts",
            can_start.then_some(Message::RefreshHosts),
        ));
    }
    if let Some(reason) = &state.snapshot.capabilities.share_unavailable {
        controls = controls.push(semantic_guidance(
            "desktops-share-unavailable",
            reason.clone(),
            text(reason).size(12).style(muted_text_style),
        ));
    }
    if let Some(reason) = &state.snapshot.capabilities.view_unavailable {
        controls = controls.push(semantic_guidance(
            "desktops-view-unavailable",
            reason.clone(),
            text(reason).size(12).style(muted_text_style),
        ));
    }
    for request in &state.snapshot.incoming {
        let prompt = if request.offering {
            "is offering to share a desktop with you"
        } else if request.wants_control {
            "wants to view and control this desktop"
        } else {
            "wants to view this desktop"
        };
        let mut choices = column![
            action(
                access,
                if request.offering {
                    "View desktop"
                } else {
                    "Allow viewing"
                },
                format!("accept-view-{}", request.id),
                (can_start
                    && (request.offering
                        || (can_share_start
                            && state.snapshot.capabilities.can_share
                            && source_ready(state))))
                .then_some(Message::Accept(workspace, request.id.clone(), false))
            ),
            action(
                access,
                "Decline",
                format!("decline-{}", request.id),
                state
                    .commands
                    .is_empty()
                    .then_some(Message::Decline(workspace, request.id.clone()))
            ),
        ]
        .spacing(8);
        if request.wants_control
            && (if request.offering {
                request.peer.can_control
            } else {
                share_control_available(state)
            })
        {
            choices = choices.push(action(
                access,
                if request.offering {
                    "View with control"
                } else {
                    "Allow control"
                },
                format!("accept-control-{}", request.id),
                (can_start
                    && (request.offering
                        || (can_share_start
                            && state.snapshot.capabilities.can_share
                            && source_ready(state))))
                .then_some(Message::Accept(workspace, request.id.clone(), true)),
            ));
        }
        let control_guidance = request.wants_control.then(|| {
            let guidance = if request.offering {
                "Control needs system support and permission on the sharing computer. Choose View desktop to view only."
            } else {
                "Control needs system support and permission on this computer. Choose Allow viewing to share without control."
            };
            semantic_guidance(
                format!("desktops-control-guidance-{}", request.id),
                guidance.into(),
                text(guidance).size(12).style(muted_text_style),
            )
        });
        controls = controls.push(crate::app::semantics_groups::group(
            format!("desktops-incoming-{}", request.id),
            iced_winit::accessibility::GroupRole::Group,
            format!(
                "{} {prompt}. Connection: {}",
                request.peer.name, request.route
            ),
            column![
                text(format!("{} {prompt}", request.peer.name)).size(14),
                text(format!("Connection: {}", request.route))
                    .size(12)
                    .style(muted_text_style),
                semantic_guidance(
                    format!("desktops-request-guidance-{}", request.id),
                    if request.offering {
                        "The other device chooses what to share."
                    } else if state.snapshot.capabilities.uses_system_picker {
                        "Choose the screen or window in the system prompt."
                    } else {
                        "Select the screen or window above before allowing access."
                    }
                    .into(),
                    text(if request.offering {
                        "The other device chooses what to share."
                    } else if state.snapshot.capabilities.uses_system_picker {
                        "Choose the screen or window in the system prompt."
                    } else {
                        "Select the screen or window above before allowing access."
                    })
                    .size(12)
                    .style(muted_text_style)
                ),
            ]
            .extend(control_guidance)
            .push(choices)
            .spacing(8),
        ));
    }

    if let Some(error) = state.error.as_deref().or(state.snapshot.error.as_deref()) {
        controls = controls.push(semantic_guidance(
            "desktops-full-error",
            error.to_owned(),
            text(error).size(13),
        ));
    }
    if let Some(error) = &state.cleanup_error {
        controls = controls
            .push(semantic_guidance(
                "desktops-cleanup-error",
                format!("Desktop cleanup is incomplete: {error}"),
                text(format!("Desktop cleanup is incomplete: {error}")).size(13),
            ))
            .push(action(
                access,
                "Retry cleanup",
                "retry-cleanup",
                Some(Message::RetryCleanup),
            ));
    }
    if let Some(error) = &state.backend_cleanup_error {
        controls = controls.push(semantic_guidance(
            "desktops-release-error",
            error.clone(),
            text(error).size(13),
        ));
    }
    if state.backend_cleanup.is_some() || state.backend_unjoined || state.backend_retry_running {
        controls = controls.push(semantic_guidance(
            "desktops-release-guidance",
            "Viewing remains available. Release the previous controls before sharing again.".into(),
            text("Viewing remains available. Release the previous controls before sharing again.")
                .size(12)
                .style(muted_text_style),
        ));
        controls = controls.push(action(
            access,
            if state.backend_retry_running {
                "Releasing controls..."
            } else {
                "Retry control release"
            },
            "retry-control-release",
            (!state.backend_retry_running).then_some(Message::RetryCleanup),
        ));
    }
    if let Some(warning) = &state.cleanup_warning {
        controls = controls.push(semantic_guidance(
            "desktops-cleanup-warning",
            format!("Last session cleanup: {warning}"),
            text(format!("Last session cleanup: {warning}"))
                .size(12)
                .style(muted_text_style),
        ));
    }
    let mut body = column![];
    if compact && state.snapshot.phase.active() {
        body = body.push(viewport(state));
    } else if compact {
        // Welcome and setup share the available body above the fixed session bar.
        body = body.push(
            container(
                scrollable(
                    column![viewport_message(state), controls]
                        .spacing(12)
                        .width(Length::Fill),
                )
                .id("desktops-controls")
                .spacing(4)
                .height(Length::Fill),
            )
            .height(Length::Fill)
            .width(Length::Fill),
        );
    } else {
        // Keep discovery available when the setup controls overflow their viewport.
        let mut controls_header =
            column![text("Your connections").size(12).style(muted_text_style)].spacing(8);
        if state.controller.is_some() {
            controls_header = controls_header.push(action(
                access,
                "Refresh devices",
                "refresh-hosts",
                can_start.then_some(Message::RefreshHosts),
            ));
        }
        body = body.push(
            row![
                container(
                    column![
                        controls_header,
                        scrollable(controls)
                            .id("desktops-controls")
                            .spacing(4)
                            .height(Length::Fill),
                    ]
                    .spacing(12),
                )
                .width(260)
                .padding(16)
                .style(surface_style),
                viewport(state),
            ]
            .spacing(16)
            .height(Length::Fill),
        );
    }
    column![
        container(body.spacing(12)).height(Length::Fill),
        session_bar(state, compact, access)
    ]
    .spacing(12)
    .height(Length::Fill)
    .into()
}

fn session_bar<'a>(
    state: &'a State,
    compact: bool,
    access: Option<&accessibility::Ui<'_>>,
) -> Element<'a, Message> {
    let snap = &state.snapshot;
    let stamp = session_stamp(state);
    let phase = if !state.retiring.is_empty() {
        "Closing desktop workspace"
    } else {
        snap.phase.label()
    };
    let mut details = column![crate::app::semantics_groups::text(
        "desktops-phase",
        iced_winit::accessibility::TextRole::Status,
        phase.to_owned(),
        false,
        text(phase).size(14)
    )]
    .spacing(3);
    if let Some(peer) = &snap.peer_name {
        let label = if snap.sharing {
            "Sharing with"
        } else {
            "Viewing"
        };
        let identity = format!("{label} {}", concise(peer, 48));
        details = details.push(crate::app::semantics_groups::text(
            "desktops-peer",
            iced_winit::accessibility::TextRole::Label,
            identity.clone(),
            false,
            text(identity).size(12),
        ));
    }
    if let Some(source) = &snap.source_name {
        let label = concise(source, 64);
        details = details.push(crate::app::semantics_groups::text(
            "desktops-source",
            iced_winit::accessibility::TextRole::Label,
            label.clone(),
            false,
            text(label).size(12).style(muted_text_style),
        ));
    }
    if let Some(error) = state
        .backend_cleanup_error
        .as_deref()
        .or(state.cleanup_error.as_deref())
        .or(state.error.as_deref())
        .or(snap.error.as_deref())
    {
        let label = concise(error, 96);
        details = details.push(crate::app::semantics_groups::text(
            "desktops-error",
            iced_winit::accessibility::TextRole::Status,
            label.clone(),
            false,
            text(label).size(12),
        ));
    }
    let control = match snap.control {
        ControlState::ViewOnly => "View only",
        ControlState::AwaitingPermission => "Control permission pending",
        ControlState::Available => "Control available",
        ControlState::Active if snap.sharing || state.local_control => "Keyboard and mouse active",
        ControlState::Active => "Keyboard and mouse paused locally",
        ControlState::Paused => "Keyboard and mouse paused",
    };
    let mut metrics = vec![control.to_owned()];
    if let Some(route) = snap.route {
        metrics.push(match route {
            RouteChoice::Direct => "Direct".to_owned(),
            RouteChoice::CenteralRelay => "Centeral relay · compatibility route".to_owned(),
        });
    }
    if let Some(codec) = &snap.codec {
        metrics.push(codec.clone());
    }
    if let Some(fps) = snap
        .actual_fps
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        metrics.push(format!("Decode {fps:.0} fps"));
    }
    if let Some(rtt) = snap.network_rtt_ms {
        metrics.push(format!("Network RTT {rtt} ms"));
    }
    let metrics = metrics.join("  /  ");
    details = details.push(crate::app::semantics_groups::text(
        "desktops-metrics",
        iced_winit::accessibility::TextRole::Status,
        metrics.clone(),
        false,
        text(metrics).size(12).style(muted_text_style),
    ));
    let control_action =
        if snap.control == ControlState::Active && (snap.sharing || state.local_control) {
            action(
                access,
                if snap.sharing {
                    "Pause remote control"
                } else {
                    "Pause control"
                },
                "pause-control",
                stamp.map(Message::PauseControl),
            )
        } else {
            action(
                access,
                if snap.sharing {
                    "Allow remote control"
                } else {
                    "Enable control"
                },
                "resume-control",
                (snap.phase == Phase::Live
                    && state.visible
                    && state.focused
                    && matches!(
                        snap.control,
                        ControlState::Available | ControlState::Paused | ControlState::Active
                    ))
                .then_some(stamp)
                .flatten()
                .map(Message::ResumeControl),
            )
        };
    let buttons = row![
        control_action,
        action(
            access,
            "Stop",
            "stop",
            ((snap.phase.active() || !state.commands.is_empty())
                && snap.phase != Phase::Stopping
                && !state.stop_pending)
                .then_some(stamp)
                .flatten()
                .map(Message::Stop)
        ),
    ]
    .spacing(8);
    let content: Element<'_, Message> = if compact {
        let mut footer = column![details, buttons].spacing(8);
        if snap.phase.active()
            && (state.backend_cleanup.is_some()
                || state.backend_unjoined
                || state.backend_retry_running)
        {
            footer = footer.push(action(
                access,
                if state.backend_retry_running {
                    "Releasing controls..."
                } else {
                    "Retry control release"
                },
                "retry-control-release-footer",
                (!state.backend_retry_running).then_some(Message::RetryCleanup),
            ));
        }
        footer.into()
    } else {
        row![details.width(Length::Fill), buttons]
            .spacing(12)
            .align_y(alignment::Vertical::Center)
            .into()
    };
    container(content)
        .padding(12)
        .width(Length::Fill)
        .style(surface_style)
        .into()
}

fn viewport(state: &State) -> Element<'_, Message> {
    crate::app::semantics_groups::group(
        "desktops-local-viewport",
        iced_winit::accessibility::GroupRole::Region,
        format!(
            "Remote desktop viewport. {}. Use the local session controls to pause or stop. Remote application controls are not exposed here.",
            state.snapshot.phase.label()
        ),
        viewport_content(state),
    )
}

fn viewport_content(state: &State) -> Element<'_, Message> {
    let snap = &state.snapshot;
    if let Some(frame) = &snap.frame {
        let input_enabled = state.local_control
            && !snap.sharing
            && state.visible
            && state.focused
            && !state.pause_pending
            && !state.stop_pending
            && snap.control == ControlState::Active
            && snap.phase == Phase::Live;
        let frame_size = Size::new(frame.width as f32, frame.height as f32);
        let content: Element<'_, Message> = image(frame.handle.clone())
            .content_fit(ContentFit::Contain)
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        return column![
            RemoteViewport {
                content,
                input_enabled,
                frame_size,
                committed_text: snap.committed_text,
                key_repeat: snap.key_repeat,
                activation: state.control_activation,
                stamp: session_stamp(state).unwrap_or(SessionStamp {
                    workspace: 0,
                    session: 0
                })
            },
            text(if input_enabled {
                "Keyboard and mouse active. Ctrl+Alt+Esc releases control."
            } else {
                match snap.control {
                    ControlState::ViewOnly => {
                        "View only. Keyboard and mouse control is not enabled for this session."
                    }
                    ControlState::AwaitingPermission => {
                        "Waiting for control permission from the other device."
                    }
                    ControlState::Available => {
                        "Control is available. Choose Enable control to begin."
                    }
                    ControlState::Paused | ControlState::Active => "Keyboard and mouse paused.",
                }
            })
            .size(12)
            .style(muted_text_style),
        ]
        .spacing(6)
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
    }
    container(viewport_message(state))
        .padding(20)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(surface_style)
        .into()
}

fn viewport_message(state: &State) -> Element<'_, Message> {
    let snap = &state.snapshot;
    let title = if snap.sharing && snap.phase == Phase::Live {
        "You are sharing this screen"
    } else if snap.phase.active() {
        snap.phase.label()
    } else {
        "Your desktop, in Centeral"
    };
    let subtitle = if snap.phase == Phase::SelectingSource {
        "Use the system picker to choose what you share."
    } else if snap.phase == Phase::AwaitingFrame {
        "The session is connected. Waiting for a decoded video frame."
    } else if snap.sharing && snap.phase == Phase::Live {
        "Keep this window open. Stop ends sharing and releases remote controls."
    } else {
        "View a connected desktop or share a window. You decide when keyboard and mouse control is allowed."
    };
    column![
        semantic_guidance(
            "desktops-viewport-title",
            title.into(),
            text(title).size(18)
        ),
        semantic_guidance(
            "desktops-viewport-guidance",
            subtitle.into(),
            text(subtitle).size(14).style(muted_text_style)
        )
    ]
    .spacing(10)
    .max_width(420)
    .into()
}

struct RemoteViewport<'a> {
    content: Element<'a, Message>,
    input_enabled: bool,
    frame_size: Size,
    committed_text: bool,
    key_repeat: bool,
    stamp: SessionStamp,
    activation: u64,
}
#[derive(Default)]
struct ViewportFocus {
    active: bool,
    stamp: Option<SessionStamp>,
    pressed: BTreeSet<u16>,
    heartbeat_at: Option<std::time::Instant>,
    scroll_x: f32,
    scroll_y: f32,
    activation: u64,
    preedit: Option<input_method::Preedit>,
}

impl Widget<Message, Theme, iced::Renderer> for RemoteViewport<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ViewportFocus>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(ViewportFocus {
            active: self.input_enabled,
            stamp: Some(self.stamp),
            activation: self.activation,
            ..ViewportFocus::default()
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&self, tree: &mut Tree) {
        let focus = tree.state.downcast_mut::<ViewportFocus>();
        if focus.stamp != Some(self.stamp) {
            *focus = ViewportFocus {
                stamp: Some(self.stamp),
                activation: self.activation,
                ..ViewportFocus::default()
            };
        } else if !self.input_enabled {
            focus.active = false;
            focus.pressed.clear();
            focus.scroll_x = 0.0;
            focus.scroll_y = 0.0;
            focus.heartbeat_at = None;
            focus.preedit = None;
        }
        if self.input_enabled && focus.activation != self.activation {
            focus.active = true;
            focus.activation = self.activation;
        }
        tree.diff_children(std::slice::from_ref(&self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let focus = tree.state.downcast_mut::<ViewportFocus>();
        if !self.input_enabled {
            focus.active = false;
        }
        let point = cursor
            .position_in(layout.bounds())
            .and_then(|point| normalize_pointer(point, layout.bounds().size(), self.frame_size));
        if self.input_enabled {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                    if let Some((x, y)) = point {
                        focus.active = true;
                        if let Some(button) = pointer_button(*button) {
                            shell.publish(Message::Input(
                                self.stamp,
                                ViewInput::PointerMove { x, y },
                            ));
                            shell.publish(Message::Input(
                                self.stamp,
                                ViewInput::Button {
                                    button,
                                    pressed: true,
                                },
                            ));
                            shell.capture_event();
                        }
                    } else if focus.active {
                        focus.active = false;
                        shell.publish(Message::PauseControl(self.stamp));
                    }
                }
                Event::Mouse(mouse::Event::ButtonReleased(button)) if focus.active => {
                    if let Some(button) = pointer_button(*button) {
                        shell.publish(Message::Input(
                            self.stamp,
                            ViewInput::Button {
                                button,
                                pressed: false,
                            },
                        ));
                        shell.capture_event();
                    }
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if focus.active => {
                    if let Some((x, y)) = point {
                        shell.publish(Message::Input(self.stamp, ViewInput::PointerMove { x, y }));
                    } else {
                        focus.active = false;
                        shell.publish(Message::PauseControl(self.stamp));
                    }
                }
                Event::Mouse(mouse::Event::CursorLeft) if focus.active => {
                    focus.active = false;
                    focus.preedit = None;
                    shell.publish(Message::PauseControl(self.stamp));
                    shell.request_redraw();
                }
                Event::Mouse(mouse::Event::WheelScrolled { delta })
                    if focus.active && point.is_some() =>
                {
                    let (x, y) = match delta {
                        mouse::ScrollDelta::Lines { x, y } => (*x, *y),
                        mouse::ScrollDelta::Pixels { x, y } => (*x / 32.0, *y / 32.0),
                    };
                    for (horizontal, value, accumulator) in [
                        (true, -x, &mut focus.scroll_x),
                        (false, -y, &mut focus.scroll_y),
                    ] {
                        if let Some(steps) = accumulate_scroll(accumulator, value) {
                            shell.publish(Message::Input(
                                self.stamp,
                                ViewInput::Scroll { horizontal, steps },
                            ));
                        }
                    }
                    shell.capture_event();
                }
                Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    physical_key,
                    ..
                }) if focus.active => {
                    if modifiers.control()
                        && modifiers.alt()
                        && *key == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
                    {
                        focus.active = false;
                        focus.preedit = None;
                        shell.publish(Message::PauseControl(self.stamp));
                    } else if !focus
                        .preedit
                        .as_ref()
                        .is_some_and(|preedit| !preedit.content.is_empty())
                        && let Some(evdev) = evdev_code(*physical_key)
                    {
                        if focus.pressed.insert(evdev) {
                            shell.publish(Message::Input(
                                self.stamp,
                                ViewInput::Key {
                                    evdev,
                                    pressed: true,
                                },
                            ));
                        } else if self.key_repeat {
                            shell.publish(Message::Input(
                                self.stamp,
                                ViewInput::KeyRepeat { evdev },
                            ));
                        }
                    }
                    shell.capture_event();
                }
                Event::Keyboard(iced::keyboard::Event::KeyReleased { physical_key, .. })
                    if focus.active =>
                {
                    if let Some(evdev) = evdev_code(*physical_key)
                        && focus.pressed.remove(&evdev)
                    {
                        shell.publish(Message::Input(
                            self.stamp,
                            ViewInput::Key {
                                evdev,
                                pressed: false,
                            },
                        ));
                    }
                    shell.capture_event();
                }
                Event::InputMethod(event) if focus.active => {
                    match event {
                        input_method::Event::Opened => {
                            if self.committed_text {
                                focus.preedit = Some(input_method::Preedit::new());
                            }
                        }
                        input_method::Event::Closed => focus.preedit = None,
                        input_method::Event::Preedit(content, selection) => {
                            if self.committed_text {
                                if valid_ime_text(content, true) {
                                    if !content.is_empty() {
                                        release_viewport_keys(focus, self.stamp, shell);
                                    }
                                    focus.preedit = Some(input_method::Preedit {
                                        content: content.clone(),
                                        selection: bounded_ime_selection(
                                            content,
                                            selection.clone(),
                                        ),
                                        text_size: Some(iced::Pixels(16.0)),
                                    });
                                } else {
                                    reject_ime(
                                        focus,
                                        self.stamp,
                                        shell,
                                        "Composed text is limited to 128 characters without control characters.",
                                    );
                                }
                            }
                        }
                        input_method::Event::Commit(content) => {
                            if !self.committed_text {
                                reject_ime(
                                    focus,
                                    self.stamp,
                                    shell,
                                    "This desktop does not support composed text.",
                                );
                            } else if !content.is_empty() {
                                if valid_ime_text(content, false) {
                                    release_viewport_keys(focus, self.stamp, shell);
                                    shell.publish(Message::Input(
                                        self.stamp,
                                        ViewInput::CommittedText(content.clone()),
                                    ));
                                    focus.preedit = Some(input_method::Preedit::new());
                                } else {
                                    reject_ime(
                                        focus,
                                        self.stamp,
                                        shell,
                                        "Composed text is limited to 128 characters without control characters.",
                                    );
                                }
                            }
                        }
                    }
                    shell.capture_event();
                    shell.request_redraw();
                }
                Event::Window(iced::window::Event::Unfocused) if focus.active => {
                    focus.active = false;
                    focus.preedit = None;
                    shell.publish(Message::PauseControl(self.stamp));
                    shell.request_redraw();
                }
                Event::Window(iced::window::Event::RedrawRequested(now)) if focus.active => {
                    if self.committed_text {
                        let bounds = layout.bounds();
                        shell.request_input_method(&input_method::InputMethod::Enabled {
                            cursor: Rectangle::new(
                                Point::new(
                                    bounds.x + bounds.width.min(8.0),
                                    bounds.y + (bounds.height - 24.0).max(0.0),
                                ),
                                Size::new(1.0, bounds.height.min(20.0)),
                            ),
                            purpose: input_method::Purpose::Normal,
                            preedit: focus.preedit.clone(),
                        });
                    }
                    if focus.heartbeat_at.is_none_or(|previous| {
                        now.saturating_duration_since(previous) >= Duration::from_millis(400)
                    }) {
                        focus.heartbeat_at = Some(*now);
                        shell.publish(Message::Input(self.stamp, ViewInput::Heartbeat));
                    }
                }
                _ => {}
            }
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
}
impl<'a> From<RemoteViewport<'a>> for Element<'a, Message> {
    fn from(value: RemoteViewport<'a>) -> Self {
        Element::new(value)
    }
}

fn valid_ime_text(content: &str, allow_empty: bool) -> bool {
    (allow_empty || !content.is_empty())
        && content.len() <= 512
        && content.chars().take(129).count() <= 128
        && !content.chars().any(char::is_control)
}

fn bounded_ime_selection(
    content: &str,
    selection: Option<std::ops::Range<usize>>,
) -> Option<std::ops::Range<usize>> {
    selection.filter(|range| {
        range.start <= range.end
            && range.end <= content.len()
            && content.is_char_boundary(range.start)
            && content.is_char_boundary(range.end)
    })
}

fn release_viewport_keys(
    focus: &mut ViewportFocus,
    stamp: SessionStamp,
    shell: &mut Shell<'_, Message>,
) {
    // Text injection is a separate operation from held physical keys. Release
    // those first; subsequent native KeyReleased events are then harmless.
    for evdev in std::mem::take(&mut focus.pressed) {
        shell.publish(Message::Input(
            stamp,
            ViewInput::Key {
                evdev,
                pressed: false,
            },
        ));
    }
}

fn reject_ime(
    focus: &mut ViewportFocus,
    stamp: SessionStamp,
    shell: &mut Shell<'_, Message>,
    reason: &str,
) {
    focus.active = false;
    focus.preedit = None;
    shell.publish(Message::InputError(stamp, reason.to_owned()));
}

fn pointer_button(button: mouse::Button) -> Option<PointerButton> {
    match button {
        mouse::Button::Left => Some(PointerButton::Left),
        mouse::Button::Right => Some(PointerButton::Right),
        mouse::Button::Middle => Some(PointerButton::Middle),
        _ => None,
    }
}

fn accumulate_scroll(accumulator: &mut f32, delta: f32) -> Option<i8> {
    if !delta.is_finite() {
        return None;
    }
    *accumulator = (*accumulator + delta).clamp(-16.0, 16.0);
    let steps = accumulator.trunc().clamp(-8.0, 8.0) as i8;
    if steps == 0 {
        return None;
    }
    *accumulator -= f32::from(steps);
    Some(steps)
}

fn concise(value: &str, limit: usize) -> String {
    let mut chars = value.chars().map(|character| {
        if character.is_control() {
            ' '
        } else {
            character
        }
    });
    let mut text: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        text.push_str("...");
    }
    text
}

fn normalize_pointer(point: Point, viewport: Size, frame: Size) -> Option<(u16, u16)> {
    if ![
        point.x,
        point.y,
        viewport.width,
        viewport.height,
        frame.width,
        frame.height,
    ]
    .into_iter()
    .all(f32::is_finite)
        || viewport.width <= 0.0
        || viewport.height <= 0.0
        || frame.width <= 0.0
        || frame.height <= 0.0
    {
        return None;
    }
    let scale = (viewport.width / frame.width).min(viewport.height / frame.height);
    let width = frame.width * scale;
    let height = frame.height * scale;
    let x = (point.x - (viewport.width - width) / 2.0) / width;
    let y = (point.y - (viewport.height - height) / 2.0) / height;
    if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
        return None;
    }
    Some(((x * 65535.0).round() as u16, (y * 65535.0).round() as u16))
}

fn evdev_code(key: iced::keyboard::key::Physical) -> Option<u16> {
    use iced::keyboard::key::{Code, Physical};
    let Physical::Code(key) = key else {
        return None;
    };
    Some(match key {
        Code::Escape => 1,
        Code::Digit1 => 2,
        Code::Digit2 => 3,
        Code::Digit3 => 4,
        Code::Digit4 => 5,
        Code::Digit5 => 6,
        Code::Digit6 => 7,
        Code::Digit7 => 8,
        Code::Digit8 => 9,
        Code::Digit9 => 10,
        Code::Digit0 => 11,
        Code::Minus => 12,
        Code::Equal => 13,
        Code::Backspace => 14,
        Code::Tab => 15,
        Code::KeyQ => 16,
        Code::KeyW => 17,
        Code::KeyE => 18,
        Code::KeyR => 19,
        Code::KeyT => 20,
        Code::KeyY => 21,
        Code::KeyU => 22,
        Code::KeyI => 23,
        Code::KeyO => 24,
        Code::KeyP => 25,
        Code::BracketLeft => 26,
        Code::BracketRight => 27,
        Code::Enter => 28,
        Code::ControlLeft => 29,
        Code::KeyA => 30,
        Code::KeyS => 31,
        Code::KeyD => 32,
        Code::KeyF => 33,
        Code::KeyG => 34,
        Code::KeyH => 35,
        Code::KeyJ => 36,
        Code::KeyK => 37,
        Code::KeyL => 38,
        Code::Semicolon => 39,
        Code::Quote => 40,
        Code::Backquote => 41,
        Code::ShiftLeft => 42,
        Code::Backslash => 43,
        Code::KeyZ => 44,
        Code::KeyX => 45,
        Code::KeyC => 46,
        Code::KeyV => 47,
        Code::KeyB => 48,
        Code::KeyN => 49,
        Code::KeyM => 50,
        Code::Comma => 51,
        Code::Period => 52,
        Code::Slash => 53,
        Code::ShiftRight => 54,
        Code::NumpadMultiply => 55,
        Code::AltLeft => 56,
        Code::Space => 57,
        Code::CapsLock => 58,
        Code::F1 => 59,
        Code::F2 => 60,
        Code::F3 => 61,
        Code::F4 => 62,
        Code::F5 => 63,
        Code::F6 => 64,
        Code::F7 => 65,
        Code::F8 => 66,
        Code::F9 => 67,
        Code::F10 => 68,
        Code::NumLock => 69,
        Code::ScrollLock => 70,
        Code::Numpad7 => 71,
        Code::Numpad8 => 72,
        Code::Numpad9 => 73,
        Code::NumpadSubtract => 74,
        Code::Numpad4 => 75,
        Code::Numpad5 => 76,
        Code::Numpad6 => 77,
        Code::NumpadAdd => 78,
        Code::Numpad1 => 79,
        Code::Numpad2 => 80,
        Code::Numpad3 => 81,
        Code::Numpad0 => 82,
        Code::NumpadDecimal => 83,
        Code::IntlBackslash => 86,
        Code::F11 => 87,
        Code::F12 => 88,
        Code::NumpadEnter => 96,
        Code::ControlRight => 97,
        Code::NumpadDivide => 98,
        Code::PrintScreen => 99,
        Code::AltRight => 100,
        Code::Home => 102,
        Code::ArrowUp => 103,
        Code::PageUp => 104,
        Code::ArrowLeft => 105,
        Code::ArrowRight => 106,
        Code::End => 107,
        Code::ArrowDown => 108,
        Code::PageDown => 109,
        Code::Insert => 110,
        Code::Delete => 111,
        Code::Pause => 119,
        Code::SuperLeft => 125,
        Code::SuperRight => 126,
        Code::ContextMenu => 127,
        _ => return None,
    })
}

struct NativeBackend {
    inner: Arc<centeral_streaming::native_host::NativeBackend>,
}

impl Default for NativeBackend {
    fn default() -> Self {
        Self {
            inner: Arc::new(centeral_streaming::native_host::NativeBackend::new()),
        }
    }
}

impl std::fmt::Debug for NativeBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeBackend")
            .finish_non_exhaustive()
    }
}

impl Backend for NativeBackend {
    fn attach(&self, context: Context) -> OperationFuture<Result<Arc<dyn Controller>, String>> {
        let backend = self.inner.clone();
        Box::pin(async move {
            use centeral_streaming::{controller::WorkspaceController, types::ProviderContext};
            let owner = WorkspaceController::attach(
                ProviderContext {
                    account_id: context.account_id,
                    generation: context.generation,
                    endpoint: context.endpoint,
                },
                backend,
            )
            .await?;
            let controller = owner.controller();
            let decoded = Arc::new(std::sync::Mutex::new(DecodedView::default()));
            let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let worker = {
                let controller = controller.clone();
                let decoded = decoded.clone();
                let stopping = stopping.clone();
                tokio::task::spawn_blocking(move || decode_frames(controller, decoded, stopping))
            };
            Ok(Arc::new(NativeController {
                controller,
                owner: Arc::new(tokio::sync::Mutex::new(Some(owner))),
                decoded,
                stopping,
                worker: Arc::new(tokio::sync::Mutex::new(Some(worker))),
                worker_error: Arc::new(std::sync::Mutex::new(None)),
            }) as Arc<dyn Controller>)
        })
    }

    fn cleanup_status(&self) -> Option<centeral_streaming::backend::InputReleaseReport> {
        use centeral_streaming::backend::MediaBackend;
        self.inner.cleanup_status()
    }

    fn retry_cleanup(&self) -> OperationFuture<ShutdownOutcome> {
        use centeral_streaming::backend::MediaBackend;
        let retry = self.inner.retry_cleanup();
        Box::pin(async move { shutdown_outcome(retry.await) })
    }
}

#[derive(Default)]
struct DecodedView {
    session: Option<(String, u64)>,
    frame: Option<Frame>,
    error: Option<String>,
    fps: Option<f32>,
}

struct NativeController {
    controller: Arc<centeral_streaming::controller::WorkspaceController>,
    owner: Arc<tokio::sync::Mutex<Option<centeral_streaming::controller::WorkspaceOwner>>>,
    decoded: Arc<std::sync::Mutex<DecodedView>>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
    worker: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    worker_error: Arc<std::sync::Mutex<Option<String>>>,
}

impl std::fmt::Debug for NativeController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeController")
            .finish_non_exhaustive()
    }
}

impl Controller for NativeController {
    fn snapshot(&self) -> Snapshot {
        let current = self.controller.snapshot();
        let mut snapshot = Snapshot {
            peers: current
                .peers
                .iter()
                .map(|peer| Peer {
                    id: peer.id.clone(),
                    account_id: peer.account_id.clone(),
                    name: peer.name.clone(),
                    online: peer.online,
                    can_host: peer.can_host,
                    can_control: peer.can_control,
                })
                .collect(),
            capture_sources: current
                .capture_sources
                .iter()
                .map(|source| CaptureSource {
                    id: source.id.clone(),
                    label: source.label.clone(),
                    can_control: source.can_control,
                })
                .collect(),
            incoming: current
                .incoming
                .iter()
                .map(|request| Incoming {
                    id: request.id.clone(),
                    peer: Peer {
                        id: request.peer.id.clone(),
                        account_id: request.peer.account_id.clone(),
                        name: request.peer.name.clone(),
                        online: request.peer.online,
                        can_host: request.peer.can_host,
                        can_control: request.peer.can_control,
                    },
                    wants_control: request.wants_control,
                    offering: request.sharing,
                    route: request.route.into(),
                })
                .collect(),
            capabilities: Capabilities {
                can_view: true,
                can_share: current.capabilities.can_host,
                can_control: true,
                can_share_control: current.capabilities.can_control,
                view_unavailable: None,
                share_unavailable: current.capabilities.unavailable_reason.clone(),
                uses_system_picker: current.capabilities.uses_system_picker,
            },
            error: current.error.clone(),
            phase: phase_from_status(&current.phase),
            ..Snapshot::default()
        };
        if let Some(session) = &current.session {
            snapshot.session_generation = session.generation;
            snapshot.peer_name = Some(session.peer_name.clone());
            snapshot.route = Some(session.route.into());
            snapshot.source_name = session.source_name.clone();
            snapshot.sharing = session.hosting;
            snapshot.committed_text = session.committed_text;
            snapshot.key_repeat = session.key_repeat;
            snapshot.codec = Some("H.264".into());
            snapshot.phase = phase_from_status(&session.status);
            if snapshot.phase == Phase::Live && !session.hosting {
                snapshot.phase = Phase::AwaitingFrame;
            }
            snapshot.control = control_state(
                session.hosting,
                session.control_granted,
                session.control_permitted,
                session.control_ready,
                session.control_active,
            );
            match self.decoded.lock() {
                Ok(decoded)
                    if decoded.session.as_ref()
                        == Some(&(session.id.clone(), session.generation)) =>
                {
                    snapshot.error = snapshot.error.or_else(|| decoded.error.clone());
                    if !session.hosting
                        && matches!(snapshot.phase, Phase::AwaitingFrame | Phase::Live)
                    {
                        snapshot.frame = decoded.frame.clone();
                        snapshot.actual_fps = decoded.fps;
                        if snapshot.frame.is_some() {
                            snapshot.phase = Phase::Live;
                        }
                    }
                }
                Err(_) => snapshot.error = Some("The desktop decoder state is unavailable".into()),
                _ => {}
            }
        }
        if let Some(report) = current.release_report.as_ref()
            && (!report.errors.is_empty()
                || report.unreleased_keys != 0
                || report.unreleased_buttons != 0
                || report.unreleased_transient != 0)
        {
            snapshot.error = Some(format!(
                "Control release needs attention: {} keys, {} buttons, {} text events remain. {}",
                report.unreleased_keys,
                report.unreleased_buttons,
                report.unreleased_transient,
                report.errors.join("; ")
            ));
        }
        snapshot
    }

    fn command(&self, command: Command) -> OperationFuture<Result<(), String>> {
        let controller = self.controller.clone();
        Box::pin(async move {
            match command {
                Command::RequestView {
                    peer_id,
                    with_control,
                    route,
                } => {
                    controller
                        .request_view_via(&peer_id, with_control, route.into())
                        .await
                }
                Command::Share {
                    peer_id,
                    with_control,
                    source_id,
                    route,
                } => {
                    controller
                        .request_share_source_via(&peer_id, with_control, source_id, route.into())
                        .await
                }
                Command::Accept {
                    request_id,
                    with_control,
                    source_id,
                } => {
                    controller
                        .accept_source(&request_id, with_control, source_id)
                        .await
                }
                Command::Decline { request_id } => controller.decline(&request_id).await,
                Command::StopSession => controller.stop_session().await,
                Command::PauseControl => controller.pause_control(),
                Command::ResumeControl => controller.resume_control(),
                Command::RefreshSources => controller.refresh_sources().await,
                Command::RefreshHosts => controller.refresh_hosts().await,
            }
        })
    }

    fn try_input(&self, event: ViewInput) -> Result<(), String> {
        use centeral_streaming::input::{
            InputEvent, KeyState, PointerButton as RemoteButton, ScrollAxis,
        };
        if self.stopping.load(std::sync::atomic::Ordering::Acquire) {
            return Err("The desktop workspace is stopping".into());
        }
        let event = match event {
            ViewInput::PointerMove { x, y } => InputEvent::PointerMove { x, y },
            ViewInput::Button { button, pressed } => InputEvent::PointerButton {
                button: match button {
                    PointerButton::Left => RemoteButton::Left,
                    PointerButton::Right => RemoteButton::Right,
                    PointerButton::Middle => RemoteButton::Middle,
                },
                state: if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
            },
            ViewInput::Key { evdev, pressed } => InputEvent::Key {
                code: evdev,
                state: if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
            },
            ViewInput::KeyRepeat { evdev } => InputEvent::KeyRepeat { code: evdev },
            ViewInput::CommittedText(text) => InputEvent::CommittedText { text },
            ViewInput::Scroll { horizontal, steps } => InputEvent::Scroll {
                axis: if horizontal {
                    ScrollAxis::Horizontal
                } else {
                    ScrollAxis::Vertical
                },
                steps,
            },
            ViewInput::ReleaseAll => return self.controller.pause_control(),
            ViewInput::Heartbeat => InputEvent::Heartbeat,
        };
        let payload = serde_json::to_vec(&event)
            .map_err(|_| "The desktop input could not be encoded".to_owned())?;
        self.controller.try_input(payload)
    }

    fn shutdown(&self) -> OperationFuture<Result<ShutdownOutcome, String>> {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        let owner = self.owner.clone();
        let worker = self.worker.clone();
        let decoded = self.decoded.clone();
        let worker_error = self.worker_error.clone();
        Box::pin(async move {
            // Serialize retries; a failed media join retains the actual owner.
            let mut owner = owner.lock().await;
            let result = match owner.as_mut() {
                Some(owner) => owner.shutdown().await,
                None => Ok(centeral_streaming::backend::ShutdownReport {
                    joined: true,
                    ..Default::default()
                }),
            };
            let mut job = worker.lock().await;
            if let Some(handle) = job.as_mut() {
                if handle.await.is_err()
                    && let Ok(mut error) = worker_error.lock()
                {
                    *error = Some("The desktop decoder worker ended unexpectedly".into());
                }
                *job = None;
            }
            if let Ok(mut decoded) = decoded.lock() {
                *decoded = DecodedView::default();
            }
            let warning = worker_error.lock().ok().and_then(|error| error.clone());
            let mut report = result.map_err(|error| match &warning {
                Some(warning) => format!("{error}; {warning}"),
                None => error,
            })?;
            if report.joined {
                *owner = None;
            }
            report.errors.extend(warning);
            Ok(shutdown_outcome(report))
        })
    }
}

fn release_summary(report: &centeral_streaming::backend::InputReleaseReport) -> String {
    format!(
        "Remote input cleanup: {} keys, {} buttons, {} text events remain. {}",
        report.unreleased_keys,
        report.unreleased_buttons,
        report.unreleased_transient,
        report.errors.join("; ")
    )
}

fn control_state(
    hosting: bool,
    granted: bool,
    permitted: bool,
    ready: bool,
    active: bool,
) -> ControlState {
    if !(if hosting { granted } else { permitted }) {
        ControlState::ViewOnly
    } else if !ready {
        ControlState::AwaitingPermission
    } else if active && permitted {
        ControlState::Active
    } else {
        ControlState::Paused
    }
}

fn shutdown_outcome(mut report: centeral_streaming::backend::ShutdownReport) -> ShutdownOutcome {
    if let Some(release) = report.input_release.as_ref()
        && (!release.errors.is_empty()
            || release.unreleased_keys != 0
            || release.unreleased_buttons != 0
            || release.unreleased_transient != 0)
    {
        report.errors.push(release_summary(release));
    }
    ShutdownOutcome {
        joined: report.joined,
        cleanup_pending: report.cleanup_pending,
        error: (!report.errors.is_empty()).then(|| report.errors.join("; ")),
    }
}

fn decode_frames(
    controller: Arc<centeral_streaming::controller::WorkspaceController>,
    state: Arc<std::sync::Mutex<DecodedView>>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
) {
    use centeral_streaming::portable_codec::{DecodeLimits, PortableDecoder};
    let mut decoder: Option<PortableDecoder> = None;
    let mut session = None;
    let mut sequence = 0_u64;
    let mut frame_count = 0_u32;
    let mut measured_at = std::time::Instant::now();
    let mut last_keyframe_request: Option<std::time::Instant> = None;
    let mut keyframe_pending = false;
    let mut failed_initialization = false;
    let mut recovering = true;
    let mut dimensions = None;
    while !stopping.load(std::sync::atomic::Ordering::Acquire) {
        let current = controller.snapshot();
        let current_session = current
            .session
            .as_ref()
            .filter(|current| !current.hosting)
            .map(|current| (current.id.clone(), current.generation));
        if session != current_session {
            session = current_session;
            decoder = None;
            dimensions = None;
            keyframe_pending = false;
            failed_initialization = false;
            recovering = true;
            last_keyframe_request = None;
            frame_count = 0;
            measured_at = std::time::Instant::now();
            if let Ok(mut state) = state.lock() {
                *state = DecodedView {
                    session: session.clone(),
                    ..Default::default()
                };
            }
        }
        if session.is_none() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if current.session.as_ref().is_some_and(|session| {
            matches!(session.status.as_str(), "stopping" | "ended" | "failed")
        }) {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let current_dimensions = current
            .session
            .as_ref()
            .map(|format| (format.width, format.height));
        if dimensions.is_some() && dimensions != current_dimensions {
            decoder = None;
            failed_initialization = false;
            recovering = true;
            keyframe_pending = true;
            pause_for_video(
                &controller,
                &state,
                "The remote display changed; refreshing video".into(),
            );
        }
        dimensions = current_dimensions;
        if recovering
            && last_keyframe_request.is_some_and(|when| when.elapsed() >= Duration::from_secs(1))
        {
            keyframe_pending = true;
        }
        if keyframe_pending
            && last_keyframe_request.is_none_or(|when| when.elapsed() >= Duration::from_millis(250))
        {
            match controller.request_keyframe() {
                Ok(()) => keyframe_pending = false,
                Err(error) => {
                    if let Ok(mut state) = state.lock() {
                        state.error = Some(error);
                    }
                }
            }
            last_keyframe_request = Some(std::time::Instant::now());
        }
        if failed_initialization {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let Some(frame) = controller.take_frame() else {
            let active_media = current.session.as_ref().is_some_and(|session| {
                matches!(session.status.as_str(), "awaiting_frame" | "live")
            });
            std::thread::sleep(Duration::from_millis(if active_media { 4 } else { 100 }));
            continue;
        };
        if session.as_ref() != Some(&(frame.binding.session_id.clone(), frame.binding.generation)) {
            continue;
        }
        if decoder.is_none() {
            let Some(format) = current.session.as_ref() else {
                continue;
            };
            match PortableDecoder::new(DecodeLimits {
                max_width: format.width,
                max_height: format.height,
                max_access_unit_bytes: 8 * 1024 * 1024,
            }) {
                Ok(value) => decoder = Some(value),
                Err(error) => {
                    failed_initialization = true;
                    pause_for_video(
                        &controller,
                        &state,
                        format!("The video decoder could not start: {error}. Stop and try again."),
                    );
                    continue;
                }
            }
        }
        let Some(decoder) = decoder.as_mut() else {
            continue;
        };
        if frame.reset_decoder && !recovering {
            recovering = true;
            pause_for_video(&controller, &state, "Recovering interrupted video".into());
        }
        let result = decoder.decode(&frame.bytes, frame.pts90k, !frame.reset_decoder);
        let request_keyframe = match result {
            Ok(result) => {
                if let Some(decoded) = result.frame {
                    let Some(next) = sequence.checked_add(1) else {
                        return;
                    };
                    sequence = next;
                    recovering = false;
                    keyframe_pending = false;
                    let pixels = bytes::Bytes::from_owner(decoded.bytes);
                    let frame =
                        match Frame::from_rgba(sequence, decoded.width, decoded.height, pixels) {
                            Ok(frame) => frame,
                            Err(error) => {
                                recovering = true;
                                keyframe_pending = true;
                                pause_for_video(&controller, &state, error);
                                continue;
                            }
                        };
                    frame_count = frame_count.saturating_add(1);
                    if let Ok(mut state) = state.lock() {
                        state.frame = Some(frame);
                        state.error = None;
                        let elapsed = measured_at.elapsed();
                        if elapsed >= Duration::from_secs(1) {
                            state.fps = Some(frame_count as f32 / elapsed.as_secs_f32());
                            frame_count = 0;
                            measured_at = std::time::Instant::now();
                        }
                    }
                }
                result.request_keyframe
            }
            Err(error) => {
                recovering = true;
                pause_for_video(&controller, &state, format!("Recovering video: {error}"));
                decoder.take_keyframe_request()
            }
        };
        keyframe_pending |= request_keyframe;
    }
}

fn pause_for_video(
    controller: &centeral_streaming::controller::WorkspaceController,
    state: &std::sync::Mutex<DecodedView>,
    mut message: String,
) {
    if let Err(error) = controller.pause_control() {
        message.push_str(&format!("; control release: {error}"));
    }
    if let Ok(mut state) = state.lock() {
        state.frame = None;
        state.fps = None;
        state.error = Some(message);
    }
}

fn phase_from_status(status: &str) -> Phase {
    match status {
        "idle" => Phase::Idle,
        "awaiting_approval" => Phase::AwaitingApproval,
        "selecting_source" => Phase::SelectingSource,
        "negotiating" | "connecting_relay" => Phase::Negotiating,
        "awaiting_frame" => Phase::AwaitingFrame,
        "live" => Phase::Live,
        "stopping" => Phase::Stopping,
        "ended" => Phase::Ended,
        "failed" => Phase::Failed,
        _ => Phase::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosting_retry_requires_a_fresh_capture_choice() {
        let first = CaptureSource {
            id: "first-choice".into(),
            label: "Display".into(),
            can_control: true,
        };
        let fresh = CaptureSource {
            id: "fresh-choice".into(),
            ..first.clone()
        };
        let mut state = State {
            selected_source: Some(first.clone()),
            snapshot: Snapshot {
                capture_sources: vec![first.clone()],
                ..Snapshot::default()
            },
            ..State::default()
        };
        assert!(source_ready(&state));
        consume_selected_source(&mut state);
        assert!(state.selected_source.is_none());
        assert!(!source_ready(&state));
        let stale_choice = update(&mut state, Message::SelectSource(first));
        assert!(state.selected_source.is_none());
        state.snapshot.capture_sources = vec![fresh.clone()];
        let new_choice = update(&mut state, Message::SelectSource(fresh));
        assert!(source_ready(&state));
        drop((stale_choice, new_choice));
    }

    #[derive(Debug)]
    struct CleanupBackend {
        pending: std::sync::Mutex<Option<centeral_streaming::backend::InputReleaseReport>>,
        retries: std::sync::atomic::AtomicUsize,
    }

    impl Backend for CleanupBackend {
        fn attach(&self, _: Context) -> OperationFuture<Result<Arc<dyn Controller>, String>> {
            Box::pin(async { Err("No session in this state-machine test".into()) })
        }
        fn cleanup_status(&self) -> Option<centeral_streaming::backend::InputReleaseReport> {
            self.pending.lock().unwrap().clone()
        }
        fn retry_cleanup(&self) -> OperationFuture<ShutdownOutcome> {
            self.retries
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                ShutdownOutcome {
                    joined: true,
                    cleanup_pending: true,
                    error: Some("release is still pending".into()),
                }
            })
        }
    }

    fn pending_cleanup_backend() -> Arc<CleanupBackend> {
        Arc::new(CleanupBackend {
            pending: std::sync::Mutex::new(Some(centeral_streaming::backend::InputReleaseReport {
                unreleased_keys: 1,
                errors: vec!["the original key release failed".into()],
                ..Default::default()
            })),
            retries: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[test]
    fn inert_input_debt_does_not_hold_provider_jobs_open() {
        let backend = pending_cleanup_backend();
        let mut state = State {
            backend: Some(backend.clone()),
            ..State::default()
        };
        refresh_backend_cleanup(&mut state);
        assert!(is_quiescent(&state));
        assert_eq!(input_release_debt(&state).unwrap().unreleased_keys, 1);
        assert!(shutdown_error(&state).unwrap().contains("1 keys"));
        assert_eq!(backend.retries.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn duplicate_cleanup_completion_cannot_retire_a_new_retry() {
        let backend = pending_cleanup_backend();
        let mut state = State {
            backend: Some(backend.clone()),
            ..State::default()
        };
        let first_task = retry_backend_cleanup(&mut state);
        let first_id = state.backend_retry_id.unwrap();
        let failed = ShutdownOutcome {
            joined: true,
            cleanup_pending: true,
            error: Some("original release failed".into()),
        };
        let first_completion = update(
            &mut state,
            Message::BackendCleaned(first_id, failed.clone()),
        );
        assert!(is_quiescent(&state));
        assert!(input_release_debt(&state).is_some());
        let second_task = retry_backend_cleanup(&mut state);
        let second_id = state.backend_retry_id.unwrap();
        assert_ne!(first_id, second_id);
        let stale_completion = update(&mut state, Message::BackendCleaned(first_id, failed));
        assert_eq!(state.backend_retry_id, Some(second_id));
        assert!(!is_quiescent(&state));
        assert!(input_release_debt(&state).is_some());
        *backend.pending.lock().unwrap() = None;
        let second_completion = update(
            &mut state,
            Message::BackendCleaned(
                second_id,
                ShutdownOutcome {
                    joined: true,
                    cleanup_pending: false,
                    error: Some("original release failed".into()),
                },
            ),
        );
        assert!(is_quiescent(&state));
        assert!(input_release_debt(&state).is_none());
        assert!(state.cleanup_warning.is_some());
        drop((
            first_task,
            first_completion,
            second_task,
            stale_completion,
            second_completion,
        ));
    }

    #[test]
    fn historical_or_remote_release_errors_are_not_local_exit_debt() {
        let mut state = exit_test_state(None, false, Some("previous release failure".into()));
        state.snapshot.error = Some("remote release acknowledgement was not received".into());
        assert!(is_quiescent(&state));
        assert!(input_release_debt(&state).is_none());
    }

    #[test]
    fn exit_admits_one_owned_retry_and_keeps_history_after_release_recovers() {
        let backend = pending_cleanup_backend();
        let mut state = State {
            backend: Some(backend.clone()),
            ..State::default()
        };
        let first = prepare_exit(&mut state);
        let second = prepare_exit(&mut state);
        let retry_id = state.backend_retry_id.unwrap();
        assert!(!is_quiescent(&state));
        assert_eq!(backend.retries.load(std::sync::atomic::Ordering::SeqCst), 1);
        *backend.pending.lock().unwrap() = None;
        let completed = update(
            &mut state,
            Message::BackendCleaned(
                retry_id,
                ShutdownOutcome {
                    joined: true,
                    cleanup_pending: false,
                    error: Some("the original key release failed".into()),
                },
            ),
        );
        assert!(is_quiescent(&state));
        assert!(shutdown_error(&state).is_none());
        assert_eq!(
            state.cleanup_warning.as_deref(),
            Some("the original key release failed")
        );
        let repeated = prepare_exit(&mut state);
        assert_eq!(backend.retries.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop((first, second, completed, repeated));
    }

    #[test]
    fn original_host_grant_can_resume_without_enabling_remote_viewer_unilaterally() {
        assert_eq!(
            control_state(true, true, false, true, false),
            ControlState::Paused
        );
        assert_eq!(
            control_state(false, true, false, true, false),
            ControlState::ViewOnly
        );
        assert_eq!(
            control_state(true, false, false, true, false),
            ControlState::ViewOnly
        );
        assert_eq!(
            control_state(true, true, true, true, true),
            ControlState::Active
        );
    }
    #[test]
    fn committed_text_preserves_unicode_and_has_bounded_payload() {
        assert!(valid_ime_text("\u{4f60}\u{597d}\u{1f600}", false));
        assert!(valid_ime_text(&"\u{1f600}".repeat(128), false));
        assert!(!valid_ime_text(&"a".repeat(129), false));
        assert!(!valid_ime_text("line\nnext", false));
        assert!(!valid_ime_text("", false));
        assert!(valid_ime_text("", true));
    }

    #[test]
    fn preedit_selection_uses_utf8_boundaries() {
        let text = "\u{4f60}a";
        assert_eq!(bounded_ime_selection(text, Some(0..3)), Some(0..3));
        assert_eq!(bounded_ime_selection(text, Some(1..3)), None);
        assert_eq!(bounded_ime_selection(text, Some(3..5)), None);
        assert_eq!(
            bounded_ime_selection(text, Some(std::ops::Range { start: 3, end: 0 })),
            None
        );
    }

    #[test]
    fn composition_releases_each_held_key_before_text_and_clears_tracking() {
        let stamp = SessionStamp {
            workspace: 1,
            session: 2,
        };
        let mut focus = ViewportFocus {
            pressed: [29, 30].into(),
            ..ViewportFocus::default()
        };
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        release_viewport_keys(&mut focus, stamp, &mut shell);
        shell.publish(Message::Input(stamp, ViewInput::CommittedText("a".into())));
        assert!(focus.pressed.is_empty());
        assert!(matches!(&messages[..], [
            Message::Input(_, ViewInput::Key { evdev: 29, pressed: false }),
            Message::Input(_, ViewInput::Key { evdev: 30, pressed: false }),
            Message::Input(_, ViewInput::CommittedText(text)),
        ] if text == "a"));
    }

    #[test]
    fn letterboxed_pointer_rejects_the_bars_and_maps_full_content() {
        let viewport = Size::new(400.0, 400.0);
        let frame = Size::new(1920.0, 1080.0);
        assert_eq!(
            normalize_pointer(Point::new(200.0, 50.0), viewport, frame),
            None
        );
        assert_eq!(
            normalize_pointer(Point::new(0.0, 87.5), viewport, frame),
            Some((0, 0))
        );
        assert_eq!(
            normalize_pointer(Point::new(400.0, 312.5), viewport, frame),
            Some((65535, 65535))
        );
        assert_eq!(
            normalize_pointer(Point::new(200.0, 200.0), viewport, frame),
            Some((32768, 32768))
        );
    }
    #[test]
    fn invalid_decoded_image_is_not_admitted() {
        assert!(Frame::from_rgba(1, 2, 2, vec![0; 15]).is_err());
        assert!(Frame::from_rgba(1, 0, 2, vec![]).is_err());
        assert!(Frame::from_rgba(1, u32::MAX, u32::MAX, vec![]).is_err());
        assert!(Frame::from_rgba(1, 8193, 1, vec![0; 8193 * 4]).is_err());
    }
    #[test]
    fn small_smooth_scroll_deltas_accumulate_and_reverse() {
        let mut value = 0.0;
        for _ in 0..7 {
            assert_eq!(accumulate_scroll(&mut value, 0.125), None);
        }
        assert_eq!(accumulate_scroll(&mut value, 0.125), Some(1));
        assert_eq!(accumulate_scroll(&mut value, -0.5), None);
        assert_eq!(accumulate_scroll(&mut value, -0.5), Some(-1));
        assert_eq!(accumulate_scroll(&mut value, f32::NAN), None);
    }
    #[test]
    fn physical_keys_keep_remote_tab_and_escape_available() {
        use iced::keyboard::key::{Code, Physical};
        assert_eq!(evdev_code(Physical::Code(Code::Tab)), Some(15));
        assert_eq!(evdev_code(Physical::Code(Code::Escape)), Some(1));
        assert_eq!(evdev_code(Physical::Code(Code::ControlLeft)), Some(29));
        assert_eq!(evdev_code(Physical::Code(Code::ControlRight)), Some(97));
    }
}
