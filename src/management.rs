//! Typed ordinary management actions. No queued credentials or generic messages.
#![forbid(unsafe_code)]
use super::{
    ConnectionStatus, DestructiveAction, GroupRole, Message, Modal, Screen, SocialSelection, State,
    Tab,
};
use super::{keyboard, semantics};
use iced::{Element, advanced::widget::Id};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    RemoveApp(String),
    DeleteGroup(String),
    RemovePerson(String),
    CancelOutgoing(String),
    CloseTunnel(String, String),
    RevokeDevice(String),
    Role(String, String, GroupRole),
    Member(String, String, bool),
    Resource(String, String, String, bool),
    TunnelAccount(String, String, String, bool),
    TunnelGroup(String, String, String, bool),
    Pairing(String, bool),
    Connection(String, bool),
    CopyAccount,
    ClearDeviceSearch,
    CopyCode,
    CopyInvite,
    RetryCleanup,
    KeepOpenRemoval,
    RetryRemovalClose,
    #[cfg(feature = "legacy-client-regressions")]
    RetryRelease,
    #[cfg(feature = "legacy-client-regressions")]
    QuitRelease,
    ScrollStatus(bool),
    RetryRuntime,
    RetryFeatures,
    DismissFeatureReport,
}
impl Target {
    pub(super) fn from_message(message: &Message) -> Option<Self> {
        use centeral_sdk::protocol::Target as Grant;
        Some(match message {
            Message::RequestDestructive(action) => match action {
                DestructiveAction::DeleteApp(id) => Self::RemoveApp(id.clone()),
                DestructiveAction::DeleteGroup(id) => Self::DeleteGroup(id.clone()),
                DestructiveAction::DisconnectAccount(id) => Self::RemovePerson(id.clone()),
                DestructiveAction::CancelOutgoing(value) => {
                    Self::CancelOutgoing(value.request.id.clone())
                }
                DestructiveAction::CloseTunnel(app, id) => {
                    Self::CloseTunnel(app.clone(), id.clone())
                }
                DestructiveAction::RevokeDevice(id) => Self::RevokeDevice(id.clone()),
            },
            Message::SetGroupRole(group, member, role) => {
                Self::Role(group.clone(), member.clone(), *role)
            }
            Message::SetGroupMember(group, member, add) => {
                Self::Member(group.clone(), member.clone(), *add)
            }
            Message::SetResourceShare(app, resource, group, grant) => {
                Self::Resource(app.clone(), resource.clone(), group.clone(), *grant)
            }
            Message::SetTunnelAccess(app, tunnel, Grant::Account { public_key }, grant) => {
                Self::TunnelAccount(app.clone(), tunnel.clone(), public_key.clone(), *grant)
            }
            Message::SetTunnelAccess(app, tunnel, Grant::Group { group_id }, grant) => {
                Self::TunnelGroup(app.clone(), tunnel.clone(), group_id.clone(), *grant)
            }
            Message::RespondDevicePairing(id, approve) => Self::Pairing(id.clone(), *approve),
            Message::RespondConnection(id, accept) => Self::Connection(id.clone(), *accept),
            Message::RetryFeatureShutdown => Self::RetryCleanup,
            Message::KeepOpenForRemoval { .. } => Self::KeepOpenRemoval,
            Message::RetryRemovalClose { .. } => Self::RetryRemovalClose,
            Message::RetryRuntime => Self::RetryRuntime,
            Message::ClearDeviceSearch => Self::ClearDeviceSearch,
            Message::RetryFeatures => Self::RetryFeatures,
            Message::ClearFeatureShutdownReport => Self::DismissFeatureReport,
            #[cfg(feature = "legacy-client-regressions")]
            Message::RetryExitRelease { .. } => Self::RetryRelease,
            #[cfg(feature = "legacy-client-regressions")]
            Message::QuitWithoutInputRelease { .. } => Self::QuitRelease,
            Message::ScrollDashboardStatus(backwards) => Self::ScrollStatus(*backwards),
            // Copy targets are selected by their exact view slot, never by retaining payloads.
            _ => return None,
        })
    }
    pub(super) fn resolve(self, state: &State) -> Option<Message> {
        if !available(state).contains(&self) {
            return None;
        }
        use centeral_sdk::protocol::Target as Grant;
        Some(match self {
            Self::RemoveApp(id) => Message::RequestDestructive(DestructiveAction::DeleteApp(id)),
            Self::DeleteGroup(id) => {
                Message::RequestDestructive(DestructiveAction::DeleteGroup(id))
            }
            Self::RemovePerson(id) => {
                Message::RequestDestructive(DestructiveAction::DisconnectAccount(id))
            }
            Self::CancelOutgoing(id) => {
                let request = state
                    .snapshot
                    .connection_requests
                    .iter()
                    .find(|row| row.id == id)?;
                Message::RequestDestructive(DestructiveAction::CancelOutgoing(
                    super::outgoing_cancellation(state, request)?,
                ))
            }
            Self::CloseTunnel(app, id) => {
                Message::RequestDestructive(DestructiveAction::CloseTunnel(app, id))
            }
            Self::RevokeDevice(id) => {
                Message::RequestDestructive(DestructiveAction::RevokeDevice(id))
            }
            Self::Role(group, member, role) => Message::SetGroupRole(group, member, role),
            Self::Member(group, member, add) => Message::SetGroupMember(group, member, add),
            Self::Resource(app, resource, group, grant) => {
                Message::SetResourceShare(app, resource, group, grant)
            }
            Self::TunnelAccount(app, tunnel, public_key, grant) => {
                Message::SetTunnelAccess(app, tunnel, Grant::Account { public_key }, grant)
            }
            Self::TunnelGroup(app, tunnel, group_id, grant) => {
                Message::SetTunnelAccess(app, tunnel, Grant::Group { group_id }, grant)
            }
            Self::Pairing(id, approve) => Message::RespondDevicePairing(id, approve),
            Self::Connection(id, accept) => Message::RespondConnection(id, accept),
            Self::CopyAccount => Message::CopyText(state.public_key.clone()),
            Self::ClearDeviceSearch => Message::ClearDeviceSearch,
            Self::CopyCode => {
                Message::CopyPairingCapability(state.current_invite.as_ref()?.code.clone())
            }
            Self::CopyInvite => {
                Message::CopyPairingCapability(state.current_invite.as_ref()?.payload.clone())
            }
            Self::RetryCleanup => Message::RetryFeatureShutdown,
            Self::KeepOpenRemoval => {
                let (window, epoch) = super::removal_close_decision(state)?;
                Message::KeepOpenForRemoval { window, epoch }
            }
            Self::RetryRemovalClose => {
                let (window, epoch) = super::removal_close_decision(state)?;
                Message::RetryRemovalClose { window, epoch }
            }
            Self::RetryRuntime => Message::RetryRuntime,
            Self::RetryFeatures => Message::RetryFeatures,
            Self::DismissFeatureReport => Message::ClearFeatureShutdownReport,
            #[cfg(feature = "legacy-client-regressions")]
            Self::RetryRelease => {
                let (window, epoch) = super::exit_release_decision(state)?;
                Message::RetryExitRelease { window, epoch }
            }
            #[cfg(feature = "legacy-client-regressions")]
            Self::QuitRelease => {
                let (window, epoch) = super::exit_release_decision(state)?;
                Message::QuitWithoutInputRelease { window, epoch }
            }
            Self::ScrollStatus(backwards) => Message::ScrollDashboardStatus(backwards),
        })
    }
}

