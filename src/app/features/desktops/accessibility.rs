//! Explicit local Desktops controls. No decoded-frame inspection or remote input proxy.
#![forbid(unsafe_code)]
use super::*;
use crate::app::semantics::{self, Accessibility, Metadata};
use iced_winit::accessibility::ControlRole;

type IncomingScope = (
    String,
    String,
    String,
    bool,
    bool,
    bool,
    bool,
    bool,
    RouteChoice,
);

/// Deliberately excludes endpoint credentials, decoded frames, counters and metrics.
/// Main app admission compares this before/after every reducer to reject ABA even
/// when the removed and recreated widget has not yet reached a rendered frame.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    account: Option<(String, u64)>,
    workspace: Option<u64>,
    session: u64,
    phase: Phase,
    control: ControlState,
    visible: bool,
    focused: bool,
    sharing: bool,
    local_control: bool,
    control_activation: u64,
    control_requested: bool,
    pause_pending: bool,
    stop_pending: bool,
    exit_requested: bool,
    backend: bool,
    pending: (bool, bool, bool),
    release: (bool, bool, bool),
    errors: (bool, bool),
    capabilities: (bool, bool, bool, bool, bool),
    peers: Vec<(String, String, bool, bool, bool)>,
    sources: Vec<(String, bool)>,
    incoming: Vec<IncomingScope>,
    selected_peer: Option<(String, String, bool, bool, bool)>,
    selected_source: Option<(String, bool)>,
    consumed_sources: BTreeSet<String>,
    route: RouteChoice,
}
fn peer_scope(peer: &Peer) -> (String, String, bool, bool, bool) {
    (
        peer.id.clone(),
        peer.account_id.clone(),
        peer.online,
        peer.can_host,
        peer.can_control,
    )
}
pub(crate) fn context(state: &State) -> Scope {
    let s = &state.snapshot;
    let mut peers: Vec<_> = s.peers.iter().map(peer_scope).collect();
    peers.sort_by(|a, b| a.0.cmp(&b.0));
    let mut sources: Vec<_> = s
        .capture_sources
        .iter()
        .map(|v| (v.id.clone(), v.can_control))
        .collect();
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    let mut incoming: Vec<_> = s
        .incoming
        .iter()
        .map(|v| {
            (
                v.id.clone(),
                v.peer.id.clone(),
                v.peer.account_id.clone(),
                v.peer.online,
                v.peer.can_host,
                v.peer.can_control,
                v.wants_control,
                v.offering,
                v.route,
            )
        })
        .collect();
    incoming.sort_by(|a, b| a.0.cmp(&b.0));
    Scope {
        account: state
            .context
            .as_ref()
            .map(|v| (v.account_id.clone(), v.generation)),
        workspace: workspace_id(state),
        session: s.session_generation,
        phase: s.phase,
        control: s.control,
        visible: state.visible,
        focused: state.focused,
        sharing: s.sharing,
        local_control: state.local_control,
        control_activation: state.control_activation,
        control_requested: state.control_requested,
        pause_pending: state.pause_pending,
        stop_pending: state.stop_pending,
        exit_requested: state.exit_cleanup_requested,
        backend: state.backend.is_some(),
        pending: (
            !state.commands.is_empty(),
            !state.retiring.is_empty(),
            !state.attaching.is_empty(),
        ),
        release: (
            state.backend_cleanup.is_some(),
            state.backend_retry_running,
            state.backend_unjoined,
        ),
        errors: (state.error.is_some(), state.cleanup_error.is_some()),
        capabilities: (
            s.capabilities.can_view,
            s.capabilities.can_share,
            s.capabilities.can_control,
            s.capabilities.can_share_control,
            s.capabilities.uses_system_picker,
        ),
        peers,
        sources,
        incoming,
        selected_peer: state.selected_peer.as_ref().map(peer_scope),
        selected_source: state
            .selected_source
            .as_ref()
            .map(|v| (v.id.clone(), v.can_control)),
        consumed_sources: state.consumed_sources.clone(),
        route: state.selected_route,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Peer(String),
    Source(String),
    Route(RouteChoice),
    RefreshSources,
    RefreshHosts,
    ControlRequested(bool),
    RetryAttach,
    View,
    Share,
    Accept(String, bool),
    Decline(String),
    RetryCleanup,
    Pause(SessionStamp),
    Resume(SessionStamp),
    Stop(SessionStamp),
}
#[derive(Clone)]
pub(crate) struct Request {
    scope: Arc<Scope>,
    target: Target,
    slot: String,
    compact: bool,
}
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DesktopSemanticRequest(..)")
    }
}

