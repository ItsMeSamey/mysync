//! Explicit Tunnels accessibility targets. No queued form values or engine handles.
use super::*;
use crate::app::semantics::Metadata;
use iced_winit::accessibility::ControlRole;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SemanticAction {
    Refresh,
    Retry,
    DismissError,
    NewService,
    CancelDraft,
    Publish,
    Protocol(TunnelTransport),
    Access(Option<String>),
    BeginRemove(String),
    CancelRemove(String),
    ConfirmRemove(String),
    Open {
        account: String,
        device: String,
        service: String,
        tunnel: String,
        transport: TunnelTransport,
    },
    ViewSharedServices(RemoteTunnel),
    ToggleRemoteDetails(RemoteTunnel),
    CopyForward {
        id: String,
        address: String,
    },
    CloseForward(String),
    RetryForward(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticTarget {
    account: Option<(String, u64)>,
    epoch: u64,
    revision: u64,
    action: SemanticAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticFieldId {
    Name,
    Host,
    Port,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticFieldTarget {
    account: Option<(String, u64)>,
    epoch: u64,
    revision: u64,
    field: SemanticFieldId,
}

fn account(state: &State) -> Option<(String, u64)> {
    state
        .desired
        .as_ref()
        .map(|context| (context.account_id.clone(), context.generation))
}

// Compared only while reducing a message; never queued or published. Exclude
// sequence/request IDs and unchanged refresh snapshots to avoid poll churn.
#[derive(PartialEq, Eq)]
pub(super) struct AdmissionState {
    epoch: u64,
    account: Option<(String, u64)>,
    accepts: bool,
    ready: bool,
    editable: bool,
    connected: bool,
    retry: bool,
    active: bool,
    error: Option<String>,
    draft_open: bool,
    draft: Draft,
    retained: bool,
    blocked: bool,
    confirmation: Option<String>,
    expanded_remote_details: Option<RemoteTunnel>,
    groups: Vec<String>,
    owned: Vec<String>,
    remotes: Vec<(String, String, String, String, TunnelTransport)>,
    forwards: Vec<(String, String, u16, bool, bool)>,
}

pub(super) fn admission_state(state: &State) -> AdmissionState {
    AdmissionState {
        epoch: state.epoch,
        account: account(state),
        accepts: state.accepts_actions(),
        ready: state.ready(),
        editable: state.editable(),
        connected: state.engine.is_some(),
        retry: state.needs_retry,
        active: state.active.is_some(),
        error: state.error.clone(),
        draft_open: state.draft_open,
        draft: state.draft.clone(),
        retained: state.retained_draft,
        blocked: state.publication_blocked(),
        confirmation: state.remove_confirmation.clone(),
        expanded_remote_details: state.expanded_remote_details.clone(),
        groups: state
            .snapshot
            .groups
            .iter()
            .map(|row| row.id.clone())
            .collect(),
        owned: state
            .snapshot
            .owned
            .iter()
            .map(|row| row.service_id.clone())
            .collect(),
        remotes: state
            .snapshot
            .remote
            .iter()
            .map(|row| {
                (
                    row.account_id.clone(),
                    row.device_id.clone(),
                    row.service_id.clone(),
                    row.tunnel_id.clone(),
                    row.transport,
                )
            })
            .collect(),
        forwards: state
            .snapshot
            .forwards
            .iter()
            .map(|row| {
                (
                    row.id.clone(),
                    row.host.clone(),
                    row.port,
                    row.address_available,
                    row.can_retry,
                )
            })
            .collect(),
    }
}

pub(super) fn invalidate_if_changed(state: &mut State, before: AdmissionState) {
    if before != admission_state(state) {
        match state.semantic_revision.checked_add(1) {
            Some(revision) => state.semantic_revision = revision,
            None => {
                state.identity_exhausted = true;
                state.error.get_or_insert_with(|| {
                    "Tunnel view identity exhausted; new actions are disabled until the workspace restarts.".into()
                });
            }
        }
    }
}

fn target(state: &State, action: SemanticAction) -> SemanticTarget {
    SemanticTarget {
        account: account(state),
        epoch: state.epoch,
        revision: state.semantic_revision,
        action,
    }
}

pub(super) fn control_target(state: &State, message: &Message) -> Option<SemanticTarget> {
    let Message::Action { epoch, command } = message else {
        return None;
    };
    if state.identity_exhausted || *epoch != state.epoch {
        return None;
    }
    let action = match command {
        Command::Refresh => SemanticAction::Refresh,
        Command::Retry => SemanticAction::Retry,
        Command::DismissError => SemanticAction::DismissError,
        Command::NewService => SemanticAction::NewService,
        Command::CancelDraft => SemanticAction::CancelDraft,
        Command::Publish => SemanticAction::Publish,
        Command::Transport(value) => SemanticAction::Protocol(*value),
        Command::Group(value) => SemanticAction::Access(value.clone()),
        Command::ConfirmRemove(id) => SemanticAction::BeginRemove(id.clone()),
        Command::CancelRemove => SemanticAction::CancelRemove(state.remove_confirmation.clone()?),
        Command::Remove(id) => SemanticAction::ConfirmRemove(id.clone()),
        Command::Open(row) => SemanticAction::Open {
            account: row.account_id.clone(),
            device: row.device_id.clone(),
            service: row.service_id.clone(),
            tunnel: row.tunnel_id.clone(),
            transport: row.transport,
        },
        Command::ViewSharedServices(row) => SemanticAction::ViewSharedServices(row.clone()),
        Command::ToggleRemoteDetails(row) => SemanticAction::ToggleRemoteDetails(row.clone()),
        Command::CopyAddress { id, address } => SemanticAction::CopyForward {
            id: id.clone(),
            address: address.clone(),
        },
        Command::CloseForward(id) => SemanticAction::CloseForward(id.clone()),
        Command::RetryForward(id) => SemanticAction::RetryForward(id.clone()),
        _ => return None,
    };
    Some(target(state, action))
}

pub(super) fn control_metadata(state: &State, key: &str) -> Metadata {
    match key {
        "tcp" => Metadata::radio(state.draft.transport == TunnelTransport::Tcp),
        "udp" => Metadata::radio(state.draft.transport == TunnelTransport::Udp),
        "own-devices" => Metadata::radio(state.draft.group_id.is_none()),
        _ if key.starts_with("group:") => {
            Metadata::radio(state.draft.group_id.as_deref() == key.strip_prefix("group:"))
        }
        _ if key.starts_with("details:") => {
            let mut rows = state.snapshot.remote.iter().filter(|row| {
                key == format!(
                    "details:{}:{}:{}",
                    row.account_id, row.device_id, row.service_id
                )
            });
            let row = rows.next().filter(|_| rows.next().is_none());
            Metadata {
                role: ControlRole::Button,
                selected: None,
                toggled: None,
                expanded: row
                    .filter(|row| state.remote_details_current(row))
                    .map(|row| state.expanded_remote_details.as_ref() == Some(row)),
            }
        }
        _ => Metadata {
            role: ControlRole::Button,
            selected: None,
            toggled: None,
            expanded: None,
        },
    }
}

/// Caller also admits the current main window/page/modal and consumes its permit.
pub fn resolve_semantic(state: &State, target: SemanticTarget) -> Option<Message> {
    if state.identity_exhausted
        || target.account != account(state)
        || target.epoch != state.epoch
        || target.revision != state.semantic_revision
    {
        return None;
    }
    let connected_page = state.desired.is_some() && state.engine.is_some();
    let list = connected_page && !state.draft_open;
    let draft = connected_page && state.draft_open;
    let unique_owned = |id: &str| {
        state
            .snapshot
            .owned
            .iter()
            .filter(|row| row.service_id == id)
            .count()
            == 1
    };
    let command = match target.action {
        SemanticAction::Refresh if state.ready() => Command::Refresh,
        SemanticAction::Retry
            if state.error.is_some()
                && state.needs_retry
                && state.desired.is_some()
                && state.active.is_none() =>
        {
            Command::Retry
        }
        SemanticAction::DismissError if state.error.is_some() && !state.needs_retry => {
            Command::DismissError
        }
        SemanticAction::NewService if list && state.ready() && !state.publication_blocked() => {
            Command::NewService
        }
        SemanticAction::CancelDraft if draft && state.editable() => Command::CancelDraft,
        SemanticAction::Publish if draft && state.ready() && !state.publication_blocked() => {
            Command::Publish
        }
        SemanticAction::Protocol(value) if draft && state.editable() => Command::Transport(value),
        SemanticAction::Access(value) if draft && state.editable() => {
            if let Some(id) = &value
                && state
                    .snapshot
                    .groups
                    .iter()
                    .filter(|row| &row.id == id)
                    .count()
                    != 1
            {
                return None;
            }
            Command::Group(value)
        }
        SemanticAction::BeginRemove(id)
            if list
                && state.ready()
                && unique_owned(&id)
                && state.remove_confirmation.as_deref() != Some(id.as_str()) =>
        {
            Command::ConfirmRemove(id)
        }
        SemanticAction::CancelRemove(id)
            if list
                && state.editable()
                && unique_owned(&id)
                && state.remove_confirmation.as_deref() == Some(id.as_str()) =>
        {
            Command::CancelRemove
        }
        SemanticAction::ConfirmRemove(id)
            if list
                && state.ready()
                && unique_owned(&id)
                && state.remove_confirmation.as_deref() == Some(id.as_str()) =>
        {
            Command::Remove(id)
        }
        SemanticAction::Open {
            account,
            device,
            service,
            tunnel,
            transport,
        } if list && state.ready() => {
            let mut rows = state.snapshot.remote.iter().filter(|row| {
                row.account_id == account
                    && row.device_id == device
                    && row.service_id == service
                    && row.tunnel_id == tunnel
                    && row.transport == transport
            });
            let row = rows.next()?;
            if rows.next().is_some() {
                return None;
            }
            Command::Open(row.clone())
        }
        SemanticAction::ViewSharedServices(row) if state.can_view_shared_services(&row) => {
            Command::ViewSharedServices(row)
        }
        SemanticAction::ToggleRemoteDetails(row) if state.remote_details_allowed(&row) => {
            Command::ToggleRemoteDetails(row)
        }
        SemanticAction::CopyForward { id, address } if state.can_copy_forward(&id, &address) => {
            Command::CopyAddress { id, address }
        }
        SemanticAction::RetryForward(id)
            if list
                && state.ready()
                && state.unique_forward(&id).is_some_and(|row| row.can_retry) =>
        {
            Command::RetryForward(id)
        }
        SemanticAction::CloseForward(id)
            if list && state.ready() && state.unique_forward(&id).is_some() =>
        {
            Command::CloseForward(id)
        }
        _ => return None,
    };
    Some(state.action(command))
}

/// Include this value in the main broker's admission context; do not wait for
/// the next frame to revoke field selection/edit operations after a transition.
pub fn semantic_revision(state: &State) -> u64 {
    state.semantic_revision
}

impl SemanticFieldTarget {
    pub fn keyboard_id(&self) -> String {
        let name = match self.field {
            SemanticFieldId::Name => "name",
            SemanticFieldId::Host => "host",
            SemanticFieldId::Port => "port",
        };
        format!("feature-tunnels:{}:{name}", self.epoch)
    }
    pub fn label(&self) -> &'static str {
        match self.field {
            SemanticFieldId::Name => "Name",
            SemanticFieldId::Host => "Local host",
            SemanticFieldId::Port => "Port",
        }
    }
    pub fn required(&self) -> bool {
        true
    }
}

pub fn semantic_field_target(state: &State, field: SemanticFieldId) -> Option<SemanticFieldTarget> {
    if state.identity_exhausted
        || state.desired.is_none()
        || !state.presentation_availability().connected
        || !state.draft_open
    {
        return None;
    }
    Some(SemanticFieldTarget {
        account: account(state),
        epoch: state.epoch,
        revision: state.semantic_revision,
        field,
    })
}

/// Normal nonsecret field value. The shared stock wrapper owns selection bounds;
/// this value is read from the current state, never retained in the target.
pub fn semantic_field_value<'a>(state: &'a State, target: &SemanticFieldTarget) -> Option<&'a str> {
    if semantic_field_target(state, target.field).as_ref() != Some(target) {
        return None;
    }
    Some(match target.field {
        SemanticFieldId::Name => state.draft.name.as_str(),
        SemanticFieldId::Host => state.draft.host.as_str(),
        SemanticFieldId::Port => state.draft.port.as_str(),
    })
}

pub fn semantic_field_enabled(state: &State, target: &SemanticFieldTarget) -> bool {
    semantic_field_value(state, target).is_some() && state.presentation_availability().editable
}

fn field_invalid(state: &State, field: SemanticFieldId) -> bool {
    if state.error.is_none() {
        return false;
    }
    match field {
        SemanticFieldId::Name => {
            let value = state.draft.name.trim();
            value.is_empty()
                || value.chars().count() > 240
                || value.len() > 256
                || value.chars().any(char::is_control)
        }
        SemanticFieldId::Host => {
            let value = state.draft.host.trim();
            value.is_empty()
                || value.len() > 253
                || value
                    .chars()
                    .any(|value| value.is_whitespace() || value.is_control())
        }
        SemanticFieldId::Port => state
            .draft
            .port
            .trim()
            .parse::<u16>()
            .ok()
            .is_none_or(|port| port == 0),
    }
}

pub fn semantic_field_resolve(
    state: &State,
    target: SemanticFieldTarget,
    value: String,
) -> Option<Message> {
    if value.len() > iced_winit::accessibility::MAX_FIELD_BYTES {
        return None;
    }
    if target.account != account(state)
        || target.epoch != state.epoch
        || target.revision != state.semantic_revision
        || !state.draft_open
        || !state.editable()
    {
        return None;
    }
    Some(state.action(match target.field {
        SemanticFieldId::Name => Command::Name(value),
        SemanticFieldId::Host => Command::Host(value),
        SemanticFieldId::Port => Command::Port(value),
    }))
}

pub(super) fn field_widget<'a>(
    state: &'a State,
    owner: &Accessibility,
    field: SemanticFieldId,
    content: iced::widget::TextInput<'a, Message>,
) -> Element<'a, Message> {
    use crate::app::semantics::fields::{self, FieldDescription, FieldId};
    let Some(target) = semantic_field_target(state, field) else {
        return content.into();
    };
    let description = FieldDescription {
        keyboard_id: target.keyboard_id(),
        label: target.label(),
        value: semantic_field_value(state, &target).unwrap_or(""),
        enabled: semantic_field_enabled(state, &target),
        required: target.required(),
        protected: false,
        invalid: field_invalid(state, field),
    };
    fields::input_with(
        fields::owner_for(owner),
        FieldId::Tunnels(target),
        description,
        content,
    )
}

pub(super) fn label<'a>(
    state: &State,
    key: &str,
    role: TextRole,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(state.id(key), role, value, announce, content)
}

pub(super) fn group<'a>(
    state: &State,
    key: &str,
    role: GroupRole,
    label: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::group(state.id(key), role, label, content)
}

#[cfg(test)]
#[path = "tunnels_semantics_tests.rs"]
mod tests;
