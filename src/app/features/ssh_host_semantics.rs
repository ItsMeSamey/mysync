//! Explicit local-host controls. Queued targets contain public routing only.
use super::*;
use crate::app::semantics::Metadata;
use iced::advanced::widget::Id;
use iced_winit::accessibility::{ControlRole, MAX_FIELD_BYTES};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmationKind {
    Remove,
    BindOwner,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Refresh,
    NewShell,
    CancelDraft(String),
    Create(String),
    Start(String),
    Stop(u64),
    ToggleGroup {
        draft: String,
        group: String,
        selected: bool,
    },
    RequestConfirmation(ConfirmationKind, String),
    CancelConfirmation(ConfirmationKind, String),
    Confirm(ConfirmationKind, String),
    RetryCleanup,
    DismissError,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    account: Option<(String, u64)>,
    revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticTarget {
    scope: Scope,
    action: Action,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticFieldTarget {
    scope: Scope,
    draft: String,
}

fn scope(state: &State) -> Scope {
    Scope {
        account: state
            .context
            .as_ref()
            .map(|context| (context.account_id.clone(), context.generation)),
        revision: state.semantic_revision,
    }
}
pub fn semantic_revision(state: &State) -> u64 {
    state.semantic_revision
}

// Transient comparison only: never placed in the native-action queue. Includes
// actual draft/configuration changes but not request sequence or poll serial.
#[derive(PartialEq, Eq)]
pub(super) struct Admission {
    account: Option<(String, u64)>,
    pending: bool,
    directory: Option<Directory>,
    directory_error: bool,
    draft: Option<Draft>,
    confirmation: Option<Confirmation>,
    active: Option<u64>,
    closing: Vec<(u64, u64)>,
    failed: Vec<(u64, u64)>,
    error: Option<String>,
}
pub(super) fn admission(state: &State) -> Admission {
    Admission {
        account: scope(state).account,
        pending: state.pending.is_some(),
        directory: state.directory.clone(),
        directory_error: state.directory_error.is_some(),
        draft: state.draft.clone(),
        confirmation: state.confirmation.clone(),
        active: state.active.as_ref().map(|runtime| runtime.serial),
        closing: state
            .closing
            .iter()
            .map(|(id, (attempt, _))| (*id, *attempt))
            .collect(),
        failed: cleanup_retry_ids(state),
        error: state.error.clone(),
    }
}
pub(super) fn finish_transition(state: &mut State, before: Admission, context_changed: bool) {
    if context_changed || before != admission(state) {
        state.semantic_revision = state
            .semantic_revision
            .checked_add(1)
            .expect("host semantic revision exhausted");
    }
}
fn confirmation_identity(value: &Confirmation) -> (ConfirmationKind, String) {
    match value {
        Confirmation::Remove(service, _) => (ConfirmationKind::Remove, service.id.clone()),
        Confirmation::BindOwner(service, _) => (ConfirmationKind::BindOwner, service.id.clone()),
    }
}
fn current_service<'a>(
    state: &'a State,
    id: &str,
) -> Option<(&'a ServiceConfig, &'a ServiceOwner)> {
    let directory = state.directory.as_ref()?;
    let mut rows = directory.services.iter().filter(|service| service.id == id);
    let service = rows.next()?;
    rows.next().is_none().then_some((service, &directory.owner))
}
fn current_confirmation(
    state: &State,
    kind: ConfirmationKind,
    id: String,
) -> Option<&Confirmation> {
    state
        .confirmation
        .as_ref()
        .filter(|value| confirmation_identity(value) == (kind.clone(), id.clone()))
}

pub(super) fn control_target(state: &State, message: &Message) -> Option<SemanticTarget> {
    control_target_with_capability(state, message, Host::terminal_hosting_supported())
}
fn control_target_with_capability(
    state: &State,
    message: &Message,
    terminal_supported: bool,
) -> Option<SemanticTarget> {
    let supplied_context = match message {
        Message::Refresh(context)
        | Message::NewShell(context)
        | Message::CancelDraft(context, _)
        | Message::CreateAndStart(context, _)
        | Message::Start(context, _, _)
        | Message::ToggleGroup(context, _, _, _)
        | Message::RequestConfirmation(context, _)
        | Message::CancelConfirmation(context, _)
        | Message::Confirm(context, _) => Some(context),
        _ => None,
    };
    if supplied_context.is_some_and(|context| !context_matches(state, context)) {
        return None;
    }
    match message {
        Message::CreateAndStart(_, draft) if state.draft.as_ref() != Some(draft) => return None,
        Message::Start(_, service, owner) if !saved_matches(state, service, owner) => return None,
        Message::RequestConfirmation(_, value) if !confirmation_matches_saved(state, value) => {
            return None;
        }
        Message::CancelConfirmation(_, value) | Message::Confirm(_, value)
            if state.confirmation.as_ref() != Some(value) =>
        {
            return None;
        }
        Message::RetryCleanup(ids) if *ids != cleanup_retry_ids(state) => return None,
        Message::DismissError(error) if state.error.as_ref() != Some(error) => return None,
        _ => {}
    }
    let action = match message {
        Message::Refresh(_) => Action::Refresh,
        Message::NewShell(_) => Action::NewShell,
        Message::CancelDraft(_, id) => Action::CancelDraft(id.clone()),
        Message::CreateAndStart(_, draft) => Action::Create(draft.id.clone()),
        Message::Start(_, service, _) => Action::Start(service.id.clone()),
        Message::Stop(serial) => Action::Stop(*serial),
        Message::ToggleGroup(_, draft, group, selected) => Action::ToggleGroup {
            draft: draft.clone(),
            group: group.clone(),
            selected: *selected,
        },
        Message::RequestConfirmation(_, value) => {
            let (kind, id) = confirmation_identity(value);
            Action::RequestConfirmation(kind, id)
        }
        Message::CancelConfirmation(_, value) => {
            let (kind, id) = confirmation_identity(value);
            Action::CancelConfirmation(kind, id)
        }
        Message::Confirm(_, value) => {
            let (kind, id) = confirmation_identity(value);
            Action::Confirm(kind, id)
        }
        Message::RetryCleanup(_) => Action::RetryCleanup,
        Message::DismissError(_) => Action::DismissError,
        _ => return None,
    };
    let target = SemanticTarget {
        scope: scope(state),
        action,
    };
    resolve_with_capability(state, target.clone(), terminal_supported)?;
    Some(target)
}

/// Main owner also enforces current ThisDevice page/modal and consumes the permit.
pub fn resolve_semantic(state: &State, target: SemanticTarget) -> Option<Message> {
    resolve_with_capability(state, target, Host::terminal_hosting_supported())
}
fn resolve_with_capability(
    state: &State,
    target: SemanticTarget,
    terminal_supported: bool,
) -> Option<Message> {
    if target.scope != scope(state) {
        return None;
    }
    let list = state.draft.is_none() && state.confirmation.is_none();
    match target.action {
        Action::DismissError => state.error.clone().map(Message::DismissError),
        Action::RetryCleanup if !state.failed_cleanup.is_empty() && state.closing.is_empty() => {
            Some(Message::RetryCleanup(cleanup_retry_ids(state)))
        }
        Action::Stop(serial)
            if list
                && state
                    .active
                    .as_ref()
                    .is_some_and(|runtime| runtime.serial == serial) =>
        {
            Some(Message::Stop(serial))
        }
        action => {
            let context = state.context.as_ref()?;
            let message = match action {
                Action::Refresh if list && state.pending.is_none() => {
                    Message::Refresh(context.clone())
                }
                Action::NewShell if list && can_mutate(state) && terminal_supported => {
                    Message::NewShell(context.clone())
                }
                Action::CancelDraft(id)
                    if state.confirmation.is_none()
                        && state.pending.is_none()
                        && draft_matches(state, context, &id) =>
                {
                    Message::CancelDraft(context.clone(), id)
                }
                Action::Create(id)
                    if state.confirmation.is_none()
                        && can_mutate(state)
                        && terminal_supported
                        && draft_matches(state, context, &id) =>
                {
                    Message::CreateAndStart(context.clone(), state.draft.clone()?)
                }
                Action::ToggleGroup {
                    draft,
                    group,
                    selected,
                } if state.confirmation.is_none()
                    && can_mutate(state)
                    && draft_matches(state, context, &draft) =>
                {
                    let current = state.draft.as_ref()?.group_ids.contains(&group);
                    let available = state
                        .directory
                        .as_ref()?
                        .groups
                        .iter()
                        .filter(|row| row.id == group)
                        .count()
                        == 1;
                    if current == selected || !(available || (current && !selected)) {
                        return None;
                    }
                    Message::ToggleGroup(context.clone(), draft, group, selected)
                }
                Action::Start(id) if list && can_mutate(state) => {
                    let (service, owner) = current_service(state, &id)?;
                    if service.owner.as_ref() != Some(owner)
                        || !service_can_start(service, terminal_supported)
                    {
                        return None;
                    }
                    Message::Start(context.clone(), service.clone(), owner.clone())
                }
                Action::RequestConfirmation(kind, id) if list && can_mutate(state) => {
                    let (service, owner) = current_service(state, &id)?;
                    let confirmation = match kind {
                        ConfirmationKind::Remove if service.owner.as_ref() == Some(owner) => {
                            Confirmation::Remove(service.clone(), owner.clone())
                        }
                        ConfirmationKind::BindOwner if service.owner.is_none() => {
                            Confirmation::BindOwner(service.clone(), owner.clone())
                        }
                        _ => return None,
                    };
                    Message::RequestConfirmation(context.clone(), confirmation)
                }
                Action::CancelConfirmation(kind, id) if state.pending.is_none() => {
                    Message::CancelConfirmation(
                        context.clone(),
                        current_confirmation(state, kind, id)?.clone(),
                    )
                }
                Action::Confirm(kind, id) if can_mutate(state) => {
                    let confirmation = current_confirmation(state, kind, id)?;
                    let (_, id) = confirmation_identity(confirmation);
                    current_service(state, &id)?;
                    if !confirmation_matches_saved(state, confirmation) {
                        return None;
                    }
                    Message::Confirm(context.clone(), confirmation.clone())
                }
                _ => return None,
            };
            Some(message)
        }
    }
}

pub(super) fn annotated<'a>(
    owner: Option<&Accessibility>,
    id: Id,
    label: String,
    target: Option<SemanticTarget>,
    checked: Option<bool>,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    let Some(owner) = owner else {
        return content;
    };
    let metadata = Metadata {
        role: if checked.is_some() {
            ControlRole::CheckBox
        } else {
            ControlRole::Button
        },
        selected: None,
        toggled: checked,
        expanded: None,
    };
    semantics::control(
        owner,
        id,
        label,
        metadata,
        target.map(semantics::Target::SshHosting),
        content,
    )
}