/// One projection per workspace construction, shared by that frame's explicit controls.
pub(super) struct Ui<'a> {
    owner: &'a Accessibility,
    scope: Arc<Scope>,
    compact: bool,
}
impl<'a> Ui<'a> {
    pub(super) fn new(owner: &'a Accessibility, state: &State, compact: bool) -> Self {
        Self {
            owner,
            scope: Arc::new(context(state)),
            compact,
        }
    }
    pub(super) fn wrap<'b>(
        &self,
        id: &str,
        label: String,
        metadata: Metadata,
        message: Option<&Message>,
        content: impl Into<Element<'b, Message>>,
    ) -> Element<'b, Message> {
        let target = message.and_then(target).map(|target| {
            semantics::Target::Desktops(Request {
                scope: self.scope.clone(),
                target,
                slot: id.to_owned(),
                compact: self.compact,
            })
        });
        semantics::control(
            self.owner,
            format!("centeral-desktops-{id}").into(),
            label,
            metadata,
            target,
            content,
        )
    }
}
fn target(message: &Message) -> Option<Target> {
    Some(match message {
        Message::SelectPeer(p) => Target::Peer(p.id.clone()),
        Message::SelectSource(s) => Target::Source(s.id.clone()),
        Message::SelectRoute(_, r) => Target::Route(*r),
        Message::RefreshSources => Target::RefreshSources,
        Message::RefreshHosts => Target::RefreshHosts,
        Message::SetControlRequested(_, v) => Target::ControlRequested(*v),
        Message::RetryAttach => Target::RetryAttach,
        Message::RequestView(_) => Target::View,
        Message::Share(_) => Target::Share,
        Message::Accept(_, id, control) => Target::Accept(id.clone(), *control),
        Message::Decline(_, id) => Target::Decline(id.clone()),
        Message::RetryCleanup => Target::RetryCleanup,
        Message::PauseControl(s) => Target::Pause(*s),
        Message::ResumeControl(s) => Target::Resume(*s),
        Message::Stop(s) => Target::Stop(*s),
        _ => return None,
    })
}
pub(super) fn button() -> Metadata {
    Metadata {
        role: ControlRole::Button,
        selected: None,
        toggled: None,
        expanded: None,
    }
}
pub(super) fn choice(selected: bool) -> Metadata {
    Metadata {
        role: ControlRole::RadioButton,
        selected: None,
        toggled: Some(selected),
        expanded: None,
    }
}
pub(super) fn checkbox(checked: bool) -> Metadata {
    Metadata {
        role: ControlRole::CheckBox,
        selected: None,
        toggled: Some(checked),
        expanded: None,
    }
}
fn can_start(state: &State) -> bool {
    !state.snapshot.phase.active()
        && state.commands.is_empty()
        && state.retiring.is_empty()
        && state.attaching.is_empty()
}
fn can_share(state: &State) -> bool {
    can_start(state)
        && state.backend_cleanup.is_none()
        && !state.backend_retry_running
        && !state.backend_unjoined
}
fn unique<T>(values: &[T], predicate: impl Fn(&T) -> bool) -> Option<&T> {
    let mut found = values.iter().filter(|v| predicate(v));
    let value = found.next()?;
    found.next().is_none().then_some(value)
}

