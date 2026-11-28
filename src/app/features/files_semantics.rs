//! Typed Files accessibility targets. No endpoint, closure or Message is queued.
use super::*;
use crate::app::semantics::{self, Accessibility, Metadata, Target};
use iced::advanced::widget::Id;
use iced_winit::accessibility::{ControlRole, MAX_FIELD_BYTES, OpaqueId};

pub(super) fn readable<'a>(
    state: &State,
    id: &str,
    value: String,
    announce: bool,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::text(
        control_id(state, id),
        iced_winit::accessibility::TextRole::Status,
        value,
        announce,
        content,
    )
}
pub(super) fn group<'a>(
    state: &State,
    id: &str,
    label: String,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::app::semantics_groups::group(
        control_id(state, id),
        iced_winit::accessibility::GroupRole::Group,
        label,
        content,
    )
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SemanticScope {
    account: Option<(String, u64)>,
    revision: Option<OpaqueId>,
}
fn scope(state: &State) -> SemanticScope {
    SemanticScope {
        account: state
            .context
            .as_ref()
            .map(|c| (c.account_id.clone(), c.generation)),
        revision: state.semantic_revision,
    }
}
pub(crate) fn semantic_revision(state: &State) -> Option<OpaqueId> {
    state.semantic_revision
}

// Compare actual scope/availability after ordinary updates. An unchanged poll or
// rejected stale completion does not invalidate the current assistive action.
#[derive(PartialEq, Eq)]
struct Admission {
    account: Option<(String, u64)>,
    pending: Option<(bool, bool)>,
    snapshot: Option<Snapshot>,
    draft: Option<Draft>,
    remove: Option<SyncSet>,
    confirm_account: Option<SyncSet>,
    sharing_review: Option<(u64, bool)>,
    mode_review: Option<modes::Review>,
    pending_setup_action: Option<pending_setup::Action>,
    show_review_only: bool,
    overview_folder: Option<OverviewFolder>,
    compact_inspection: Option<OpaqueId>,
    expanded_folder_details: BTreeSet<String>,
    expanded_preserved_copies: BTreeSet<String>,
    completed_revision: u64,
    error: Option<String>,
    notice: Option<String>,
    background_error: Option<(BackgroundOperation, String)>,
}
fn admission(state: &State) -> Admission {
    Admission {
        account: state
            .context
            .as_ref()
            .map(|c| (c.account_id.clone(), c.generation)),
        pending: state
            .pending
            .as_ref()
            .map(|p| (p.blocks_draft, p.saves_draft)),
        snapshot: state.snapshot.clone(),
        draft: state.draft.clone(),
        remove: state.remove.clone(),
        confirm_account: state.confirm_account.clone(),
        sharing_review: sharing::admission(state),
        mode_review: state.mode_review.clone(),
        pending_setup_action: state.pending_setup_action.clone(),
        show_review_only: state.show_review_only,
        overview_folder: state.overview_folder.clone(),
        compact_inspection: state.compact_inspection,
        expanded_folder_details: state.expanded_folder_details.clone(),
        expanded_preserved_copies: state.expanded_preserved_copies.clone(),
        completed_revision: state.completed_queries.revision,
        // Transient comparison only; no error content is retained by SemanticTarget.
        error: state.error.clone(),
        notice: state.notice.clone(),
        background_error: state
            .background_error
            .as_ref()
            .map(|error| (error.kind, error.message.clone())),
    }
}
pub(super) fn transition(
    state: &mut State,
    change: impl FnOnce(&mut State) -> Task<Message>,
) -> Task<Message> {
    let before = admission(state);
    let task = change(state);
    if before != admission(state) {
        state.semantic_revision = Some(OpaqueId::new());
    }
    task
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum SemanticAction {
    CompletedViews(completed_query::Action),
    PeerIdentities(completed_query::IdentityDisclosure),
    Refresh,
    Add,
    Attach(String),
    ChooseFolder,
    Save,
    CancelDraft,
    ToggleGroup(String, bool),
    Sync(String),
    SyncAll,
    SetEnabled(String, bool),
    AskRemove(String),
    CancelRemove,
    ConfirmRemove,
    AskConfirmAccount(String),
    CancelConfirmAccount,
    ConfirmAccount,
    DismissError,
    ShowFeedback,
    SetReviewFilter(String, u64, bool),
    SelectOverviewFolder(String, u64, SyncSet, bool),
    BackToFolderOverview(String, u64, SyncSet, OpaqueId),
    ToggleFolderDetails(SyncSet),
    TogglePreservedCopies(SyncSet),
    DraftModeSelected(u64, SyncMode),
    AskMode(SyncSet),
    ModeSelected(u64, SyncSet, SyncMode),
    CancelMode(u64, SyncSet),
    ConfirmMode(u64, SyncSet, SyncMode),
    RetryCreation(PendingSyncCreation),
    AskCancelCreation(PendingSyncCreation),
    CancelCreationReview(u64, PendingSyncCreation),
    ConfirmCancelCreation(u64, PendingSyncCreation),
    AskConfirmCreation(PendingSyncCreation),
    ConfirmCreation(u64, PendingSyncCreation),
    ReviewPendingSharing(PendingSyncCreation, String),
    ReviewSharing(String, String),
    ReviewUnsharing(String, String),
    CancelSharing(u64),
    ConfirmSharing(u64),
    RefreshSharing(u64),
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SemanticTarget {
    scope: SemanticScope,
    action: SemanticAction,
}
impl SemanticAction {
    fn from_message(message: &Message) -> Option<Self> {
        Some(match message {
            Message::CompletedViews(completed_query::QueryMessage::Identities(disclosure)) => {
                Self::PeerIdentities(disclosure.clone())
            }
            Message::CompletedViews(completed_query::QueryMessage::Action(action)) => {
                Self::CompletedViews(action.clone())
            }
            Message::Refresh => Self::Refresh,
            Message::Add => Self::Add,
            Message::Attach(id) => Self::Attach(id.clone()),
            Message::ChooseFolder => Self::ChooseFolder,
            Message::Save => Self::Save,
            Message::CancelDraft => Self::CancelDraft,
            Message::ToggleGroup(id, value) => Self::ToggleGroup(id.clone(), *value),
            Message::Sync(id) => Self::Sync(id.clone()),
            Message::SyncAll => Self::SyncAll,
            Message::SetEnabled(id, value) => Self::SetEnabled(id.clone(), *value),
            Message::AskRemove(id) => Self::AskRemove(id.clone()),
            Message::CancelRemove => Self::CancelRemove,
            Message::ConfirmRemove => Self::ConfirmRemove,
            Message::AskConfirmAccount(id) => Self::AskConfirmAccount(id.clone()),
            Message::CancelConfirmAccount => Self::CancelConfirmAccount,
            Message::ConfirmAccount => Self::ConfirmAccount,
            Message::DismissError => Self::DismissError,
            Message::ShowFeedback => Self::ShowFeedback,
            Message::SetReviewFilter {
                account,
                generation,
                enabled,
            } => Self::SetReviewFilter(account.clone(), *generation, *enabled),
            Message::SelectOverviewFolder {
                account,
                generation,
                expected,
                compact,
            } => {
                Self::SelectOverviewFolder(account.clone(), *generation, expected.clone(), *compact)
            }
            Message::BackToFolderOverview {
                account,
                generation,
                expected,
                inspection,
            } => Self::BackToFolderOverview(
                account.clone(),
                *generation,
                expected.clone(),
                *inspection,
            ),
            Message::ToggleFolderDetails(expected) => Self::ToggleFolderDetails(expected.clone()),
            Message::TogglePreservedCopies(expected) => {
                Self::TogglePreservedCopies(expected.clone())
            }
            Message::DraftModeSelected(id, mode) => Self::DraftModeSelected(*id, *mode),
            Message::AskMode(expected) => Self::AskMode(expected.clone()),
            Message::ModeSelected(id, expected, mode) => {
                Self::ModeSelected(*id, expected.clone(), *mode)
            }
            Message::CancelMode(id, expected) => Self::CancelMode(*id, expected.clone()),
            Message::ConfirmMode(id, expected, mode) => {
                Self::ConfirmMode(*id, expected.clone(), *mode)
            }
            Message::RetryCreation(expected) => Self::RetryCreation(expected.clone()),
            Message::AskCancelCreation(expected) => Self::AskCancelCreation(expected.clone()),
            Message::CancelCreationReview(id, expected) => {
                Self::CancelCreationReview(*id, expected.clone())
            }
            Message::ConfirmCancelCreation(id, expected) => {
                Self::ConfirmCancelCreation(*id, expected.clone())
            }
            Message::AskConfirmCreation(expected) => Self::AskConfirmCreation(expected.clone()),
            Message::ConfirmCreation(id, expected) => Self::ConfirmCreation(*id, expected.clone()),
            Message::ReviewPendingSharing(expected, group) => {
                Self::ReviewPendingSharing(expected.clone(), group.clone())
            }
            Message::ReviewSharing(set, group) => Self::ReviewSharing(set.clone(), group.clone()),
            Message::ReviewUnsharing(set, group) => {
                Self::ReviewUnsharing(set.clone(), group.clone())
            }
            Message::CancelSharing(id) => Self::CancelSharing(*id),
            Message::ConfirmSharing(id) => Self::ConfirmSharing(*id),
            Message::RefreshSharing(id) => Self::RefreshSharing(*id),
            _ => return None,
        })
    }
    fn resolve(&self, state: &State) -> Option<Message> {
        let has_error = state.error.is_some() || state.background_error.is_some();
        match self {
            Self::SetReviewFilter(account, generation, enabled)
                if review_filter_current(state, account, *generation, *enabled) =>
            {
                return Some(Message::SetReviewFilter {
                    account: account.clone(),
                    generation: *generation,
                    enabled: *enabled,
                });
            }
            Self::SelectOverviewFolder(account, generation, expected, compact)
                if overview_folder_open_current(
                    state,
                    account,
                    *generation,
                    expected,
                    *compact,
                ) =>
            {
                return Some(Message::SelectOverviewFolder {
                    account: account.clone(),
                    generation: *generation,
                    expected: expected.clone(),
                    compact: *compact,
                });
            }
            Self::BackToFolderOverview(account, generation, expected, inspection)
                if compact_back_current(state, account, *generation, expected, *inspection) =>
            {
                return Some(Message::BackToFolderOverview {
                    account: account.clone(),
                    generation: *generation,
                    expected: expected.clone(),
                    inspection: *inspection,
                });
            }
            Self::DismissError if has_error => return Some(Message::DismissError),
            Self::ShowFeedback if has_error => return Some(Message::ShowFeedback),
            Self::Add if draft_editable(state) && discovery_ready(state) && no_form(state) => {
                return Some(Message::Add);
            }
            Self::Attach(id)
                if draft_editable(state)
                    && discovery_ready(state)
                    && no_form(state)
                    && state
                        .snapshot
                        .as_ref()
                        .is_some_and(|s| s.available.iter().any(|a| a.id == *id)) =>
            {
                return Some(Message::Attach(id.clone()));
            }
            Self::CancelDraft if state.draft.is_some() && draft_editable(state) => {
                return Some(Message::CancelDraft);
            }
            Self::ToggleGroup(id, selected) if draft_editable(state) => {
                let draft = state.draft.as_ref()?;
                if draft.attach.is_some() {
                    return None;
                }
                let current = draft.groups.contains(id);
                let allowed = state
                    .snapshot
                    .as_ref()
                    .zip(state.context.as_ref())
                    .is_some_and(|(s, c)| {
                        s.groups
                            .iter()
                            .any(|g| g.id == *id && can_share_new_space(g, &c.account_id))
                    });
                return (current != *selected && (allowed || (current && !*selected)))
                    .then(|| Message::ToggleGroup(id.clone(), *selected));
            }
            _ => {}
        }
        if state.context.is_none() || state.pending.is_some() {
            return None;
        }
        let message = match self {
            Self::PeerIdentities(disclosure)
                if completed_query::identities_current(state, disclosure) =>
            {
                Message::CompletedViews(completed_query::QueryMessage::Identities(
                    disclosure.clone(),
                ))
            }
            Self::CompletedViews(action) if completed_query::action_current(state, action) => {
                Message::CompletedViews(completed_query::QueryMessage::Action(action.clone()))
            }
            Self::ToggleFolderDetails(expected) if folder_disclosure_allowed(state, expected) => {
                Message::ToggleFolderDetails(expected.clone())
            }
            Self::TogglePreservedCopies(expected)
                if folder_disclosure_allowed(state, expected)
                    && !expected.preserved_copies.is_empty() =>
            {
                Message::TogglePreservedCopies(expected.clone())
            }
            Self::DraftModeSelected(id, mode)
                if draft_editable(state)
                    && state.draft.as_ref().is_some_and(|draft| {
                        draft.review_id == *id && modes::draft_allowed(draft, *mode)
                    }) =>
            {
                Message::DraftModeSelected(*id, *mode)
            }
            Self::AskMode(expected)
                if no_form(state) && owned_set(state, &expected.id) == Some(expected) =>
            {
                Message::AskMode(expected.clone())
            }
            Self::ModeSelected(id, expected, mode) if modes::current(state, *id, expected) => {
                Message::ModeSelected(*id, expected.clone(), *mode)
            }
            Self::CancelMode(id, expected)
                if state.mode_review.as_ref().is_some_and(|review| {
                    review.id == *id
                        && &review.expected == expected
                        && state.context.as_ref() == Some(&review.context)
                }) =>
            {
                Message::CancelMode(*id, expected.clone())
            }
            Self::ConfirmMode(id, expected, mode)
                if modes::current(state, *id, expected)
                    && state.mode_review.as_ref().is_some_and(|review| {
                        review.selected == *mode && review.selected != expected.mode
                    }) =>
            {
                Message::ConfirmMode(*id, expected.clone(), *mode)
            }
            Self::RetryCreation(expected)
                if no_form(state) && pending_setup::retryable(state, expected) =>
            {
                Message::RetryCreation(expected.clone())
            }
            Self::AskCancelCreation(expected)
                if no_form(state) && pending_setup::cancelable(state, expected) =>
            {
                Message::AskCancelCreation(expected.clone())
            }
            Self::AskConfirmCreation(expected)
                if no_form(state) && pending_setup::confirmable(state, expected) =>
            {
                Message::AskConfirmCreation(expected.clone())
            }
            Self::CancelCreationReview(id, expected)
                if pending_setup::review_matches(state, *id, expected) =>
            {
                Message::CancelCreationReview(*id, expected.clone())
            }
            Self::ConfirmCancelCreation(id, expected)
                if pending_setup::expected_cancel(state, *id, expected) =>
            {
                Message::ConfirmCancelCreation(*id, expected.clone())
            }
            Self::ConfirmCreation(id, expected)
                if pending_setup::expected_confirm(state, *id, expected) =>
            {
                Message::ConfirmCreation(*id, expected.clone())
            }
            Self::ReviewPendingSharing(expected, group)
                if no_form(state) && pending_setup::reviewable_group(state, expected, group) =>
            {
                Message::ReviewPendingSharing(expected.clone(), group.clone())
            }
            Self::ReviewSharing(set, group)
                if no_form(state) && sharing::reviewable_set(state, set, group).is_some() =>
            {
                Message::ReviewSharing(set.clone(), group.clone())
            }
            Self::ReviewUnsharing(set, group)
                if no_form(state) && sharing::can_review_unsharing(state, set, group) =>
            {
                Message::ReviewUnsharing(set.clone(), group.clone())
            }
            Self::CancelSharing(id)
                if state
                    .sharing_review
                    .as_ref()
                    .is_some_and(|review| review.id == *id) =>
            {
                Message::CancelSharing(*id)
            }
            Self::ConfirmSharing(id) if sharing::can_confirm(state, *id) => {
                Message::ConfirmSharing(*id)
            }
            Self::RefreshSharing(id) if sharing::can_refresh(state, *id) => {
                Message::RefreshSharing(*id)
            }
            Self::Refresh => Message::Refresh,
            Self::ChooseFolder if state.draft.is_some() => Message::ChooseFolder,
            Self::Save if state.draft.is_some() && validate_draft(state).is_ok() => Message::Save,
            Self::Sync(id) if owned_set(state, id).is_some_and(|s| s.enabled) => {
                Message::Sync(id.clone())
            }
            Self::SyncAll if sync_targets(state).is_some() => Message::SyncAll,
            Self::SetEnabled(id, value)
                if owned_set(state, id).is_some_and(|s| s.enabled != *value) =>
            {
                Message::SetEnabled(id.clone(), *value)
            }
            Self::AskRemove(id) if no_form(state) && manageable_set(state, id).is_some() => {
                Message::AskRemove(id.clone())
            }
            Self::CancelRemove if state.remove.is_some() => Message::CancelRemove,
            Self::ConfirmRemove
                if state.remove.as_ref().is_some_and(|expected| {
                    manageable_set(state, &expected.id)
                        .is_some_and(|current| current.same_attachment_configuration(expected))
                }) =>
            {
                Message::ConfirmRemove
            }
            Self::AskConfirmAccount(id)
                if no_form(state)
                    && discovery_ready(state)
                    && manageable_set(state, id).is_some_and(|s| s.account_id.is_none()) =>
            {
                Message::AskConfirmAccount(id.clone())
            }
            Self::CancelConfirmAccount if state.confirm_account.is_some() => {
                Message::CancelConfirmAccount
            }
            Self::ConfirmAccount
                if discovery_ready(state)
                    && state.confirm_account.as_ref().is_some_and(|expected| {
                        expected.account_id.is_none()
                            && manageable_set(state, &expected.id) == Some(expected)
                    }) =>
            {
                Message::ConfirmAccount
            }
            _ => return None,
        };
        row_action_visible(state, &message).then_some(message)
    }
}
impl SemanticTarget {
    pub(crate) fn resolve(self, state: &State) -> Option<Message> {
        if self.scope != scope(state) {
            return None;
        }
        self.action.resolve(state)
    }
}
pub(super) fn target(state: &State, message: &Message) -> Option<SemanticTarget> {
    let action = SemanticAction::from_message(message)?;
    action.resolve(state)?;
    Some(SemanticTarget {
        scope: scope(state),
        action,
    })
}

pub(super) fn annotated<'a>(
    state: &State,
    owner: &Accessibility,
    id: &str,
    label: String,
    message: Option<&Message>,
    (role, toggled): (ControlRole, Option<bool>),
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    semantics::control(
        owner,
        Id::from(control_id(state, id)),
        label,
        Metadata {
            role,
            selected: None,
            toggled,
            expanded: None,
        },
        message.and_then(|m| target(state, m)).map(Target::Files),
        content,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SemanticFieldId {
    Name,
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SemanticFieldTarget {
    scope: SemanticScope,
    field: SemanticFieldId,
}
impl SemanticFieldTarget {
    pub(crate) fn keyboard_id(&self) -> String {
        let (account, generation) = self
            .scope
            .account
            .as_ref()
            .map(|(a, g)| (a.as_str(), *g))
            .unwrap_or(("", 0));
        format!("files:{account}:{generation}:folder-name")
    }
    pub(crate) fn label(&self) -> &'static str {
        "Name (optional)"
    }
    pub(crate) fn required(&self) -> bool {
        false
    }
}
pub(crate) fn semantic_field_target(
    state: &State,
    field: SemanticFieldId,
) -> Option<SemanticFieldTarget> {
    state.draft.as_ref()?;
    Some(SemanticFieldTarget {
        scope: scope(state),
        field,
    })
}
pub(crate) fn semantic_field_enabled(state: &State, target: &SemanticFieldTarget) -> bool {
    target.scope == scope(state) && state.draft.is_some() && draft_editable(state)
}
pub(crate) fn semantic_field_value<'a>(
    state: &'a State,
    target: &SemanticFieldTarget,
) -> Option<&'a str> {
    (target.scope == scope(state)).then_some(())?;
    Some(state.draft.as_ref()?.name.as_str())
}
pub(crate) fn semantic_field_resolve(
    state: &State,
    target: SemanticFieldTarget,
    value: String,
) -> Option<Message> {
    (semantic_field_enabled(state, &target) && value.len() <= MAX_FIELD_BYTES)
        .then_some(Message::NameChanged(value))
}

pub(super) fn name_input<'a>(
    state: &'a State,
    owner: &Accessibility,
    content: iced::widget::TextInput<'a, Message>,
) -> Element<'a, Message> {
    use crate::app::semantics::fields::{self, FieldDescription, FieldId};
    let Some(target) = semantic_field_target(state, SemanticFieldId::Name) else {
        return content.into();
    };
    let description = FieldDescription {
        keyboard_id: target.keyboard_id(),
        label: target.label(),
        value: semantic_field_value(state, &target).unwrap_or_default(),
        enabled: semantic_field_enabled(state, &target),
        required: target.required(),
        protected: false,
        invalid: state
            .draft
            .as_ref()
            .is_some_and(|draft| draft.name.trim().len() > 240),
    };
    fields::input_with(
        fields::owner_for(owner),
        FieldId::Files(target),
        description,
        content,
    )
}

#[cfg(test)]
#[path = "files_semantics_tests.rs"]
mod tests;