impl SemanticFieldTarget {
    pub fn keyboard_id(&self) -> String {
        match &self.scope.account {
            Some((account, generation)) => format!("ssh-host-{account}-{generation}-ssh-host-name"),
            None => "ssh-host-signed-out-ssh-host-name".into(),
        }
    }
    pub fn label(&self) -> &'static str {
        "Name (optional)"
    }
    pub fn required(&self) -> bool {
        false
    }
}
pub fn semantic_field_target(state: &State) -> Option<SemanticFieldTarget> {
    state.context.as_ref()?;
    if state.confirmation.is_some() {
        return None;
    }
    Some(SemanticFieldTarget {
        scope: scope(state),
        draft: state.draft.as_ref()?.id.clone(),
    })
}
pub fn semantic_field_value<'a>(state: &'a State, target: &SemanticFieldTarget) -> Option<&'a str> {
    if semantic_field_target(state).as_ref() != Some(target) {
        return None;
    }
    Some(state.draft.as_ref()?.name.as_str())
}
pub fn semantic_field_enabled(state: &State, target: &SemanticFieldTarget) -> bool {
    semantic_field_value(state, target).is_some() && can_mutate(state)
}
pub fn semantic_field_resolve(
    state: &State,
    target: SemanticFieldTarget,
    value: String,
) -> Option<Message> {
    if value.len() > MAX_FIELD_BYTES || !semantic_field_enabled(state, &target) {
        return None;
    }
    Some(Message::NameChanged(
        state.context.clone()?,
        target.draft,
        value,
    ))
}
pub(super) fn name_input<'a>(
    state: &'a State,
    owner: Option<&Accessibility>,
    content: iced::widget::TextInput<'a, Message>,
) -> Element<'a, Message> {
    use crate::app::semantics::fields::{self, FieldDescription, FieldId};
    let Some(owner) = owner else {
        return content.into();
    };
    let Some(target) = semantic_field_target(state) else {
        return content.into();
    };
    let value = semantic_field_value(state, &target).unwrap_or_default();
    let description = FieldDescription {
        keyboard_id: target.keyboard_id(),
        label: target.label(),
        value,
        enabled: semantic_field_enabled(state, &target),
        required: false,
        protected: false,
        invalid: validate_service_name(value).is_err(),
    };
    fields::input_with(
        fields::owner_for(owner),
        FieldId::SshHosting(target),
        description,
        content,
    )
}
pub(super) fn label<'a>(
    state: &State,
    key: impl Into<String>,
    role: TextRole,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(control_id(state, key), role, value, announce, content)
}
pub(super) fn group<'a>(
    state: &State,
    key: impl Into<String>,
    value: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::group(control_id(state, key), GroupRole::Group, value, content)
}

#[cfg(test)]
#[path = "ssh_host_semantics_tests.rs"]
mod tests;