/// Exact ordinary view gates are deliberately checked again after the opaque
/// app/window permit. A main-app resize must invalidate its epoch before render:
/// responsive width is not retained in the feature State.
pub(crate) fn resolve(state: &State, request: Request) -> Option<Message> {
    if !state.visible || state.exit_cleanup_requested || *request.scope != context(state) {
        return None;
    }
    let s = &state.snapshot;
    let workspace = workspace_id(state).unwrap_or(0);
    let setup = !(request.compact && s.phase.active());
    let source_controls = s.capabilities.can_share && !s.capabilities.uses_system_picker;
    let peer_ready = state.selected_peer.as_ref().is_some_and(|p| p.online);
    let stamp = session_stamp(state);
    Some(match request.target {
        Target::Peer(id) if setup && can_start(state) => {
            Message::SelectPeer(unique(&s.peers, |v| v.id == id)?.clone())
        }
        Target::Source(id)
            if setup
                && source_controls
                && can_start(state)
                && !state.consumed_sources.contains(&id) =>
        {
            Message::SelectSource(unique(&s.capture_sources, |v| v.id == id)?.clone())
        }
        Target::Route(route) if setup && can_start(state) => Message::SelectRoute(workspace, route),
        Target::RefreshSources if setup && source_controls && can_start(state) => {
            Message::RefreshSources
        }
        Target::RefreshHosts if setup && state.controller.is_some() && can_start(state) => {
            Message::RefreshHosts
        }
        Target::ControlRequested(value)
            if setup
                && can_start(state)
                && s.capabilities.can_control
                && value == !state.control_requested =>
        {
            Message::SetControlRequested(workspace, value)
        }
        Target::RetryAttach
            if setup
                && state.context.is_some()
                && state.backend.is_some()
                && state.attaching.is_empty()
                && state.controller.is_none()
                && state.retiring.is_empty()
                && state.error.is_some() =>
        {
            Message::RetryAttach
        }
        Target::View
            if setup
                && can_start(state)
                && peer_ready
                && s.capabilities.can_view
                && state.selected_peer.as_ref().is_some_and(|p| p.can_host) =>
        {
            Message::RequestView(workspace)
        }
        Target::Share
            if setup
                && can_share(state)
                && peer_ready
                && s.capabilities.can_share
                && source_ready(state) =>
        {
            Message::Share(workspace)
        }
        Target::Accept(id, with_control) if setup && can_start(state) => {
            let incoming = unique(&s.incoming, |v| v.id == id)?;
            if !(incoming.offering
                || (can_share(state) && s.capabilities.can_share && source_ready(state)))
            {
                return None;
            }
            if with_control
                && !(incoming.wants_control
                    && if incoming.offering {
                        incoming.peer.can_control
                    } else {
                        share_control_available(state)
                    })
            {
                return None;
            }
            Message::Accept(workspace, id, with_control)
        }
        Target::Decline(id) if setup && state.commands.is_empty() => {
            unique(&s.incoming, |v| v.id == id)?;
            Message::Decline(workspace, id)
        }
        Target::RetryCleanup
            if (request.slot == "retry-cleanup" && setup && state.cleanup_error.is_some())
                || (request.slot == "retry-control-release"
                    && setup
                    && (state.backend_cleanup.is_some()
                        || state.backend_unjoined
                        || state.backend_retry_running)
                    && !state.backend_retry_running)
                || (request.slot == "retry-control-release-footer"
                    && request.compact
                    && s.phase.active()
                    && (state.backend_cleanup.is_some()
                        || state.backend_unjoined
                        || state.backend_retry_running)
                    && !state.backend_retry_running) =>
        {
            Message::RetryCleanup
        }
        Target::Pause(value)
            if stamp == Some(value)
                && s.control == ControlState::Active
                && (s.sharing || state.local_control) =>
        {
            Message::PauseControl(value)
        }
        Target::Resume(value)
            if stamp == Some(value)
                && !(s.control == ControlState::Active && (s.sharing || state.local_control))
                && s.phase == Phase::Live
                && state.visible
                && state.focused
                && matches!(
                    s.control,
                    ControlState::Available | ControlState::Paused | ControlState::Active
                ) =>
        {
            Message::ResumeControl(value)
        }
        Target::Stop(value)
            if stamp == Some(value)
                && (s.phase.active() || !state.commands.is_empty())
                && s.phase != Phase::Stopping
                && !state.stop_pending =>
        {
            Message::Stop(value)
        }
        _ => return None,
    })
}

#[cfg(test)]
#[path = "accessibility_tests.rs"]
mod tests;
