//! Ordinary SSH management semantics, separate from terminal input/output leases.
use super::*;
use crate::app::semantics::{self, Accessibility, Metadata, Target};
use iced::advanced::widget::Id;
use iced_winit::accessibility::{ControlRole, GroupRole, OpaqueId, TextRole};

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    revision: Option<OpaqueId>,
    account: Option<(String, u64)>,
}
fn scope(state: &State) -> Scope {
    Scope {
        revision: state.controls_revision,
        account: state
            .context
            .as_ref()
            .map(|c| (c.account_id.clone(), c.generation)),
    }
}
pub(crate) fn semantic_revision(state: &State) -> Option<OpaqueId> {
    state.controls_revision
}

#[derive(PartialEq, Eq)]
struct Admission {
    account: Option<(String, u64)>,
    page: Page,
    visible: bool,
    epoch: u64,
    pending: Option<u64>,
    selected: Option<HostKey>,
    last: Option<HostKey>,
    session: Option<u64>,
    terminal: u64,
    closing: Vec<u64>,
    failed: Vec<u64>,
    error: Option<String>,
    cleanup_error: bool,
}
fn admission(s: &State) -> Admission {
    Admission {
        account: s
            .context
            .as_ref()
            .map(|c| (c.account_id.clone(), c.generation)),
        page: s.page,
        visible: s.visible,
        epoch: s.view_epoch,
        pending: s.pending.as_ref().map(|p| p.serial),
        selected: s.selected.clone(),
        last: s.last_host.as_ref().map(HostKey::of),
        session: s.session.as_ref().map(|s| s.serial),
        terminal: s.terminal_serial,
        closing: s.closing.keys().copied().collect(),
        failed: s.failed_cleanup.keys().copied().collect(),
        error: s.error.clone(),
        cleanup_error: remote_cleanup_error(s).is_some(),
    }
}
#[derive(Clone, PartialEq, Eq)]
struct Route {
    key: HostKey,
    tunnel: String,
    protocol: Option<String>,
    active: bool,
}
impl Route {
    fn of(h: &HostRecord) -> Self {
        Self {
            key: HostKey::of(h),
            tunnel: h.tunnel_id.clone(),
            protocol: h.terminal_protocol.clone(),
            active: h.active,
        }
    }
}
// Output/cursor/timer/command editing does not clone the host directory or rotate
// management leases. Directory route comparison occurs only for Loaded messages.
pub(super) fn transition(
    state: &mut State,
    directory: bool,
    change: impl FnOnce(&mut State) -> Task<Message>,
) -> Task<Message> {
    let before = admission(state);
    let routes = directory.then(|| state.hosts.iter().map(Route::of).collect::<Vec<_>>());
    let task = change(state);
    if before != admission(state)
        || routes.is_some_and(|old| old != state.hosts.iter().map(Route::of).collect::<Vec<_>>())
    {
        state.controls_revision = Some(OpaqueId::new());
    }
    task
}

#[derive(Clone, PartialEq, Eq)]
enum Action {
    Page(Page),
    Refresh,
    Select(HostKey),
    Connect(Route),
    Disconnect(u64),
    Back(u64),
    Clear(u64),
    Dismiss,
    Retry(Vec<u64>),
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SemanticTarget {
    scope: Scope,
    action: Action,
}
fn terminal_visible(s: &State) -> bool {
    s.page == Page::Remote && (s.last_host.is_some() || s.session.is_some())
}
impl Action {
    fn from_message(m: &Message) -> Option<Self> {
        Some(match m {
            Message::Page(p) => Self::Page(*p),
            Message::Refresh => Self::Refresh,
            Message::Select(k) => Self::Select(k.clone()),
            Message::Connect(i) => Self::Connect(Route::of(&i.host)),
            Message::Disconnect(s) => Self::Disconnect(*s),
            Message::BackToShells(s) => Self::Back(*s),
            Message::Clear(s) => Self::Clear(*s),
            Message::DismissError => Self::Dismiss,
            Message::RetryCleanup(s) => Self::Retry(s.clone()),
            _ => return None,
        })
    }
    fn resolve(&self, s: &State) -> Option<Message> {
        if !s.visible {
            return None;
        }
        if let Self::Page(p) = self {
            return (s.page != *p).then_some(Message::Page(*p));
        }
        if s.page != Page::Remote {
            return None;
        }
        Some(match self {
            Self::Refresh if !terminal_visible(s) && s.context.is_some() && s.pending.is_none() => {
                Message::Refresh
            }
            Self::Select(k)
                if !terminal_visible(s)
                    && s.session.is_none()
                    && s.hosts.iter().filter(|h| HostKey::of(h) == *k).count() == 1 =>
            {
                Message::Select(k.clone())
            }
            Self::Connect(route)
                if can_connect(s)
                    && s.hosts
                        .iter()
                        .filter(|h| HostKey::of(h) == route.key)
                        .count()
                        == 1
                    && selected_host(s).is_some_and(|h| Route::of(h) == *route) =>
            {
                Message::Connect(ConnectIntent {
                    context: s.context.clone()?,
                    host: selected_host(s)?.clone(),
                })
            }
            Self::Disconnect(serial)
                if terminal_visible(s) && *serial == s.terminal_serial && s.session.is_some() =>
            {
                Message::Disconnect(*serial)
            }
            Self::Back(serial)
                if terminal_visible(s)
                    && *serial == s.terminal_serial
                    && s.session.is_none()
                    && s.pending.is_none() =>
            {
                Message::BackToShells(*serial)
            }
            Self::Clear(serial) if terminal_visible(s) && *serial == s.terminal_serial => {
                Message::Clear(*serial)
            }
            Self::Dismiss if s.error.is_some() => Message::DismissError,
            Self::Retry(serials)
                if remote_cleanup_error(s).is_some()
                    && s.closing.is_empty()
                    && serials.iter().copied().eq(s.failed_cleanup.keys().copied()) =>
            {
                Message::RetryCleanup(serials.clone())
            }
            _ => return None,
        })
    }
}
impl SemanticTarget {
    pub(crate) fn resolve(self, state: &State) -> Option<Message> {
        (self.scope == scope(state)).then_some(())?;
        self.action.resolve(state)
    }
}
pub(super) fn target(s: &State, message: &Message) -> Option<SemanticTarget> {
    if let Message::Connect(intent) = message
        && s.context.as_ref() != Some(&intent.context)
    {
        return None;
    }
    let action = Action::from_message(message)?;
    action.resolve(s)?;
    Some(SemanticTarget {
        scope: scope(s),
        action,
    })
}
pub(super) fn annotated<'a>(
    s: &State,
    owner: Option<&Accessibility>,
    id: &str,
    label: String,
    action: Option<&Message>,
    (role, selected): (ControlRole, Option<bool>),
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let content = content.into();
    let Some(owner) = owner else {
        return content;
    };
    semantics::control(
        owner,
        Id::from(scoped_id(s, id)),
        label,
        Metadata {
            role,
            selected,
            toggled: None,
            expanded: None,
        },
        action.and_then(|m| target(s, m)).map(Target::SshControls),
        content,
    )
}
pub(super) fn readable<'a>(
    s: &State,
    id: &str,
    role: TextRole,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(scoped_id(s, id), role, value, announce, content)
}
pub(super) fn group<'a>(
    s: &State,
    id: &str,
    role: GroupRole,
    label: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::group(scoped_id(s, id), role, label, content)
}

#[cfg(test)]
#[path = "ssh_controls_tests.rs"]
mod tests;