/// Enumerate the existing visible enabled controls, not every provider operation.
/// Both current dispatch and before/after reducer invalidation use this projection.
fn available(state: &State) -> Vec<Target> {
    use Target::*;
    let mut actions = Vec::new();
    if super::removal_close_pending(state) {
        actions.push(KeepOpenRemoval);
        if super::removal_close_can_retry(state) {
            actions.push(RetryRemovalClose);
        }
        return actions;
    }
    #[cfg(feature = "legacy-client-regressions")]
    if super::exit_release_pending(state) {
        if super::exit_release_decision(state).is_some() {
            actions.extend([RetryRelease, QuitRelease]);
        }
        return actions;
    }
    if super::feature_cleanup_pending(state) {
        let can_retry = (!super::features::transfers::is_quiescent(&state.transfers)
            && super::features::transfers::shutdown_error(&state.transfers).is_some())
            || (!super::features::network_vpn::is_quiescent(&state.network_vpn)
                && super::features::network_vpn::shutdown_error(&state.network_vpn).is_some())
            || (!super::features::tunnels::is_quiescent(&state.tunnels)
                && super::features::tunnels::shutdown_error(&state.tunnels).is_some())
            || super::managed_app::removal_needs_retry(state);
        #[cfg(feature = "legacy-client-regressions")]
        let can_retry = can_retry
            || (!super::features::ssh::is_quiescent(&state.ssh)
                && super::features::ssh::shutdown_error(&state.ssh).is_some())
            || (!super::features::desktops::is_quiescent(&state.desktops)
                && super::features::desktops::shutdown_error(&state.desktops).is_some());
        if can_retry {
            actions.push(RetryCleanup);
        }
        return actions;
    }
    if state.closing_window.is_some() || state.logging_out {
        return actions;
    }
    if super::device_inspection::blocks_background(state) {
        if state.modal == Some(Modal::AddDevice)
            && state
                .current_invite
                .as_ref()
                .is_some_and(|invite| invite.usable(super::peer_network_ready(state)))
        {
            actions.extend([CopyCode, CopyInvite]);
        }
        return actions;
    }
    if !matches!(state.screen, Screen::Dashboard) || state.navigation_open {
        return actions;
    }
    if super::exposed_dashboard_feedback(state).is_some() {
        for backwards in [true, false] {
            if state.dashboard_status_scroll.can_scroll(backwards) {
                actions.push(ScrollStatus(backwards));
            }
        }
    }
    if super::managed_app::removal_needs_retry(state) || state.feature_error.is_some() {
        actions.push(RetryFeatures);
    } else if state.feature_shutdown_report.is_some() {
        actions.push(DismissFeatureReport);
    }
    if (state.swarm.is_none() || state.service_runtime.is_none())
        && !state.swarm_starting
        && !state.service_starting
        && state.runtime_stops.is_empty()
    {
        actions.push(RetryRuntime);
    }
    if state.tab == Tab::Account {
        actions.push(CopyAccount);
    }
    if super::device_search_clear_available(state) {
        actions.push(ClearDeviceSearch);
    }
    if state.pending_operation.is_some() || !super::snapshot_contents_available(state) {
        return actions;
    }
    // Device removal is exposed only by its exact, current Details dialog.
    match state.tab {
        Tab::Apps => {
            if let Some(app) = state
                .selected_app
                .as_ref()
                .and_then(|id| unique(state.snapshot.apps.iter().filter(|row| row.id == *id)))
            {
                // The selected detail remains displayed even when the list search hides its row.
                actions.push(RemoveApp(app.id.clone()));
                for resource in state
                    .snapshot
                    .resources
                    .iter()
                    .filter(|row| row.key.app_id == app.id)
                {
                    for group in &state.snapshot.groups {
                        actions.push(Resource(
                            app.id.clone(),
                            resource.key.resource_id.clone(),
                            group.id.clone(),
                            !group.resources.contains(&resource.key),
                        ));
                    }
                }
            }
        }
        Tab::People => {
            for request in state
                .snapshot
                .connection_requests
                .iter()
                .filter(|row| !row.incoming)
            {
                if super::outgoing_cancellation(state, request).is_some() {
                    actions.push(CancelOutgoing(request.id.clone()));
                }
            }
            match state.selected_social.as_ref() {
                Some(SocialSelection::Group(id)) => {
                    if let Some(group) =
                        unique(state.snapshot.groups.iter().filter(|row| row.id == *id))
                        && super::group_account_is_admin(group, &state.snapshot.local_public_key)
                    {
                        actions.push(DeleteGroup(group.id.clone()));
                        for member in group.members.iter().filter(|row| {
                            !super::group_member_is_local(row, &state.snapshot.local_public_key)
                        }) {
                            actions.push(Member(
                                group.id.clone(),
                                member.public_key.clone(),
                                false,
                            ));
                            for role in [GroupRole::Admin, GroupRole::Member, GroupRole::Spectator]
                            {
                                actions.push(Role(
                                    group.id.clone(),
                                    member.public_key.clone(),
                                    role,
                                ));
                            }
                        }
                        for person in super::group_add_candidates(state, group) {
                            actions.push(Member(group.id.clone(), person.public_key.clone(), true));
                        }
                    }
                }
                Some(SocialSelection::Person(id))
                    if unique(state.snapshot.people.iter().filter(|row| {
                        row.public_key == *id
                            && !super::person_has_outgoing_card(&state.snapshot, row)
                    }))
                    .is_some() =>
                {
                    actions.push(RemovePerson(id.clone()));
                }
                _ => {}
            }
        }
        Tab::AppTunnels => {
            if let Some((app, id)) = &state.selected_tunnel
                && let Some(tunnel) = unique(
                    state
                        .snapshot
                        .tunnels
                        .iter()
                        .filter(|row| row.owner_app == *app && row.id == *id),
                )
            {
                actions.push(CloseTunnel(app.clone(), id.clone()));
                for person in state
                    .snapshot
                    .people
                    .iter()
                    .filter(|row| row.status == ConnectionStatus::Connected)
                {
                    let grant = centeral_sdk::protocol::Target::Account {
                        public_key: person.public_key.clone(),
                    };
                    actions.push(TunnelAccount(
                        app.clone(),
                        id.clone(),
                        person.public_key.clone(),
                        !tunnel.allowed.contains(&grant),
                    ));
                }
                for group in &state.snapshot.groups {
                    let grant = centeral_sdk::protocol::Target::Group {
                        group_id: group.id.clone(),
                    };
                    actions.push(TunnelGroup(
                        app.clone(),
                        id.clone(),
                        group.id.clone(),
                        !tunnel.allowed.contains(&grant),
                    ));
                }
            }
        }
        Tab::Account if super::request_responses_ready(state) => {
            let query = state.account_search.trim().to_lowercase();
            for request in state.snapshot.device_pairing_requests.iter().filter(|row| {
                query.is_empty()
                    || row.id.to_lowercase().contains(&query)
                    || row.device_name.to_lowercase().contains(&query)
                    || row.platform.to_lowercase().contains(&query)
            }) {
                actions.extend([
                    Pairing(request.id.clone(), false),
                    Pairing(request.id.clone(), true),
                ]);
            }
            for request in state.snapshot.connection_requests.iter().filter(|row| {
                row.incoming
                    && (query.is_empty()
                        || row.public_key.to_lowercase().contains(&query)
                        || row
                            .message
                            .as_deref()
                            .is_some_and(|message| message.to_lowercase().contains(&query)))
            }) {
                actions.extend([
                    Connection(request.id.clone(), false),
                    Connection(request.id.clone(), true),
                ]);
            }
        }
        _ => {}
    }
    // Ambiguous duplicated provider identities cannot name an actionable occurrence.
    let mut counts = std::collections::BTreeMap::new();
    for target in &actions {
        *counts.entry(format!("{target:?}")).or_insert(0usize) += 1;
    }
    actions.retain(|target| counts.get(&format!("{target:?}")) == Some(&1));
    actions
}
fn unique<T>(mut rows: impl Iterator<Item = T>) -> Option<T> {
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

type GroupLifetime = (
    String,
    u64,
    Vec<(String, GroupRole)>,
    Vec<centeral_sdk::protocol::ResourceKey>,
);
type DashboardFeedback = (Option<(String, bool)>, Option<String>, bool);

#[derive(PartialEq, Eq)]
pub(super) struct Context {
    actions: Vec<Target>,
    group_lifetimes: Vec<GroupLifetime>,
    devices: Vec<(String, u64, bool, bool)>,
    tunnels: Vec<centeral_sdk::protocol::TunnelRecord>,
    requests: Vec<centeral_sdk::protocol::ConnectionRequestRecord>,
    pairings: Vec<centeral_sdk::protocol::DevicePairingRequestRecord>,
    resources: Vec<(String, String, String)>,
    #[cfg(feature = "legacy-client-regressions")]
    release_decision: Option<(iced::window::Id, u64)>,
    feature_feedback: (Option<String>, Option<String>),
    dashboard_feedback: Option<DashboardFeedback>,
    cleanup_errors: Vec<String>,
    #[cfg(feature = "legacy-client-regressions")]
    release_feedback: Option<String>,
}
pub(super) fn context(state: &State) -> Context {
    Context {
        actions: available(state),
        group_lifetimes: state
            .snapshot
            .groups
            .iter()
            .map(|row| {
                (
                    row.id.clone(),
                    row.created_at,
                    row.members
                        .iter()
                        .map(|member| (member.public_key.clone(), member.role))
                        .collect(),
                    row.resources.clone(),
                )
            })
            .collect(),
        devices: state
            .snapshot
            .devices
            .iter()
            .map(|row| (row.id.clone(), row.added_at, row.current, row.revoked))
            .collect(),
        tunnels: state.snapshot.tunnels.clone(),
        requests: state.snapshot.connection_requests.clone(),
        pairings: state.snapshot.device_pairing_requests.clone(),
        resources: state
            .snapshot
            .resources
            .iter()
            .map(|row| {
                (
                    row.key.app_id.clone(),
                    row.key.resource_id.clone(),
                    row.public_key.clone(),
                )
            })
            .collect(),
        #[cfg(feature = "legacy-client-regressions")]
        release_decision: super::exit_release_decision(state),
        feature_feedback: (
            state.feature_error.clone(),
            state.feature_shutdown_report.clone(),
        ),
        dashboard_feedback: super::exposed_dashboard_feedback(state)
            .map(|value| (value.status, value.snapshot_error, value.loading_only)),
        cleanup_errors: super::feature_cleanup_errors(state),
        #[cfg(feature = "legacy-client-regressions")]
        release_feedback: super::features::desktops::input_release_debt(&state.desktops).map(
            |report| {
                format!(
                    "{}:{}:{}:{}",
                    report.unreleased_keys,
                    report.unreleased_buttons,
                    report.unreleased_transient,
                    report.errors.join("; ")
                )
            },
        ),
    }
}
// A newly returned invite is a new opaque lifetime, even if expiry/public UI are
// unchanged. No capability/code bytes or digest enter Context or a queued Target.
pub(super) fn replaces_invite(message: &Message) -> bool {
    matches!(message, Message::DeviceInviteCreated(_))
}

pub(super) fn control<'a>(
    state: &State,
    id: impl Into<Id>,
    label: String,
    metadata: semantics::Metadata,
    action: Option<Message>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let id = id.into();
    let target = action.as_ref().and_then(|message| {
        Target::from_message(message)
            .map(semantics::Target::Management)
            .or_else(|| semantics::Target::from_message(message))
    });
    let inner = keyboard::keyboard_control(id.clone(), action, content);
    semantics::control(&state.accessibility, id, label, metadata, target, inner)
}
pub(super) fn copy_control<'a>(
    state: &State,
    id: impl Into<Id>,
    label: String,
    target: Target,
    action: Option<Message>,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let id = id.into();
    let target = action
        .as_ref()
        .map(|_| semantics::Target::Management(target));
    let inner = keyboard::keyboard_control(id.clone(), action, content);
    semantics::control(
        &state.accessibility,
        id,
        label,
        semantics::Metadata::button(),
        target,
        inner,
    )
}
pub(super) fn temporary_control<'a>(
    state: &State,
    id: impl Into<Id>,
    label: String,
    action: Option<Message>,
    temporary: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let id = id.into();
    let target = action
        .as_ref()
        .and_then(Target::from_message)
        .map(semantics::Target::Management);
    let inner =
        keyboard::keyboard_control_with_temporary_disable(id.clone(), action, temporary, content);
    semantics::control(
        &state.accessibility,
        id,
        label,
        semantics::Metadata::button(),
        target,
        inner,
    )
}
pub(super) fn guidance<'a>(
    id: &'static str,
    label: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    super::semantics_groups::text(
        id,
        iced_winit::accessibility::TextRole::Paragraph,
        label,
        false,
        content,
    )
}
