//! Folder synchronization embedded in Centeral's desktop workspace.
//!
//! The standalone app and this view share the engine's locked configuration.
//! Feature navigation never owns the lifetime of an admitted filesystem operation.

use super::Context;
#[path = "files_managed_admission.rs"]
mod managed_admission;
use crate::app::{keyboard, semantics::Accessibility};
use iced_winit::accessibility::{ControlRole, OpaqueId};
pub use managed_admission::{known_native_roots, update_with_managed_admission};
#[path = "files_completed.rs"]
pub(super) mod completed_views;
#[path = "files_modes.rs"]
mod modes;
#[path = "files_native_runs.rs"]
mod native_runs;
#[path = "files_pending.rs"]
mod pending_setup;
#[path = "files_runs.rs"]
mod runs;
#[cfg(test)]
pub(crate) use completed_views::{running_report_fixture, view as completed_view_render_fixture};
#[path = "files_completed_query.rs"]
mod completed_query;
#[cfg(test)]
pub(crate) fn query_fixture_context(state: &State) -> Option<Context> {
    state.context.clone()
}
#[cfg(test)]
pub(crate) use completed_query::{QueryPanelFixture, query_panel_fixture};
#[cfg(test)]
pub(crate) use runs::operational_activity_render_guard;
#[path = "files_semantics.rs"]
mod semantic_adapter;
#[path = "files_sharing.rs"]
mod sharing;
use centeral_sdk::protocol::GroupRecord;
use centeralsync_core::{
    AvailableSet, PendingSyncCreation, SyncDiscovery, SyncEngine, SyncMode, SyncReport, SyncSet,
    can_share_new_space,
};
use futures::SinkExt;
use iced::widget::{
    Space, button, checkbox, column, container, responsive, row, scrollable, text, text_input,
};
use iced::{Element, Length, Subscription, Task, Theme};
pub(crate) use semantic_adapter::{
    SemanticFieldTarget, SemanticTarget, semantic_field_enabled, semantic_field_resolve,
    semantic_field_value, semantic_revision,
};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(30);

#[cfg(test)]
pub(crate) fn name_field_fixture_target(state: &State) -> Option<SemanticFieldTarget> {
    semantic_adapter::semantic_field_target(state, semantic_adapter::SemanticFieldId::Name)
}

#[cfg(test)]
pub(crate) fn semantic_fixture_target(state: &State, message: &Message) -> Option<SemanticTarget> {
    semantic_adapter::target(state, message)
}

#[derive(Default)]
pub struct State {
    managed_admission: Option<managed_admission::Admission>,
    semantic_revision: Option<OpaqueId>,
    context: Option<Context>,
    startup_sync_pending: bool,
    sequence: u64,
    pending: Option<Pending>,
    snapshot: Option<Snapshot>,
    draft: Option<Draft>,
    suspended_draft: Option<SuspendedDraft>,
    remove: Option<SyncSet>,
    remove_focus_wide: bool,
    remove_focus_inspection: Option<OpaqueId>,
    confirm_account: Option<SyncSet>,
    sharing_review: Option<sharing::Review>,
    mode_review: Option<modes::Review>,
    pending_setup_action: Option<pending_setup::Action>,
    show_review_only: bool,
    overview_folder: Option<OverviewFolder>,
    overview_wide: bool,
    overview_compact: bool,
    compact_folder: Option<OverviewFolder>,
    compact_inspection: Option<OpaqueId>,
    expanded_folder_details: BTreeSet<String>,
    expanded_preserved_copies: BTreeSet<String>,
    error: Option<String>,
    background_error: Option<BackgroundError>,
    shutdown_error: Option<(u64, String)>,
    notice: Option<String>,
    last_runs: Vec<runs::Run>,
    native_runs: native_runs::Owners,
    completed_queries: completed_query::Queries,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OverviewFolder {
    id: String,
    local_root: PathBuf,
    account_id: Option<String>,
}

impl OverviewFolder {
    fn from_set(set: &SyncSet) -> Self {
        Self {
            id: set.id.clone(),
            local_root: set.local_root.clone(),
            account_id: set.account_id.clone(),
        }
    }

    fn matches(&self, set: &SyncSet) -> bool {
        self.id == set.id && self.local_root == set.local_root && self.account_id == set.account_id
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    sequence: u64,
    context: Context,
}

#[derive(Clone, Debug)]
struct Pending {
    ticket: Ticket,
    label: &'static str,
    blocks_draft: bool,
    saves_draft: bool,
    background: Option<BackgroundOperation>,
    resolves_background: Option<BackgroundOperation>,
    sync_targets: Vec<SyncSet>,
    activity: runs::Activity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundOperation {
    Poll,
    Sync,
}

struct BackgroundError {
    kind: BackgroundOperation,
    message: String,
    failed_attachment: Option<OverviewFolder>,
}

struct SuspendedDraft {
    account_id: String,
    draft: Draft,
    save_ticket: Option<Ticket>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    sets: Vec<SyncSet>,
    pending_creations: Vec<PendingSyncCreation>,
    pending_error: Option<String>,
    account_id: Option<String>,
    groups: Vec<GroupRecord>,
    available: Vec<AvailableSet>,
    discovery_error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Draft {
    review_id: u64,
    mode: SyncMode,
    name: String,
    folder: Option<PathBuf>,
    attach: Option<AvailableSet>,
    groups: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    refresh_failed: bool,
    sync_runs: Vec<runs::Run>,
    snapshot: Snapshot,
    completion: Completion,
    notice: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    Load,
    Poll,
    Refresh,
    SaveDraft,
    RemoveAttachment,
    ConfirmAccount,
    SetupRetained,
    SetupFinished,
    ModeChanged,
}

#[derive(Clone, Debug)]
pub enum Message {
    CompletedViews(completed_query::QueryMessage),
    Refresh,
    Tick,
    Add,
    Attach(String),
    NameChanged(String),
    ChooseFolder,
    FolderPickerReady {
        context: Context,
        review_id: u64,
        sequence: u64,
        dialog: Option<rfd::AsyncFileDialog>,
    },
    FolderChosen(Ticket, Option<PathBuf>),
    ToggleGroup(String, bool),
    Save,
    CancelDraft,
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
    SetReviewFilter {
        account: String,
        generation: u64,
        enabled: bool,
    },
    SelectOverviewFolder {
        account: String,
        generation: u64,
        expected: SyncSet,
        compact: bool,
    },
    BackToFolderOverview {
        account: String,
        generation: u64,
        expected: SyncSet,
        inspection: OpaqueId,
    },
    FolderOverviewAction {
        account: String,
        generation: u64,
        expected: SyncSet,
        inspection: Option<OpaqueId>,
        action: Box<Message>,
    },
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
    SharingReviewed(
        Ticket,
        Box<Result<centeralsync_core::SyncSharingReview, String>>,
    ),
    SharingApplied(Ticket, u64, Result<Snapshot, String>),
    Completed(Ticket, Result<Outcome, String>),
    /// Redraw only; the original Pending owns the authoritative live observation.
    SyncActivityChanged,
}

/// A context replacement closes admission immediately. Already admitted work
/// finishes against its captured endpoint/account before the shell stops Provider.
pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    let replaced = state.context != context;
    let task = semantic_adapter::transition(state, |state| set_context_inner(state, context));
    if replaced {
        state.semantic_revision = Some(OpaqueId::new());
    }
    task
}

/// Bind only the actual in-process Provider runtime owned by the shell.
pub fn set_context_with_native_controller(
    state: &mut State,
    context: Context,
    controller: centeral::service::ManagedSyncController,
) -> Task<Message> {
    let task = set_context(state, Some(context.clone()));
    state.native_runs.bind(Some(context), Some(controller));
    task
}

fn set_context_inner(state: &mut State, context: Option<Context>) -> Task<Message> {
    if !context.as_ref().is_some_and(|context| {
        state
            .suspended_draft
            .as_ref()
            .is_some_and(|draft| draft.account_id == context.account_id)
    }) {
        state.suspended_draft = None;
    }
    if state.context == context {
        return Task::none();
    }
    if context.is_some() {
        // A new Provider generation starts a fresh reporting interval. Repeated
        // None calls must keep the retiring generation's failure available.
        state.shutdown_error = None;
    }
    state.completed_queries.invalidate();
    state.native_runs.retire();
    state.startup_sync_pending = context.is_some();
    state.context = context;
    state.snapshot = None;
    state.draft = None;
    state.remove = None;
    state.confirm_account = None;
    state.sharing_review = None;
    state.mode_review = None;
    state.pending_setup_action = None;
    state.last_runs.clear();
    state.show_review_only = false;
    state.overview_folder = None;
    clear_compact_inspection(state);
    state.expanded_folder_details.clear();
    state.expanded_preserved_copies.clear();
    state.error = None;
    state.background_error = None;
    state.notice = None;
    restore_suspended_draft(state);
    if state.pending.is_none() && state.context.is_some() {
        begin(state, "Loading folders", Operation::Load)
    } else {
        Task::none()
    }
}

/// Suspend a runtime restart without discarding this account's unfinished form.
/// Explicit sign-out uses `set_context(None)` and discards even a suspended form.
pub fn suspend_context(state: &mut State) -> Task<Message> {
    if let (Some(context), Some(draft)) = (&state.context, state.draft.take()) {
        state.suspended_draft = Some(SuspendedDraft {
            account_id: context.account_id.clone(),
            draft,
            save_ticket: state
                .pending
                .as_ref()
                .filter(|pending| pending.saves_draft)
                .map(|pending| pending.ticket.clone()),
        });
    }
    let suspended = state.suspended_draft.take();
    let task = set_context(state, None);
    state.suspended_draft = suspended;
    task
}

fn restore_suspended_draft(state: &mut State) {
    if state.pending.is_none()
        && state.context.is_some()
        && let Some(draft) = state.suspended_draft.take()
        && state
            .context
            .as_ref()
            .is_some_and(|context| context.account_id == draft.account_id)
    {
        let mut draft = draft.draft;
        state.sequence = state.sequence.wrapping_add(1);
        draft.review_id = state.sequence;
        state.draft = Some(draft);
    }
}

/// Consume only an already-owned authenticated connection observation.
pub fn observe_completed_connections(
    state: &mut State,
    context: &Context,
    records: &[centeral_sdk::protocol::ConnectionMetricRecord],
    started: std::time::Instant,
) {
    completed_query::observed_connections(state, context, records, started);
}

pub fn leave_device_reports(state: &mut State) {
    state.completed_queries.invalidate();
}

pub fn is_quiescent(state: &State) -> bool {
    state.completed_queries.joined() && state.pending.is_none()
}

/// Escape dismisses only a local review. Admitted work keeps its owner and result.
pub fn dismiss_overlay(state: &mut State) -> Option<Task<Message>> {
    let message = if let Some(review) = &state.sharing_review {
        Message::CancelSharing(review.id)
    } else if let Some(review) = &state.mode_review {
        Message::CancelMode(review.id, review.expected.clone())
    } else if let Some(action) = &state.pending_setup_action {
        Message::CancelCreationReview(action.id(), action.expected().clone())
    } else if state.draft.is_some() {
        Message::CancelDraft
    } else if state.remove.is_some() {
        Message::CancelRemove
    } else if state.confirm_account.is_some() {
        Message::CancelConfirmAccount
    } else {
        return None;
    };
    if state.pending.is_some()
        && !(matches!(&message, Message::CancelDraft) && draft_editable(state))
    {
        return None;
    }
    Some(update(state, message))
}

pub fn awaiting_initial_context(state: &State) -> bool {
    state.context.is_none()
        && state.snapshot.is_none()
        && state.pending.is_none()
        && state.error.is_none()
        && state.background_error.is_none()
        && state.shutdown_error.is_none()
}

/// Whether the current folder status needs attention after lifecycle priority.
pub fn needs_attention(state: &State) -> bool {
    state.pending.is_none()
        && state.context.is_some()
        && (state.error.is_some()
            || state.background_error.is_some()
            || state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.discovery_error.is_some()
                    || snapshot.pending_error.is_some()
                    || !snapshot.pending_creations.is_empty()
            }))
}

pub fn status_label(state: &State) -> String {
    if let Some(pending) = &state.pending {
        return if state.context.is_some() {
            pending.label.into()
        } else {
            "Finishing folder sync".into()
        };
    }
    if state.context.is_none() {
        return "Stopped".into();
    }
    if needs_attention(state) {
        return "Needs attention".into();
    }
    let Some(snapshot) = &state.snapshot else {
        return "Folders not loaded".into();
    };
    let own = snapshot
        .sets
        .iter()
        .filter(|set| eligible(state, set))
        .count();
    let active = snapshot
        .sets
        .iter()
        .filter(|set| eligible(state, set) && set.enabled)
        .count();
    if active > 0 {
        let suffix = if active == 1 { "" } else { "s" };
        format!("Automatic sync ({active} folder{suffix})")
    } else if own > 0 {
        "Paused".into()
    } else if snapshot.sets.iter().any(|set| set.account_id.is_none()) {
        "Review saved folders".into()
    } else {
        "No folders for this account".into()
    }
}

/// Report a failed retiring operation without holding Provider teardown open.
/// Quiescence independently means the admitted task has already returned.
pub fn shutdown_error(state: &State) -> Option<&str> {
    state
        .shutdown_error
        .as_ref()
        .map(|(_, error)| error.as_str())
}

pub fn subscription(state: &State) -> Subscription<Message> {
    if state.context.is_some() {
        iced::time::every(AUTO_SYNC_INTERVAL).map(|_| Message::Tick)
    } else {
        Subscription::none()
    }
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    let message = match message {
        Message::FolderOverviewAction {
            account,
            generation,
            expected,
            inspection,
            action,
        } => {
            if !overview_folder_current(state, &account, generation, &expected)
                || selected_inspector_folder(state) != Some(&expected)
                || inspection != state.compact_inspection
            {
                return Task::none();
            }
            *action
        }
        message => message,
    };
    if !row_action_visible(state, &message) {
        return Task::none();
    }
    let catalog_may_change = matches!(
        &message,
        Message::Refresh
            | Message::Sync(_)
            | Message::SyncAll
            | Message::Completed(..)
            | Message::SharingApplied(..)
    );
    let task = semantic_adapter::transition(state, |state| {
        let task = update_inner(state, message);
        let retired = state.compact_folder.is_some() && selected_compact_folder(state).is_none();
        if retired {
            clear_compact_inspection(state);
        }
        completed_query::retire_hidden(state);
        if retired {
            Task::batch([task, restore_compact_folder_focus(state)])
        } else {
            task
        }
    });
    if state.show_review_only && catalog_may_change {
        let region = control_id(state, "review-filter-region");
        let fallback = control_id(state, "review-filter");
        return Task::batch([
            task,
            super::super::app_navigation::restore_missing_focus_and_reveal(
                iced::widget::Id::new("files-content"),
                region.into(),
                fallback.into(),
            ),
        ]);
    }
    task
}

fn update_inner(state: &mut State, message: Message) -> Task<Message> {
    let editable_draft_action = matches!(
        &message,
        Message::Add | Message::Attach(_) | Message::CancelDraft
    ) && draft_editable(state);
    match message {
        Message::CompletedViews(message) => return completed_query::update(state, message),
        Message::SyncActivityChanged => return Task::none(),
        Message::SetReviewFilter {
            account,
            generation,
            enabled,
        } => {
            if review_filter_current(state, &account, generation, enabled) {
                state.show_review_only = enabled;
                return super::super::app_navigation::discard_removed_folder_focus().chain(
                    keyboard::focus_if_present(control_id(state, "review-filter")),
                );
            }
            return Task::none();
        }
        Message::SelectOverviewFolder {
            account,
            generation,
            expected,
            compact,
        } => {
            if overview_folder_open_current(state, &account, generation, &expected, compact) {
                if compact {
                    state.compact_folder = Some(OverviewFolder::from_set(&expected));
                    state.compact_inspection = Some(OpaqueId::new());
                    return reveal_folder_overview_control(state, "folder-overview-back");
                }
                if !state
                    .overview_folder
                    .as_ref()
                    .is_some_and(|selection| selection == &OverviewFolder::from_set(&expected))
                {
                    leave_device_reports(state);
                }
                state.overview_folder = Some(OverviewFolder::from_set(&expected));
                return super::super::app_navigation::discard_removed_folder_focus().chain(
                    keyboard::focus_if_present(control_id(
                        state,
                        &format!("folder-overview:{}", expected.id),
                    )),
                );
            }
            return Task::none();
        }
        Message::BackToFolderOverview {
            account,
            generation,
            expected,
            inspection,
        } => {
            if compact_back_current(state, &account, generation, &expected, inspection) {
                clear_compact_inspection(state);
                return reveal_folder_overview_control(
                    state,
                    &format!("folder-overview:{}", expected.id),
                );
            }
            return Task::none();
        }
        Message::ToggleFolderDetails(expected) | Message::TogglePreservedCopies(expected)
            if !folder_disclosure_allowed(state, &expected) =>
        {
            return Task::none();
        }
        Message::ToggleFolderDetails(expected) => {
            state.completed_queries.invalidate();
            let failed = runs::needs_review(state, &expected);
            let actions = control_id(state, &format!("folder-actions:{}", expected.id));
            let opening = !state.expanded_folder_details.remove(&expected.id);
            if opening {
                state.expanded_folder_details.insert(expected.id.clone());
            }
            if failed {
                return super::super::app_navigation::reveal_region_with_context(
                    iced::widget::Id::new("files-content"),
                    iced::widget::Id::from(actions),
                    opening.then(|| {
                        (
                            iced::widget::Id::from(control_id(
                                state,
                                &format!("folder-title:{}", expected.id),
                            )),
                            iced::widget::Id::from(control_id(
                                state,
                                &format!("folder-error-body:{}", expected.id),
                            )),
                        )
                    }),
                );
            }
            return Task::none();
        }
        Message::TogglePreservedCopies(expected) => {
            if !state.expanded_preserved_copies.remove(&expected.id) {
                state.expanded_preserved_copies.insert(expected.id);
            }
            return Task::none();
        }
        Message::DraftModeSelected(id, mode) => return modes::draft_select(state, id, mode),
        Message::AskMode(expected) => return modes::ask(state, expected),
        Message::ModeSelected(id, expected, mode) => {
            return modes::select(state, id, expected, mode);
        }
        Message::CancelMode(id, expected) => return modes::cancel(state, id, expected),
        Message::ConfirmMode(id, expected, mode) => {
            return modes::confirm(state, id, expected, mode);
        }
        Message::AskCancelCreation(expected) => return pending_setup::ask_cancel(state, expected),
        Message::AskConfirmCreation(expected) => {
            return pending_setup::ask_confirm(state, expected);
        }
        Message::CancelCreationReview(id, expected) => {
            return pending_setup::cancel_review(state, id, expected);
        }
        Message::RetryCreation(expected) => {
            if no_form(state) && pending_setup::retryable(state, &expected) {
                return begin(
                    state,
                    "Resuming folder setup",
                    Operation::RetryCreation(expected),
                );
            }
            return Task::none();
        }
        Message::ConfirmCancelCreation(id, expected) => {
            if pending_setup::expected_cancel(state, id, &expected) {
                return begin(
                    state,
                    "Cancelling folder setup",
                    Operation::CancelCreation(expected),
                );
            }
            return Task::none();
        }
        Message::ConfirmCreation(id, expected) => {
            if pending_setup::expected_confirm(state, id, &expected) {
                return begin(
                    state,
                    "Confirming folder account",
                    Operation::ConfirmCreation(expected),
                );
            }
            return Task::none();
        }
        Message::ReviewPendingSharing(expected, group) => {
            return sharing::begin_pending_review(state, expected, group);
        }
        Message::ReviewSharing(set, group) => return sharing::begin_review(state, set, group),
        Message::ReviewUnsharing(set, group) => return sharing::begin_unsharing(state, set, group),
        Message::CancelSharing(id) => return sharing::cancel(state, id),
        Message::ConfirmSharing(id) => return sharing::confirm(state, id),
        Message::RefreshSharing(id) => return sharing::refresh(state, id),
        Message::SharingReviewed(ticket, result) => {
            return sharing::reviewed(state, ticket, *result);
        }
        Message::SharingApplied(ticket, id, result) => {
            return sharing::applied(state, ticket, id, result);
        }
        Message::Completed(ticket, result) => {
            let foreground_save = state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.saves_draft && pending.background.is_none());
            let admitted_sync_targets = state
                .pending
                .as_ref()
                .map(|pending| pending.sync_targets.clone())
                .unwrap_or_default();
            let resolves_background = state
                .pending
                .as_ref()
                .and_then(|pending| pending.resolves_background);
            let background = state
                .pending
                .as_ref()
                .and_then(|pending| pending.background);
            if !finish_ticket(state, &ticket) {
                return Task::none();
            }
            if state.context.as_ref() != Some(&ticket.context) {
                if result.as_ref().is_ok_and(|outcome| {
                    matches!(
                        outcome.completion,
                        Completion::SaveDraft | Completion::SetupRetained
                    )
                }) && state
                    .suspended_draft
                    .as_ref()
                    .is_some_and(|draft| draft.save_ticket.as_ref() == Some(&ticket))
                {
                    state.suspended_draft = None;
                }
                if state.context.is_none() {
                    let error = match result {
                        Err(error) => Some(error),
                        Ok(outcome) => outcome.error.or(outcome.snapshot.discovery_error),
                    };
                    if let Some(error) = error {
                        state.shutdown_error = Some((ticket.context.generation, error));
                    }
                }
                return reload_replacement(state);
            }
            match result {
                Ok(outcome) => {
                    let reveal_saved =
                        foreground_save && outcome.completion == Completion::SaveDraft;
                    let loaded = outcome.completion == Completion::Load;
                    let polled = outcome.completion == Completion::Poll;
                    let failed_attachment = if background == Some(BackgroundOperation::Sync) {
                        single_folder_sync_failure(&outcome)
                    } else {
                        None
                    };
                    state.snapshot = (!outcome.refresh_failed).then_some(outcome.snapshot);
                    state.native_runs.reconcile(
                        state.context.as_ref(),
                        state
                            .snapshot
                            .as_ref()
                            .map(|snapshot| snapshot.sets.as_slice()),
                    );
                    runs::record(state, &admitted_sync_targets, outcome.sync_runs);
                    match outcome.completion {
                        Completion::SaveDraft => state.draft = None,
                        Completion::RemoveAttachment => {
                            if let Some(removed) = state.remove.take()
                                && outcome.error.is_none()
                                && discovery_ready(state)
                                && state.snapshot.as_ref().is_some_and(|snapshot| {
                                    !snapshot.sets.iter().any(|set| set.id == removed.id)
                                })
                                && state
                                    .background_error
                                    .as_ref()
                                    .and_then(|error| error.failed_attachment.as_ref())
                                    .is_some_and(|attachment| attachment.matches(&removed))
                            {
                                state.background_error = None;
                            }
                        }
                        Completion::ConfirmAccount => state.confirm_account = None,
                        Completion::SetupRetained => {
                            state.draft = None;
                            state.confirm_account = None;
                        }
                        Completion::SetupFinished => state.pending_setup_action = None,
                        Completion::ModeChanged => state.mode_review = None,
                        Completion::Load | Completion::Poll | Completion::Refresh => {}
                    }
                    if let Some(notice) = outcome.notice
                        && (background.is_none() || state.error.is_none())
                        && !(state.notice.is_none()
                            && background == Some(BackgroundOperation::Sync)
                            && outcome.error.is_none()
                            && runs::single_unchanged_folder_visible(state, &admitted_sync_targets))
                    {
                        state.notice = Some(notice);
                    }
                    if outcome.error.is_none()
                        && discovery_ready(state)
                        && state
                            .background_error
                            .as_ref()
                            .is_some_and(|error| Some(error.kind) == resolves_background)
                    {
                        state.background_error = None;
                    }
                    let can_refresh_reports = outcome.error.is_none() && discovery_ready(state);
                    record_error(state, outcome.error, background, failed_attachment);
                    if reveal_saved {
                        return super::super::app_navigation::reveal_region_in(
                            iced::widget::Id::new("files-content"),
                            iced::widget::Id::from(control_id(
                                state,
                                &format!("save-result:{}", ticket.sequence),
                            )),
                        );
                    }
                    if (polled || (loaded && state.startup_sync_pending)) && discovery_ready(state)
                    {
                        state.startup_sync_pending = false;
                        if let Some(sets) = sync_targets(state) {
                            return begin_background(
                                state,
                                "Syncing folders",
                                Operation::SyncAll(sets),
                            );
                        }
                    }
                    if polled || resolves_background == Some(BackgroundOperation::Sync) {
                        if can_refresh_reports {
                            return completed_query::after_sync(state);
                        }
                        leave_device_reports(state);
                    }
                }
                Err(error) => {
                    leave_device_reports(state);
                    state.native_runs.invalidate(None);
                    runs::record(state, &admitted_sync_targets, Vec::new());
                    // A failed outer refresh can leave rows visible. Their old
                    // access/group observation must not become current again
                    // merely because the pending ticket has closed.
                    if let Some(snapshot) = &mut state.snapshot {
                        for available in &mut snapshot.available {
                            available.can_write = None;
                        }
                    }
                    record_error(state, Some(error), background, None);
                }
            }
        }
        Message::FolderChosen(ticket, folder) => {
            if !finish_ticket(state, &ticket) {
                return Task::none();
            }
            if state.context.as_ref() != Some(&ticket.context) {
                return reload_replacement(state);
            }
            if let (Some(draft), Some(folder)) = (&mut state.draft, folder) {
                draft.folder = Some(folder);
            }
        }
        Message::DismissError => {
            state.error = None;
            state.background_error = None;
            state.notice = None;
        }
        Message::ShowFeedback => {
            return iced::advanced::widget::operate(
                iced::advanced::widget::operation::scrollable::scroll_to(
                    iced::widget::Id::new("files-content"),
                    scrollable::AbsoluteOffset {
                        x: Some(0.0),
                        y: Some(0.0),
                    },
                ),
            );
        }
        Message::NameChanged(name) if draft_editable(state) => {
            if let Some(draft) = &mut state.draft {
                draft.name = name;
            }
        }
        Message::ToggleGroup(id, selected) if draft_editable(state) => {
            let permitted = state
                .snapshot
                .as_ref()
                .zip(state.context.as_ref())
                .is_some_and(|(snapshot, context)| {
                    snapshot.groups.iter().any(|group| {
                        group.id == id && can_share_new_space(group, &context.account_id)
                    })
                });
            if let Some(draft) = &mut state.draft {
                if !selected {
                    draft.groups.remove(&id);
                } else if permitted && draft.attach.is_none() {
                    draft.groups.insert(id);
                }
            }
        }
        _ if !editable_draft_action && (state.pending.is_some() || state.context.is_none()) => {}
        Message::Refresh => return begin(state, "Refreshing folders", Operation::Load),
        Message::Tick => {
            return begin_background(state, "Checking saved folders", Operation::Poll);
        }
        Message::Add if discovery_ready(state) && no_form(state) => {
            state.sequence = state.sequence.wrapping_add(1);
            state.draft = Some(Draft {
                review_id: state.sequence,
                ..Draft::default()
            });
            state.remove = None;
            state.error = None;
            return reveal_draft(state);
        }
        Message::Attach(id) if discovery_ready(state) && no_form(state) => {
            if let Some(available) = state
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.available.iter().find(|set| set.id == id))
                .cloned()
            {
                state.sequence = state.sequence.wrapping_add(1);
                state.draft = Some(Draft {
                    review_id: state.sequence,
                    name: available.name.clone(),
                    attach: Some(available),
                    ..Draft::default()
                });
                state.remove = None;
                state.error = None;
                return reveal_draft(state);
            }
        }
        Message::ChooseFolder => {
            if let (Some(draft), Some(context)) = (&state.draft, &state.context) {
                let review_id = draft.review_id;
                let context = context.clone();
                state.sequence = state.sequence.wrapping_add(1);
                let sequence = state.sequence;
                // This desktop app owns one main window. Resolve handles before
                // admission: Iced may omit the callback if that window closes.
                return iced::window::oldest().and_then(move |id| {
                    let context = context.clone();
                    iced::window::run(id, move |native| {
                        let dialog = (native.window_handle().is_ok()
                            && native.display_handle().is_ok())
                        .then(|| {
                            rfd::AsyncFileDialog::new()
                                .set_title("Choose a folder to synchronize")
                                .set_parent(&native)
                        });
                        Message::FolderPickerReady {
                            context,
                            review_id,
                            sequence,
                            dialog,
                        }
                    })
                });
            }
        }
        Message::FolderPickerReady {
            context,
            review_id,
            sequence,
            dialog,
        } => {
            if state.context.as_ref() != Some(&context)
                || state.sequence != sequence
                || state
                    .draft
                    .as_ref()
                    .is_none_or(|draft| draft.review_id != review_id)
            {
                return Task::none();
            }
            let Some(dialog) = dialog else {
                state.error =
                    Some("Could not open the folder chooser for this window. Try again.".into());
                return Task::none();
            };
            if let Some(ticket) = admit(state, "Choosing a folder", true) {
                return Task::perform(
                    async move {
                        let folder = dialog
                            .pick_folder()
                            .await
                            .map(|handle| handle.path().to_path_buf());
                        (ticket, folder)
                    },
                    |(ticket, folder)| Message::FolderChosen(ticket, folder),
                );
            }
        }
        Message::Save => {
            if let Err(error) = validate_draft(state) {
                state.error = Some(error);
            } else if let Some(draft) = state.draft.clone() {
                return begin(state, "Saving folder", Operation::Save(draft));
            }
        }
        Message::CancelDraft => {
            let Some(draft) = state.draft.take() else {
                return Task::none();
            };
            state.error = None;
            // Restore only an explicit local cancellation. Completion/restart
            // paths must not move keyboard focus. IDs include the Provider
            // generation, and an absent old ID leaves replacement focus intact.
            let origin = draft
                .attach
                .as_ref()
                .filter(|_| discovery_ready(state))
                .and_then(|available| {
                    state.snapshot.as_ref().and_then(|snapshot| {
                        snapshot
                            .available
                            .iter()
                            .any(|set| set.id == available.id)
                            .then(|| format!("attach:{}", available.id))
                    })
                });
            let region = origin.as_ref().map(|origin| {
                iced::widget::Id::from(control_id(state, &format!("available-context:{origin}")))
            });
            let origin = origin.unwrap_or_else(|| {
                if discovery_ready(state) {
                    "add"
                } else {
                    "refresh"
                }
                .into()
            });
            return super::super::app_navigation::return_to_control(
                iced::widget::Id::new("files-content"),
                iced::widget::Id::from(control_id(state, "cancel-return")),
                iced::widget::Id::from(control_id(state, &origin)),
                region,
                iced::widget::Id::new("files-pane-sync"),
            );
        }
        Message::Sync(id) => {
            if state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .sets
                    .iter()
                    .any(|set| set.id == id && eligible(state, set) && set.enabled)
            }) {
                let expected = owned_set(state, &id).unwrap().clone();
                return begin(state, "Syncing folder", Operation::Sync(vec![expected]));
            }
        }
        Message::SyncAll => {
            if let Some(ids) = sync_targets(state) {
                return begin(state, "Syncing folders", Operation::SyncAll(ids));
            }
        }
        Message::SetEnabled(id, enabled) => {
            if let Some(expected) = owned_set(state, &id).cloned() {
                return begin(
                    state,
                    "Saving sync preference",
                    Operation::Enabled(expected, enabled),
                );
            }
        }
        Message::AskRemove(id) if no_form(state) => {
            state.remove = manageable_set(state, &id).cloned();
            if state.remove.is_some() {
                state.remove_focus_wide = wide_folder_overview(state);
                state.remove_focus_inspection = state.compact_inspection;
                return super::super::app_navigation::reveal_region_in(
                    iced::widget::Id::new("files-content"),
                    control_id(state, "confirmation-description").into(),
                )
                .chain(keyboard::focus(control_id(state, "remove-cancel")));
            }
        }
        Message::CancelRemove => {
            if let Some(expected) = state.remove.take()
                && state.remove_focus_wide == wide_folder_overview(state)
                && state.remove_focus_inspection == state.compact_inspection
                && inspector_action_visible(state, &expected.id)
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .sets
                        .iter()
                        .filter(|set| set.id == expected.id)
                        .count()
                        == 1
                })
                && manageable_set(state, &expected.id)
                    .is_some_and(|current| current.same_attachment_configuration(&expected))
            {
                return keyboard::focus_if_present_in(
                    Some(iced::widget::Id::new(super::super::FOLDER_SYNC_FOCUS_SCOPE)),
                    control_id(state, &format!("remove:{}", expected.id)),
                );
            }
        }
        Message::ConfirmRemove => {
            if let Some(expected) = state.remove.clone() {
                if manageable_set(state, &expected.id)
                    .is_some_and(|current| current.same_attachment_configuration(&expected))
                {
                    return begin(state, "Removing attachment", Operation::Remove(expected));
                }
                state.remove = None;
                state.error = Some(
                    "The folder changed. Refresh and review it before removing its attachment."
                        .into(),
                );
            }
        }
        Message::AskConfirmAccount(id) if no_form(state) && discovery_ready(state) => {
            state.confirm_account = state
                .snapshot
                .as_ref()
                .and_then(|snapshot| {
                    snapshot
                        .sets
                        .iter()
                        .find(|set| set.id == id && set.account_id.is_none())
                })
                .cloned();
        }
        Message::CancelConfirmAccount => state.confirm_account = None,
        Message::ConfirmAccount => {
            if let Some(expected) = state.confirm_account.clone() {
                if manageable_set(state, &expected.id) == Some(&expected)
                    && expected.account_id.is_none()
                {
                    return begin(
                        state,
                        "Confirming folder account",
                        Operation::ConfirmAccount(expected),
                    );
                }
                state.confirm_account = None;
                state.error =
                    Some("This folder changed. Refresh and review its account again.".into());
            }
        }
        Message::FolderOverviewAction { .. } => return Task::none(),
        Message::Add
        | Message::Attach(_)
        | Message::AskRemove(_)
        | Message::AskConfirmAccount(_)
        | Message::NameChanged(_)
        | Message::ToggleGroup(_, _) => {}
    }
    Task::none()
}

fn admit(state: &mut State, label: &'static str, blocks_draft: bool) -> Option<Ticket> {
    if let Err(error) = managed_admission::check_owner(state) {
        state.error.get_or_insert(error);
        return None;
    }
    admit_inner(state, label, blocks_draft)
}

fn admit_inner(state: &mut State, label: &'static str, blocks_draft: bool) -> Option<Ticket> {
    if state.pending.is_some() {
        return None;
    }
    let context = state.context.clone()?;
    state.sequence = state.sequence.wrapping_add(1);
    let ticket = Ticket {
        sequence: state.sequence,
        context,
    };
    state.pending = Some(Pending {
        ticket: ticket.clone(),
        label,
        blocks_draft,
        saves_draft: false,
        background: None,
        resolves_background: None,
        sync_targets: Vec::new(),
        activity: runs::Activity::default(),
    });
    Some(ticket)
}

fn finish_ticket(state: &mut State, ticket: &Ticket) -> bool {
    if state
        .pending
        .as_ref()
        .is_none_or(|pending| pending.ticket != *ticket)
    {
        return false;
    }
    state.pending = None;
    true
}

fn reload_replacement(state: &mut State) -> Task<Message> {
    if state.context.is_some() {
        restore_suspended_draft(state);
        begin(state, "Loading folders", Operation::Load)
    } else {
        Task::none()
    }
}

#[derive(Clone, Debug)]
enum Operation {
    Load,
    Poll,
    Save(Draft),
    Sync(Vec<SyncSet>),
    SyncAll(Vec<SyncSet>),
    Enabled(SyncSet, bool),
    Remove(SyncSet),
    ConfirmAccount(SyncSet),
    Mode(SyncSet, SyncMode),
    RetryCreation(PendingSyncCreation),
    CancelCreation(PendingSyncCreation),
    ConfirmCreation(PendingSyncCreation),
}

fn begin(state: &mut State, label: &'static str, operation: Operation) -> Task<Message> {
    begin_at_config(state, label, operation, SyncEngine::default_config_dir())
}

fn begin_at_config(
    state: &mut State,
    label: &'static str,
    operation: Operation,
    config_root: PathBuf,
) -> Task<Message> {
    if let Err(error) = managed_admission::check(state, &operation) {
        state.error.get_or_insert(error);
        return Task::none();
    }
    let saves_draft = matches!(operation, Operation::Save(_));
    let resolves_background = match &operation {
        Operation::Load | Operation::Poll => Some(BackgroundOperation::Poll),
        Operation::SyncAll(_) => Some(BackgroundOperation::Sync),
        _ => None,
    };
    let ticket = if matches!(operation, Operation::Load | Operation::Poll) {
        // Bootstrap discovery is read-only and cannot claim a local folder.
        admit_inner(state, label, saves_draft)
    } else {
        admit(state, label, saves_draft)
    };
    let Some(ticket) = ticket else {
        return Task::none();
    };
    if let Some(pending) = state.pending.as_mut() {
        pending.saves_draft = saves_draft;
        pending.resolves_background = resolves_background;
        pending.sync_targets = match &operation {
            Operation::Sync(sets) | Operation::SyncAll(sets) => sets.clone(),
            _ => Vec::new(),
        };
    }
    if matches!(operation, Operation::Poll | Operation::SyncAll(_)) {
        state.completed_queries.pause_for_sync();
    } else {
        leave_device_reports(state);
    }
    state.native_runs.new_operation();
    match &operation {
        Operation::Sync(_) | Operation::SyncAll(_) | Operation::Load | Operation::Poll => {}
        _ => state.native_runs.invalidate(None),
    }
    let native_runs = state.native_runs.clone();
    let activity = state
        .pending
        .as_ref()
        .map(|pending| pending.activity.clone())
        .unwrap_or_default();
    Task::run(
        iced::stream::channel(2, async move |mut output| {
            let result = execute_at(
                &ticket.context,
                operation,
                config_root,
                &activity,
                &native_runs,
                &mut output,
            )
            .await;
            let _ = output.send(Message::Completed(ticket, result)).await;
        }),
        |message| message,
    )
}

fn begin_background(state: &mut State, label: &'static str, operation: Operation) -> Task<Message> {
    if state.pending.is_some() {
        return Task::none();
    }
    let kind = if matches!(operation, Operation::Poll) {
        BackgroundOperation::Poll
    } else {
        BackgroundOperation::Sync
    };
    let task = begin(state, label, operation);
    if let Some(pending) = state.pending.as_mut() {
        pending.background = Some(kind);
    }
    task
}

fn single_folder_sync_failure(outcome: &Outcome) -> Option<OverviewFolder> {
    let [run] = outcome.sync_runs.as_slice() else {
        return None;
    };
    let error = run.result.as_ref().err()?;
    // A sync outcome can also include a refresh failure or another operation-wide
    // message. Retire only a banner consisting entirely of this exact run error.
    (outcome.error.as_deref() == Some(folder_sync_error(&run.expected, error).as_str()))
        .then(|| OverviewFolder::from_set(&run.expected))
}

fn folder_sync_error(set: &SyncSet, error: &str) -> String {
    format!("{}: {error}", set.name)
}

fn record_error(
    state: &mut State,
    error: Option<String>,
    background: Option<BackgroundOperation>,
    failed_attachment: Option<OverviewFolder>,
) {
    if let Some(kind) = background {
        if let Some(error) = error {
            state.background_error = Some(BackgroundError {
                kind,
                message: error,
                failed_attachment,
            });
        }
    } else {
        state.error = error;
    }
}

fn discovery_ready(state: &State) -> bool {
    state
        .context
        .as_ref()
        .zip(state.snapshot.as_ref())
        .is_some_and(|(context, snapshot)| {
            snapshot.account_id.as_deref() == Some(context.account_id.as_str())
                && snapshot.discovery_error.is_none()
        })
}

fn available_disclosure_current(state: &State, available: &AvailableSet) -> bool {
    state.pending.is_none()
        && available.can_write.is_some()
        && discovery_ready(state)
        && state
            .context
            .as_ref()
            .is_some_and(|context| context.account_id == available.account_id)
        && state.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .available
                .iter()
                .filter(|row| row.id == available.id)
                .count()
                == 1
                && snapshot.available.contains(available)
        })
}

fn available_access_label(state: &State, available: &AvailableSet) -> &'static str {
    match available_disclosure_current(state, available)
        .then_some(available.can_write)
        .flatten()
    {
        Some(true) => "Folder access: Read and write",
        Some(false) => "Folder access: Read only",
        None => "Folder access not confirmed",
    }
}

fn available_group_name(group: &GroupRecord) -> &str {
    if group.name.trim().is_empty() {
        "Unnamed group"
    } else {
        &group.name
    }
}

fn eligible(state: &State, set: &SyncSet) -> bool {
    state
        .context
        .as_ref()
        .is_some_and(|context| set.account_id.as_deref() == Some(context.account_id.as_str()))
}

fn owned_set<'a>(state: &'a State, id: &str) -> Option<&'a SyncSet> {
    state
        .snapshot
        .as_ref()?
        .sets
        .iter()
        .find(|set| set.id == id && eligible(state, set))
}

fn manageable_set<'a>(state: &'a State, id: &str) -> Option<&'a SyncSet> {
    state
        .snapshot
        .as_ref()?
        .sets
        .iter()
        .find(|set| set.id == id && (set.account_id.is_none() || eligible(state, set)))
}

fn no_form(state: &State) -> bool {
    state.draft.is_none()
        && state.remove.is_none()
        && state.confirm_account.is_none()
        && state.sharing_review.is_none()
        && state.mode_review.is_none()
        && state.pending_setup_action.is_none()
}

fn draft_editable(state: &State) -> bool {
    state.context.is_some()
        && state
            .pending
            .as_ref()
            .is_none_or(|pending| !pending.blocks_draft)
}

fn sync_targets(state: &State) -> Option<Vec<SyncSet>> {
    let ids = state
        .snapshot
        .as_ref()?
        .sets
        .iter()
        .filter(|set| eligible(state, set) && set.enabled)
        .cloned()
        .collect::<Vec<_>>();
    (!ids.is_empty()).then_some(ids)
}

fn validate_draft(state: &State) -> Result<(), String> {
    let draft = state
        .draft
        .as_ref()
        .ok_or_else(|| "Open a folder form first.".to_string())?;
    if !modes::draft_allowed(draft, draft.mode) {
        return Err(
            "A new sync space must publish its files. Choose Send and receive or Send only.".into(),
        );
    }
    if draft.name.trim().len() > 240 {
        return Err("Folder name is too long. Shorten it and try again.".into());
    }
    if draft.folder.is_none() {
        return Err("Choose a local folder to continue.".into());
    }
    if !discovery_ready(state) {
        return Err("Refresh the account and shared folders before saving.".into());
    }
    let context = state
        .context
        .as_ref()
        .ok_or_else(|| "Sign in before saving a folder.".to_string())?;
    let snapshot = state
        .snapshot
        .as_ref()
        .ok_or_else(|| "Refresh folders before saving.".to_string())?;
    if let Some(available) = &draft.attach {
        if available.account_id != context.account_id || !snapshot.available.contains(available) {
            return Err("This shared folder is no longer available. Cancel and refresh before attaching it.".into());
        }
    } else if !draft.groups.iter().all(|id| {
        snapshot
            .groups
            .iter()
            .any(|group| group.id == *id && can_share_new_space(group, &context.account_id))
    }) {
        return Err("A selected group is no longer available with admin access. Deselect it, or cancel and refresh.".into());
    }
    Ok(())
}

fn open_engine(context: &Context, config_root: PathBuf) -> Result<SyncEngine, String> {
    SyncEngine::open_with_provider_endpoint(config_root, context.endpoint.clone())
        .map_err(|error| error.to_string())
}

async fn snapshot(engine: &SyncEngine, context: &Context) -> Snapshot {
    let sets = engine.sets().to_vec();
    let (pending_creations, pending_error) = match engine.pending_creations() {
        Ok(pending) => (pending, None),
        Err(error) => (
            Vec::new(),
            Some(format!("Pending folder setup could not be read: {error}")),
        ),
    };
    match engine.discover().await {
        Ok(SyncDiscovery {
            account_id,
            groups,
            available,
        }) if account_id == context.account_id => Snapshot {
            sets,
            pending_creations,
            pending_error,
            account_id: Some(account_id),
            groups,
            available,
            discovery_error: None,
        },
        Ok(_) => Snapshot {
            sets,
            pending_creations,
            pending_error,
            account_id: None,
            groups: Vec::new(),
            available: Vec::new(),
            discovery_error: Some(
                "The active account changed. Return to this account before syncing.".into(),
            ),
        },
        Err(error) => Snapshot {
            sets,
            pending_creations,
            pending_error,
            account_id: None,
            groups: Vec::new(),
            available: Vec::new(),
            discovery_error: Some(error.to_string()),
        },
    }
}

fn ensure_owned<'a>(
    engine: &'a SyncEngine,
    context: &Context,
    id: &str,
) -> Result<&'a SyncSet, String> {
    let set = engine
        .sets()
        .iter()
        .find(|set| set.id == id)
        .ok_or_else(|| "This folder attachment no longer exists. Refresh folders.".to_string())?;
    if set.account_id.as_deref() != Some(context.account_id.as_str()) {
        return Err(
            "This attachment belongs to another account. Return to its account before changing it."
                .into(),
        );
    }
    Ok(set)
}

async fn execute_at(
    context: &Context,
    operation: Operation,
    config_root: PathBuf,
    activity: &runs::Activity,
    native_runs: &native_runs::Owners,
    output: &mut futures::channel::mpsc::Sender<Message>,
) -> Result<Outcome, String> {
    let mut engine = open_engine(context, config_root.clone())?;
    let mut completion = Completion::Refresh;
    let mut notice = None;
    let mut sync_runs = Vec::new();
    let mut completed_views = Vec::new();
    let mut errors = Vec::new();
    match operation {
        Operation::Load => completion = Completion::Load,
        Operation::Poll => completion = Completion::Poll,
        Operation::Save(draft) => {
            let retained_draft = draft.clone();
            let folder = draft
                .folder
                .ok_or_else(|| "Choose a folder before saving.".to_string())?;
            let groups = draft.groups.into_iter().collect();
            let result = match draft.attach {
                Some(available) if available.account_id == context.account_id => {
                    engine
                        .attach_set_for_account_with_mode(
                            &available, draft.name, folder, groups, draft.mode,
                        )
                        .await
                }
                Some(_) => return Err("The account for this shared folder changed.".into()),
                None => {
                    engine
                        .add_set_for_account_with_mode(
                            &context.account_id,
                            draft.name,
                            folder,
                            groups,
                            draft.mode,
                        )
                        .await
                }
            };
            match result {
                Ok(set) => {
                    completion = Completion::SaveDraft;
                    notice = Some(format!("{} is saved on this device.", set.name));
                    if let Err(error) = runs::sync(
                        activity,
                        &set,
                        output,
                        &mut engine,
                        native_runs,
                        context,
                        &mut completed_views,
                    )
                    .await
                    {
                        errors.push(format!("Folder saved; first sync did not finish: {error}. Use Sync now to retry."));
                    }
                }
                Err(error) => {
                    errors.push(error.to_string());
                    if engine.pending_creations().is_ok_and(|items| {
                        items.iter().any(|pending| {
                            retained_draft.folder.as_ref() == Some(&pending.set.local_root)
                                && pending.set.account_id.as_deref()
                                    == Some(context.account_id.as_str())
                                && pending.set.mode == retained_draft.mode
                                && pending
                                    .set
                                    .group_ids
                                    .iter()
                                    .cloned()
                                    .collect::<BTreeSet<_>>()
                                    == retained_draft.groups
                                && (retained_draft.name.trim().is_empty()
                                    || pending.set.name == retained_draft.name.trim())
                                && retained_draft
                                    .attach
                                    .as_ref()
                                    .is_none_or(|available| available.id == pending.set.id)
                        })
                    }) {
                        completion = Completion::SetupRetained;
                        notice = Some("Folder setup needs attention. Review pending setup below to continue or cancel it.".into());
                    }
                }
            }
        }
        Operation::Sync(ids) | Operation::SyncAll(ids) => {
            let mut report = SyncReport::default();
            let mut completed = 0_usize;
            for set in ids {
                if set.account_id.as_deref() != Some(context.account_id.as_str()) {
                    errors.push(format!("{} belongs to another account.", set.name));
                    continue;
                }
                if !set.enabled {
                    continue;
                }
                let result = runs::sync(
                    activity,
                    &set,
                    output,
                    &mut engine,
                    native_runs,
                    context,
                    &mut completed_views,
                )
                .await
                .map_err(|error| error.to_string());
                match &result {
                    Ok(current) => {
                        completed += 1;
                        report.uploaded += current.uploaded;
                        report.downloaded += current.downloaded;
                        report.deleted_local += current.deleted_local;
                        report.deleted_remote += current.deleted_remote;
                        report.conflicts += current.conflicts;
                        report
                            .preserved_local
                            .extend(current.preserved_local.iter().cloned());
                    }
                    Err(error) => errors.push(folder_sync_error(&set, error)),
                }
                let observed = engine
                    .sets()
                    .iter()
                    .find(|current| current.id == set.id)
                    .cloned();
                sync_runs.push(runs::Run {
                    expected: set,
                    observed,
                    result,
                });
            }
            notice = Some(sync_result_notice(completed, &report, !errors.is_empty()));
            if !report.preserved_local.is_empty() {
                errors.push(format!(
                    "Prior contents preserved for review: {}",
                    report.preserved_local.join("; ")
                ));
            }
        }
        Operation::Enabled(expected, enabled) => {
            ensure_owned(&engine, context, &expected.id)?;
            engine
                .set_enabled_expected(&expected, enabled)
                .map_err(|error| error.to_string())?;
            notice = Some(
                if enabled {
                    "Automatic sync enabled."
                } else {
                    "Automatic sync paused."
                }
                .into(),
            );
        }
        Operation::Remove(expected) => {
            if expected.account_id.is_some()
                && expected.account_id.as_deref() != Some(context.account_id.as_str())
            {
                return Err(
                    "Return to this folder's account before removing its attachment.".into(),
                );
            }
            engine
                .remove_set_expected(&expected)
                .map_err(|error| error.to_string())?;
            completion = Completion::RemoveAttachment;
            notice = Some("Attachment removed. Local files and shared copies were kept.".into());
        }
        Operation::ConfirmAccount(expected) => {
            match engine.confirm_account(&expected, &context.account_id).await {
                Ok(_) => {
                    completion = Completion::ConfirmAccount;
                    notice =
                        Some("Folder account confirmed. Automatic sync is now available.".into());
                }
                Err(error) => {
                    errors.push(error.to_string());
                    if engine.pending_creations().is_ok_and(|items| {
                        items.iter().any(|pending| {
                            pending.set.id == expected.id
                                && pending.set.local_root == expected.local_root
                                && pending.set.account_id.as_deref()
                                    == Some(context.account_id.as_str())
                        })
                    }) {
                        completion = Completion::SetupRetained;
                        notice = Some("Account setup needs attention. Review pending setup below to continue safely.".into());
                    }
                }
            }
        }
        Operation::Mode(expected, mode) => {
            // `modes::current` compared this entire Context to the review before
            // admission. Construct from that immutable endpoint, never reread an
            // endpoint file. SDK generation equality is the exact port/token pair.
            let provider_from_reviewed_endpoint = centeral_sdk::Client::connect_to_endpoint(
                centeralsync_core::APP_ID,
                context.endpoint.clone(),
            )
            .await
            .map_err(|error| error.to_string())?
            .pin_provider_generation()
            .await
            .map_err(|error| error.to_string())?;
            match engine
                .set_mode_expected_with_provider(&expected, mode, &provider_from_reviewed_endpoint)
                .await
            {
                Ok(_) => {
                    completion = Completion::ModeChanged;
                    notice = Some(format!(
                        "Sync direction changed to {}. Access permissions are unchanged.",
                        modes::label(mode)
                    ));
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        Operation::RetryCreation(expected) => match engine.retry_creation(&expected).await {
            Ok(set) => {
                completion = Completion::SetupFinished;
                notice = Some(format!(
                    "{} setup is complete. Automatic sync is {}.",
                    set.name,
                    if set.enabled { "enabled" } else { "paused" },
                ));
            }
            Err(error) => errors.push(error.to_string()),
        },
        Operation::CancelCreation(expected) => match engine.cancel_creation(&expected).await {
            Ok(()) => {
                completion = Completion::SetupFinished;
                notice = Some(if expected.restores_unconfirmed_attachment() && !expected.requires_account_confirmation() {
                    "Setup cancelled; the original unconfirmed attachment was restored. Local files and existing resources and grants were kept."
                } else { "Setup cancelled. Local files and existing resources and grants were kept." }.into());
            }
            Err(error) => errors.push(error.to_string()),
        },
        Operation::ConfirmCreation(expected) => {
            match engine
                .confirm_pending_creation(&expected, &context.account_id)
                .await
            {
                Ok(_) => {
                    completion = Completion::SetupFinished;
                    notice = Some("Account confirmed; folder setup is complete.".into());
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
    }
    // A follow-up read cannot turn a known committed operation into a retry.
    let refreshed = match open_engine(context, config_root) {
        Ok(engine) => Ok(snapshot(&engine, context).await),
        Err(failure) => Err(failure),
    };
    let mut outcome = finish_outcome(completion, notice, errors, refreshed);
    outcome.sync_runs = sync_runs;
    // No engine or follow-up read remains live when the completion is published.
    drop(engine);
    for report in completed_views {
        report.publish().await;
    }
    Ok(outcome)
}

fn sync_result_notice(completed: usize, report: &SyncReport, has_errors: bool) -> String {
    let folders = super::super::count_label(completed, "folder");
    if completed > 0 && !has_errors && runs::no_changes(report) {
        return format!("{folders} synced. No changes or conflicts.");
    }
    format!(
        "{folders} synced. {} uploaded, {} downloaded, {} deleted, {}.",
        report.uploaded,
        report.downloaded,
        report.deleted_local + report.deleted_remote,
        super::super::count_label(report.conflicts, "conflict"),
    )
}

fn finish_outcome(
    completion: Completion,
    notice: Option<String>,
    mut errors: Vec<String>,
    refreshed: Result<Snapshot, String>,
) -> Outcome {
    let (snapshot, refresh_failed) = match refreshed {
        Ok(snapshot) => (snapshot, false),
        Err(failure) => {
            errors.push(format!("Folder status could not be refreshed: {failure}. Choose Refresh to read current folders before taking another action."));
            // This inert placeholder is never mounted. Completed clears the old
            // snapshot, preserving completion/notice while disabling stale actions.
            (
                Snapshot {
                    sets: Vec::new(),
                    pending_creations: Vec::new(),
                    pending_error: None,
                    account_id: None,
                    groups: Vec::new(),
                    available: Vec::new(),
                    discovery_error: None,
                },
                true,
            )
        }
    };
    Outcome {
        sync_runs: Vec::new(),
        refresh_failed,
        snapshot,
        completion,
        notice,
        error: (!errors.is_empty()).then(|| errors.join("\n")),
    }
}

const WIDE_LOCAL_COUNTERS_MIN_WIDTH: f32 = 540.0;

fn local_run_result<'a>(detail: &str, report: Option<&SyncReport>) -> Element<'a, Message> {
    let stacked = |detail: String| text(detail).size(12).wrapping(text::Wrapping::WordOrGlyph);
    let Some(report) =
        report.filter(|report| report.conflicts == 0 && report.preserved_local.is_empty())
    else {
        return stacked(detail.to_owned()).into();
    };
    let detail = detail.to_owned();
    let counts = [
        format!("Uploaded: {}", report.uploaded),
        format!("Downloaded: {}", report.downloaded),
        format!("Local deletions: {}", report.deleted_local),
        format!("Remote deletions: {}", report.deleted_remote),
        format!("Conflicts: {}", report.conflicts),
    ];
    responsive(move |size| {
        if size.width < WIDE_LOCAL_COUNTERS_MIN_WIDTH {
            return stacked(detail.clone()).into();
        }
        let counters = iced::widget::Row::with_children(
            counts.iter().cloned().map(|count| stacked(count).into()),
        )
        .spacing(14)
        .wrap();
        iced::widget::column![
            stacked("Last run this session completed.".to_owned()),
            counters
        ]
        .spacing(3)
        .into()
    })
    .into()
}

pub fn view(app: &crate::app::State) -> Element<'_, Message> {
    let state = &app.files;
    let directory = app
        .feature_context
        .as_ref()
        .filter(|context| {
            state.context.as_ref() == Some(*context)
                && app.snapshot_loaded
                && app.public_key == context.account_id
                && app.feature_generation == context.generation
                && app.snapshot.local_public_key == context.account_id
        })
        .map(|_| &app.snapshot);
    responsive(move |size| view_at_width(state, &app.accessibility, directory, size.width < 720.0))
        .into()
}

fn reveal_draft(state: &State) -> Task<Message> {
    let Some(draft) = &state.draft else {
        return Task::none();
    };
    super::super::app_navigation::show_details_in(
        iced::widget::Id::new("files-content"),
        iced::widget::Id::from(control_id(
            state,
            &format!("draft-context:{}", draft.review_id),
        )),
        iced::widget::Id::from(control_id(state, "folder-name")),
    )
}

fn control_id(state: &State, name: &str) -> String {
    let (account, generation) = state
        .context
        .as_ref()
        .map(|context| (context.account_id.as_str(), context.generation))
        .unwrap_or(("", 0));
    format!("files:{account}:{generation}:{name}")
}

fn control(
    state: &State,
    owner: &Accessibility,
    id: &str,
    label: &str,
    eligible: bool,
    message: Message,
) -> Element<'static, Message> {
    control_with_style(state, owner, id, (label, None), eligible, message, None)
}

fn control_with_style(
    state: &State,
    owner: &Accessibility,
    id: &str,
    (label, identity): (&str, Option<&str>),
    eligible: bool,
    message: Message,
    style: Option<fn(&Theme, button::Status) -> button::Style>,
) -> Element<'static, Message> {
    let semantic_label = if matches!(&message, Message::SyncAll) && state.pending.is_none() {
        "Sync all automatic folders for this account".to_owned()
    } else if let Some(id) = identity {
        format!("{label}\n{id}")
    } else {
        label.to_owned()
    };
    // Group names can be a single long word. Keep their full captions inside
    // the button, including while a pending operation disables the action.
    let wrapping = match &message {
        Message::ReviewSharing(..)
        | Message::ReviewUnsharing(..)
        | Message::ReviewPendingSharing(..) => text::Wrapping::WordOrGlyph,
        _ => text::Wrapping::default(),
    };
    let available_while_pending = matches!(
        &message,
        Message::SetReviewFilter { .. } | Message::BackToFolderOverview { .. }
    ) || (matches!(
        &message,
        Message::Add | Message::Attach(_) | Message::CancelDraft
    ) && draft_editable(state));
    let action = (eligible
        && (available_while_pending || state.pending.is_none())
        && state.context.is_some())
    .then_some(message);
    let (title, detail, wrapping) = if id.starts_with("completed-check:") {
        let (title, detail) = label.split_once('\n').unwrap_or((label, ""));
        (
            title,
            Some(detail).filter(|s| !s.is_empty()),
            text::Wrapping::WordOrGlyph,
        )
    } else {
        (label, identity, wrapping)
    };
    let title = text(title.to_owned()).size(14).wrapping(wrapping);
    let label_text: Element<'static, Message> = match detail {
        Some(detail) => column![
            title,
            text(detail.to_owned())
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(crate::app::muted_text_style)
        ]
        .spacing(2)
        .into(),
        None => title.into(),
    };
    let content = button(label_text)
        .padding([9, 12])
        .on_press_maybe(action.clone());
    let content = if let Some(style) = style {
        content.style(style)
    } else if id == "remove-confirm" {
        content.style(button::danger)
    } else if matches!(id, "add" | "draft-save" | "account-confirm")
        || id.starts_with("sharing-confirm:")
        || id.starts_with("preserved-review:")
    {
        content.style(super::super::primary_button_style)
    } else if id.starts_with("folder-details:") || id.starts_with("enabled:") {
        content.style(folder_auxiliary_button_style)
    } else {
        content.style(super::super::subtle_button_style)
    };
    let keyboard = keyboard::keyboard_control_with_temporary_disable(
        control_id(state, id),
        action.clone(),
        !available_while_pending && eligible && state.pending.is_some() && state.context.is_some(),
        content,
    );
    semantic_adapter::annotated(
        state,
        owner,
        id,
        semantic_label,
        action.as_ref(),
        (ControlRole::Button, None),
        keyboard,
    )
}

fn folder_auxiliary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = super::super::subtle_button_style(theme, status);
    style.border.width = 0.0;
    if matches!(status, button::Status::Active | button::Status::Disabled) {
        style.background = None;
    }
    style
}

fn error_panel<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    let mut errors = Vec::new();
    if let Some(error) = &state.error {
        errors.push(error.as_str());
    }
    if let Some(error) = &state.background_error
        && !errors.contains(&error.message.as_str())
    {
        errors.push(error.message.as_str());
    }
    if errors.is_empty() {
        return Space::new().height(0).into();
    }
    let error = errors.join("\n\n");
    container(
        column![
            semantic_adapter::readable(state, "error-status", error.clone(), true, text(error)),
            semantic_adapter::annotated(
                state,
                owner,
                "dismiss-error",
                "Dismiss".into(),
                Some(&Message::DismissError),
                (ControlRole::Button, None),
                keyboard::keyboard_control(
                    control_id(state, "dismiss-error"),
                    Some(Message::DismissError),
                    button("Dismiss")
                        .on_press(Message::DismissError)
                        .style(super::super::subtle_button_style)
                )
            ),
        ]
        .spacing(8),
    )
    .padding(12)
    .style(super::super::inline_error_style)
    .into()
}

fn view_at_width<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    directory: Option<&'a centeral::service::UiSnapshot>,
    compact: bool,
) -> Element<'a, Message> {
    let has_error = state.error.is_some() || state.background_error.is_some();
    let has_confirmation = state.remove.is_some() || state.confirm_account.is_some();
    let has_form = state.draft.is_some()
        || has_confirmation
        || state.sharing_review.is_some()
        || state.mode_review.is_some()
        || state.pending_setup_action.is_some();
    let refresh = control(state, owner, "refresh", "Refresh", true, Message::Refresh);
    let add = control(
        state,
        owner,
        "add",
        "Add folder",
        discovery_ready(state) && no_form(state),
        Message::Add,
    );
    let sync = control(
        state,
        owner,
        "sync-all",
        if state.pending.is_some() {
            "Working..."
        } else {
            "Sync automatic folders"
        },
        sync_targets(state).is_some(),
        Message::SyncAll,
    );
    // Draft and confirmation actions stay pinned below the scrollable form.
    // Keep this slot, but remove unrelated actions while a form is open.
    let toolbar: Element<'_, Message> = if has_form {
        Space::new().height(0).into()
    } else {
        row![add, Space::new().width(Length::Fill), refresh, sync]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center)
            .into()
    };
    let feedback_gap = if compact { 8.0 } else { 16.0 };
    let section_gap = if compact { 8.0 } else { 12.0 };
    let progress: Element<'_, Message> = if let Some(pending) = &state.pending {
        let suffix = if state.context.is_none() {
            " - finishing before closing"
        } else {
            ""
        };
        let active_folder = runs::active_folder_status(state);
        let value = active_folder.unwrap_or_else(|| format!("{}{suffix}...", pending.label));
        semantic_adapter::readable(
            state,
            "progress-status",
            value.clone(),
            false,
            text(value)
                .size(13)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
        )
    } else {
        Space::new().height(0).into()
    };
    let notice: Element<'_, Message> = state
        .notice
        .as_ref()
        .map(|notice| {
            semantic_adapter::readable(
                state,
                "notice-status",
                notice.clone(),
                true,
                text(notice).size(14),
            )
        })
        .unwrap_or_else(|| Space::new().height(0).into());
    // `column!` removes zero-height children. Fixed slots retain draft widget state
    // while feedback changes, and conditional padding avoids gaps for empty slots.
    let draft: Element<'_, Message> = state
        .draft
        .as_ref()
        .map(|draft| view_draft(state, owner, draft, compact))
        .unwrap_or_else(|| Space::new().height(0).into());
    let confirmation = view_confirmation(state);
    // Keep a draft or sharing review focused on its selected folder and pinned
    // actions. The ordinary folder list returns unchanged when the form closes.
    let listing: Element<'_, Message> = if state.draft.is_some() || state.sharing_review.is_some() {
        Space::new().height(0).into()
    } else {
        view_listing(state, owner, directory, compact)
    };
    // Keep the cancellation anchor stable if completion changes the Save-result ID
    // before a queued return operation reaches the rebuilt widget tree.
    let content = scrollable(
        container(
            container(
                iced::widget::Column::from_vec(vec![
                    feedback_slot(progress, state.pending.is_some(), feedback_gap),
                    feedback_slot(error_panel(state, owner), has_error, feedback_gap),
                    feedback_slot(notice, state.notice.is_some(), feedback_gap),
                    feedback_slot(draft, state.draft.is_some(), feedback_gap),
                    feedback_slot(confirmation, has_confirmation, feedback_gap),
                    feedback_slot(
                        sharing::view(state),
                        state.sharing_review.is_some(),
                        feedback_gap,
                    ),
                    feedback_slot(
                        modes::view(state, owner),
                        state.mode_review.is_some(),
                        feedback_gap,
                    ),
                    feedback_slot(
                        pending_setup::confirmation(state),
                        state.pending_setup_action.is_some(),
                        feedback_gap,
                    ),
                    listing,
                ])
                .width(Length::Fill),
            )
            .id(control_id(
                state,
                &if no_form(state) && state.pending.is_none() && state.notice.is_some() {
                    format!("save-result:{}", state.sequence)
                } else {
                    "content-body".into()
                },
            )),
        )
        .id(control_id(
            state,
            if no_form(state) {
                "cancel-return"
            } else {
                "content-form"
            },
        )),
    )
    .id("files-content")
    .spacing(4)
    .height(Length::Fill);
    let feedback: Element<'_, Message> = if has_error {
        semantic_adapter::annotated(
            state,
            owner,
            "show-feedback",
            "Sync needs attention - show details".into(),
            Some(&Message::ShowFeedback),
            (ControlRole::Button, None),
            keyboard::keyboard_control(
                control_id(state, "show-feedback"),
                Some(Message::ShowFeedback),
                button("Sync needs attention - show details")
                    .on_press(Message::ShowFeedback)
                    .style(super::super::subtle_button_style),
            ),
        )
    } else {
        Space::new().height(0).into()
    };
    iced::widget::Column::from_vec(vec![
        feedback_slot(toolbar, !has_form, section_gap),
        feedback_slot(feedback, has_error, section_gap),
        content.into(),
        container(form_actions(state, owner))
            .width(Length::Fill)
            .padding(iced::Padding {
                top: if has_form { section_gap } else { 0.0 },
                ..iced::Padding::ZERO
            })
            .into(),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn feedback_slot<'a>(
    content: Element<'a, Message>,
    present: bool,
    gap: f32,
) -> Element<'a, Message> {
    container(content)
        .width(Length::Fill)
        .padding(iced::Padding {
            bottom: if present { gap } else { 0.0 },
            ..iced::Padding::ZERO
        })
        .into()
}

fn view_confirmation(state: &State) -> Element<'_, Message> {
    let description = if let Some(expected) = &state.remove {
        format!(
            "Remove {} from this device? {}. This stops synchronization here. Local files and shared copies are kept.",
            expected.name,
            expected.local_root.display()
        )
    } else if let Some(expected) = &state.confirm_account {
        format!(
            "Confirm the account for {}. {}. This saved attachment has not been assigned an account. Confirming enables synchronization with the current account. {}",
            expected.name,
            expected.local_root.display(),
            state
                .context
                .as_ref()
                .map(|c| c.account_id.as_str())
                .unwrap_or_default()
        )
    } else {
        String::new()
    };
    let contents = if let Some(expected) = &state.remove {
        column![
            text(format!("Remove {} from this device?", expected.name)).size(18),
            text(expected.local_root.display().to_string()).size(14),
            text("This stops synchronization here. Local files and shared copies are kept.")
                .size(14),
        ]
        .spacing(10)
    } else if let Some(expected) = &state.confirm_account {
        column![
            text(format!("Confirm the account for {}", expected.name)).size(18),
            text(expected.local_root.display().to_string()).size(14),
            text("This saved attachment has not been assigned an account. Confirming enables synchronization with the current account.").size(14),
            text(state.context.as_ref().map(|context| wrapped_id(&context.account_id)).unwrap_or_default()).size(12),
        ].spacing(10)
    } else {
        return Space::new().height(0).into();
    };
    semantic_adapter::group(
        state,
        "confirmation-description",
        description,
        container(contents)
            .id(control_id(state, "confirmation-description"))
            .padding(16)
            .width(Length::Fill)
            .style(super::super::elevated_surface_style),
    )
}

fn form_actions<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    if state.sharing_review.is_some() {
        return sharing::actions(state, owner);
    }
    if state.mode_review.is_some() {
        return modes::actions(state, owner);
    }
    if state.pending_setup_action.is_some() {
        return pending_setup::actions(state, owner);
    }
    let (cancel, confirm) = if state.draft.is_some() {
        (
            control(
                state,
                owner,
                "draft-cancel",
                "Cancel",
                true,
                Message::CancelDraft,
            ),
            control(
                state,
                owner,
                "draft-save",
                "Save and sync",
                validate_draft(state).is_ok(),
                Message::Save,
            ),
        )
    } else if state.remove.is_some() {
        (
            control(
                state,
                owner,
                "remove-cancel",
                "Cancel",
                true,
                Message::CancelRemove,
            ),
            control(
                state,
                owner,
                "remove-confirm",
                "Remove attachment",
                true,
                Message::ConfirmRemove,
            ),
        )
    } else if state.confirm_account.is_some() {
        (
            control(
                state,
                owner,
                "account-cancel",
                "Cancel",
                true,
                Message::CancelConfirmAccount,
            ),
            control(
                state,
                owner,
                "account-confirm",
                "Confirm account",
                discovery_ready(state),
                Message::ConfirmAccount,
            ),
        )
    } else {
        return Space::new().height(0).into();
    };
    row![Space::new().width(Length::Fill), cancel, confirm]
        .spacing(8)
        .into()
}

fn folder_needs_review(state: &State, set: &SyncSet) -> bool {
    !eligible(state, set) || !set.preserved_copies.is_empty() || runs::needs_review(state, set)
}

fn attached_folder_visible(state: &State, id: &str) -> bool {
    !state.show_review_only
        || state.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .sets
                .iter()
                .any(|set| set.id == id && folder_needs_review(state, set))
        })
}

fn wide_folder_overview(state: &State) -> bool {
    state.overview_wide && has_overview_folders(state)
}

fn row_action_visible(state: &State, message: &Message) -> bool {
    let id = match message {
        Message::Sync(id)
        | Message::SetEnabled(id, _)
        | Message::AskRemove(id)
        | Message::AskConfirmAccount(id)
        | Message::ReviewSharing(id, _)
        | Message::ReviewUnsharing(id, _) => id,
        Message::CompletedViews(completed_query::QueryMessage::Identities(disclosure)) => {
            &disclosure.set.id
        }
        Message::ToggleFolderDetails(set)
        | Message::TogglePreservedCopies(set)
        | Message::AskMode(set)
        | Message::CompletedViews(completed_query::QueryMessage::Action(
            completed_query::Action::Devices(set) | completed_query::Action::Check(set, _),
        )) => &set.id,
        _ => return true,
    };
    inspector_action_visible(state, id)
}

fn inspector_action_visible(state: &State, id: &str) -> bool {
    if compact_overview(state) || (state.overview_wide && has_overview_folders(state)) {
        return selected_inspector_folder(state).is_some_and(|set| set.id == id);
    }
    attached_folder_visible(state, id)
}

fn review_filter_offered(state: &State, snapshot: &Snapshot) -> bool {
    state.show_review_only || snapshot.sets.len() >= 2
}

fn review_filter_current(state: &State, account: &str, generation: u64, enabled: bool) -> bool {
    state
        .context
        .as_ref()
        .is_some_and(|context| context.account_id == account && context.generation == generation)
        && state
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| review_filter_offered(state, snapshot))
        && no_form(state)
        && state.show_review_only != enabled
}

fn view_listing<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    directory: Option<&'a centeral::service::UiSnapshot>,
    compact: bool,
) -> Element<'a, Message> {
    let Some(context) = &state.context else {
        return semantic_adapter::readable(
            state,
            "sign-in-status",
            "Folder sync is unavailable until your account connection is ready.".into(),
            false,
            text("Folder sync is unavailable until your account connection is ready."),
        );
    };
    let Some(snapshot) = &state.snapshot else {
        let value = if state.pending.is_some() {
            "Loading folders..."
        } else {
            "Folders have not loaded. Choose Refresh to try again."
        };
        return semantic_adapter::readable(state, "load-status", value.into(), false, text(value));
    };
    let automatic = snapshot
        .sets
        .iter()
        .filter(|set| eligible(state, set) && set.enabled)
        .count();
    let review = snapshot
        .sets
        .iter()
        .filter(|set| folder_needs_review(state, set))
        .count();
    let mut value = format!(
        "{} set up here · {automatic} automatic",
        super::super::count_label(snapshot.sets.len(), "folder"),
    );
    if review != 0 {
        let verb = if review == 1 { "needs" } else { "need" };
        value.push_str(&format!(" · {review} {verb} sync review"));
    }
    let summary = semantic_adapter::readable(
        state,
        "folder-summary",
        value.clone(),
        false,
        text(value)
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(super::super::muted_text_style),
    );
    let summary: Element<'_, Message> = if review_filter_offered(state, snapshot) {
        let filter = control(
            state,
            owner,
            "review-filter",
            if state.show_review_only {
                "Show all folders"
            } else {
                "Show folders needing review"
            },
            no_form(state),
            Message::SetReviewFilter {
                account: context.account_id.clone(),
                generation: context.generation,
                enabled: !state.show_review_only,
            },
        );
        let filter = container(filter).id(control_id(state, "review-filter-region"));
        row![summary, filter]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center)
            .wrap()
            .into()
    } else {
        summary
    };
    // Keep the former heading slot stable; the selected tab names this section.
    let heading = Space::new().height(0).into();
    let mut body = iced::widget::Column::from_vec(vec![heading, summary]).spacing(6);
    if let Some(error) = &snapshot.discovery_error {
        body = body.push(semantic_adapter::readable(
            state,
            "discovery-status",
            error.clone(),
            true,
            text(error).style(error_text),
        ));
    }
    body = body.push(pending_setup::view(state, owner));
    if snapshot.sets.is_empty()
        && snapshot.pending_creations.is_empty()
        && snapshot.available.is_empty()
    {
        let guidance = "Add a folder to start syncing from this device.";
        body = body.push(semantic_adapter::group(
            state,
            "empty-folders",
            format!("No folders attached. {guidance}"),
            container(
                column![
                    text("No folders attached").size(18),
                    text(guidance)
                        .size(14)
                        .style(super::super::muted_text_style),
                ]
                .spacing(8),
            )
            .padding(20)
            .width(Length::Fill)
            .style(super::super::elevated_surface_style),
        ));
    }
    let attached: Vec<_> = snapshot
        .sets
        .iter()
        .filter(|set| !state.show_review_only || folder_needs_review(state, set))
        .collect();
    if state.overview_wide && snapshot.sets.len() >= 3 && !attached.is_empty() {
        body = body.push(folder_dashboard(
            state, owner, directory, context, &attached,
        ));
    } else if compact_overview(state) && !attached.is_empty() {
        body = body.push(compact_folder_dashboard(
            state, owner, directory, context, &attached,
        ));
    } else {
        let mut cards = iced::widget::Column::new().spacing(6);
        let mut keys = Vec::new();
        let presentation = if compact {
            FolderPresentation::Compact
        } else {
            FolderPresentation::Card
        };
        for set in attached {
            keys.push(super::super::ManagementRowKey::Folder(
                context.generation,
                set.id.clone(),
            ));
            cards = cards.push(view_set(state, owner, directory, set, presentation));
        }
        if state.show_review_only && review == 0 {
            keys.push(super::super::ManagementRowKey::Empty);
            cards = cards.push(text("No attached folders need review.").size(14));
        }
        body = body.push(Element::new(super::super::ManagementRows {
            account: &context.account_id,
            tab: super::super::Tab::Files,
            keys,
            content: cards.into(),
        }));
    }
    if !snapshot.available.is_empty() {
        body = body.push(
            column![
                text("Available folders").size(20),
                text("Choose where to keep these shared folders on this device.")
                    .size(14)
                    .style(super::super::muted_text_style),
            ]
            .spacing(6),
        );
        for available in &snapshot.available {
            let access = available_access_label(state, available);
            let sharing = sharing::available_overview(state, available);
            let row_sharing = sharing.clone();
            // Size this row by its own content width, independently of the rest
            // of the Files page. The compact stack keeps all context readable.
            let row: Element<'_, Message> = responsive(move |size| {
                let name = column![
                    text(&available.name)
                        .size(17)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    text(format!(
                        "Not set up here for this account · Space ID: {}",
                        short_id(&available.id)
                    ))
                    .size(12)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .style(super::super::muted_text_style),
                    text(access).size(13).wrapping(text::Wrapping::WordOrGlyph),
                    text(row_sharing.clone())
                        .size(12)
                        .wrapping(text::Wrapping::WordOrGlyph)
                        .style(super::super::muted_text_style),
                ]
                .spacing(5)
                .width(Length::Fill);
                let attach = control(
                    state,
                    owner,
                    &format!("attach:{}", available.id),
                    "Choose local folder",
                    discovery_ready(state) && no_form(state),
                    Message::Attach(available.id.clone()),
                );
                if size.width < 560.0 {
                    column![name, attach].spacing(8).into()
                } else {
                    row![name, attach]
                        .spacing(16)
                        .align_y(iced::alignment::Vertical::Top)
                        .into()
                }
            })
            .height(Length::Shrink)
            .into();
            body = body.push(semantic_adapter::group(
                state,
                &format!("available-row:{}", available.id),
                format!(
                    "Available to set up here for this account: {}. Space ID: {}. {access}. {sharing}",
                    available.name, available.id
                ),
                container(row)
                    .id(control_id(state, &format!("available-context:attach:{}", available.id)))
                    .padding(if compact { 12 } else { 16 })
                    .width(Length::Fill)
                    .style(super::super::elevated_surface_style),
            ));
        }
    }
    body.into()
}

fn clear_compact_inspection(state: &mut State) {
    state.compact_folder = None;
    state.compact_inspection = None;
}

fn compact_back_current(
    state: &State,
    account: &str,
    generation: u64,
    expected: &SyncSet,
    inspection: OpaqueId,
) -> bool {
    state.compact_inspection == Some(inspection)
        && selected_compact_folder(state) == Some(expected)
        && overview_folder_current(state, account, generation, expected)
}

fn has_overview_folders(state: &State) -> bool {
    state
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.sets.len() >= 3)
}

fn compact_overview(state: &State) -> bool {
    state.overview_compact && !state.overview_wide && has_overview_folders(state)
}

pub(in crate::app) fn resize_compact_overview(state: &mut State, compact: bool) -> bool {
    let changed = std::mem::replace(&mut state.overview_compact, compact) != compact
        && has_overview_folders(state);
    if changed {
        clear_compact_inspection(state);
        state.semantic_revision = Some(OpaqueId::new());
        completed_query::retire_hidden(state);
    }
    changed
}

fn selected_compact_folder(state: &State) -> Option<&SyncSet> {
    let binding = state
        .compact_folder
        .as_ref()
        .filter(|_| compact_overview(state))?;
    let mut rows = state
        .snapshot
        .as_ref()?
        .sets
        .iter()
        .filter(|row| row.id == binding.id);
    let row = rows.next()?;
    (rows.next().is_none() && binding.matches(row) && attached_folder_visible(state, &row.id))
        .then_some(row)
}

fn selected_inspector_folder(state: &State) -> Option<&SyncSet> {
    if compact_overview(state) {
        return selected_compact_folder(state);
    }
    selected_overview_folder(state, &state.snapshot.as_ref()?.sets)
}

fn reveal_folder_overview_control(state: &State, name: &str) -> Task<Message> {
    let target = iced::widget::Id::from(control_id(state, name));
    super::super::app_navigation::show_details_in(
        iced::widget::Id::new("files-content"),
        target.clone(),
        target,
    )
}

fn restore_compact_folder_focus(state: &State) -> Task<Message> {
    let scroll = iced::widget::Id::new("files-content");
    let targets = ["review-filter", "refresh"]
        .map(|target| control_id(state, target).into())
        .to_vec();
    super::super::app_navigation::restore_missing_focus(
        iced::widget::Id::new(super::super::FOLDER_SYNC_FOCUS_SCOPE),
        targets,
    )
    .chain(super::super::keyboard::reveal_focused(Some(scroll)))
}

pub(in crate::app) fn resize_overview(state: &mut State, wide: bool) -> bool {
    let changed = std::mem::replace(&mut state.overview_wide, wide) != wide
        && state
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.sets.len() >= 3);
    if changed {
        completed_query::retire_hidden(state);
    }
    changed
}

pub(in crate::app) fn overview_resize_focus_targets(state: &State) -> Vec<iced::widget::Id> {
    if let Some(review) = &state.sharing_review {
        // The review replaces the listing and toolbar. Never fall through to targets
        // that might reappear if this resize operation outlives the review.
        if state.pending.is_some() || state.context.as_ref() != Some(&review.context) {
            return Vec::new();
        }
        return vec![control_id(state, &format!("sharing-cancel:{}", review.id)).into()];
    }
    let mut targets = Vec::new();
    if !compact_overview(state)
        && let Some(set) = state
            .snapshot
            .as_ref()
            .and_then(|snapshot| selected_overview_folder(state, &snapshot.sets))
    {
        let prefix = if state.overview_wide {
            "folder-overview"
        } else {
            "folder-details"
        };
        targets.push(control_id(state, &format!("{prefix}:{}", set.id)).into());
    }
    targets.push(control_id(state, "review-filter").into());
    targets.push(control_id(state, "refresh").into());
    targets
}

fn overview_folder_open_current(
    state: &State,
    account: &str,
    generation: u64,
    expected: &SyncSet,
    compact: bool,
) -> bool {
    compact == compact_overview(state)
        && (!compact || state.compact_inspection.is_none())
        && overview_folder_current(state, account, generation, expected)
}

fn overview_folder_current(
    state: &State,
    account: &str,
    generation: u64,
    expected: &SyncSet,
) -> bool {
    (state.overview_wide || compact_overview(state))
        && no_form(state)
        && state.context.as_ref().is_some_and(|context| {
            context.account_id == account && context.generation == generation
        })
        && state.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.sets.len() >= 3
                && snapshot
                    .sets
                    .iter()
                    .filter(|set| set.id == expected.id)
                    .eq(std::iter::once(expected))
        })
        && attached_folder_visible(state, &expected.id)
}

fn selected_overview_folder<'a>(state: &State, sets: &'a [SyncSet]) -> Option<&'a SyncSet> {
    sets.iter().find(|set| {
        (!state.show_review_only || folder_needs_review(state, set))
            && state
                .overview_folder
                .as_ref()
                .is_none_or(|selection| selection.matches(set))
            && sets
                .iter()
                .filter(|candidate| candidate.id == set.id)
                .count()
                == 1
    })
}

fn folder_review_text_style(theme: &iced::Theme, selected: bool, failed: bool) -> text::Style {
    use super::super::{mix_color, people_selected_row_style, quantized_text_contrast};
    let palette = theme.extended_palette();
    let accent = if failed {
        theme.palette().danger
    } else {
        palette.warning.base.color
    };
    let canvas = palette.background.base.color;
    let backgrounds = if selected {
        [button::Status::Active, button::Status::Hovered].map(|status| {
            match people_selected_row_style(theme, status).background {
                Some(iced::Background::Color(color)) => color,
                _ => canvas,
            }
        })
    } else {
        [canvas; 2]
    };
    // Readability takes precedence over the status hue in both row states.
    let color = [1.0, 0.75, 0.5, 0.25]
        .into_iter()
        .map(|weight| mix_color(palette.background.base.text, accent, weight))
        .find(|foreground| {
            backgrounds
                .iter()
                .all(|background| quantized_text_contrast(*foreground, *background) >= 4.5)
        });
    text::Style { color }
}

fn folder_overview_rows<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    context: &'a Context,
    attached: &[&'a SyncSet],
    compact: bool,
) -> Element<'a, Message> {
    use super::super::{ManagementRowKey, ManagementRows, Tab};
    let selected = selected_inspector_folder(state);
    let mut keys = Vec::new();
    let mut rows = iced::widget::Column::new().spacing(4).width(Length::Fill);
    for &set in attached {
        let active = selected == Some(set);
        let action = overview_folder_open_current(
            state,
            &context.account_id,
            context.generation,
            set,
            compact,
        )
        .then(|| Message::SelectOverviewFolder {
            account: context.account_id.clone(),
            generation: context.generation,
            expected: set.clone(),
            compact,
        });
        let id = format!("folder-overview:{}", set.id);
        let failed_run = runs::needs_review(state, set);
        let status = if set.account_id.is_none() {
            "Review account".to_owned()
        } else if !eligible(state, set) {
            "Other account".to_owned()
        } else if failed_run {
            runs::FAILED_RUN_LABEL.to_owned()
        } else if let Some(summary) = runs::summary(state, set) {
            summary
        } else if set.enabled && set.preserved_copies.is_empty() {
            match set.last_sync_ms {
                Some(timestamp) => {
                    let label = if compact {
                        "Last local sync"
                    } else {
                        "Local sync"
                    };
                    format!(
                        "Automatic · {label} {}",
                        super::super::relative_time(timestamp)
                    )
                }
                None => "Automatic · No local sync recorded".to_owned(),
            }
        } else if set.enabled {
            "Automatic sync".to_owned()
        } else {
            "Paused".to_owned()
        };
        let copies = match set.preserved_copies.len() {
            0 => String::new(),
            1 => " · 1 copy to review".to_owned(),
            count => format!(" · {count} copies to review"),
        };
        let detail = format!("{} · {status}{copies}", modes::label(set.mode));
        let name = if compact {
            compact_overview_name(state, set)
        } else {
            set.name.clone()
        };
        let label = if compact {
            format!(
                "{}. Local folder: {}. {detail}",
                set.name,
                set.local_root.display()
            )
        } else {
            format!("{}. {detail}", set.name)
        };
        let detail = text(detail)
            .size(12)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph);
        let detail = if folder_needs_review(state, set) {
            detail
                .size(13)
                .style(move |theme| folder_review_text_style(theme, active, failed_run))
        } else {
            detail
        };
        let title = text(name)
            .size(15)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph);
        let trailing_cue = compact && action.is_some();
        let (title, detail, right): (Element<'_, Message>, Element<'_, Message>, f32) =
            if trailing_cue {
                // Spend the original trailing padding on the cue, preserving both text widths.
                let cue = container(text("›").size(12)).center_x(10);
                let detail = container(detail)
                    .width(Length::Fill)
                    .padding(iced::Padding {
                        right: 10.0,
                        ..iced::Padding::ZERO
                    });
                (row![title, cue].into(), detail.into(), 0.0)
            } else {
                (title.into(), detail.into(), 10.0)
            };
        let button = button(column![title, detail].spacing(2))
            .width(Length::Fill)
            .padding(iced::Padding {
                top: 8.0,
                right,
                bottom: 8.0,
                left: 10.0,
            })
            .style(if active {
                super::super::people_selected_row_style
            } else {
                button::text
            })
            .on_press_maybe(action.clone());
        let keyboard = keyboard::keyboard_control(control_id(state, &id), action.clone(), button);
        keys.push(ManagementRowKey::Folder(context.generation, set.id.clone()));
        let row = semantic_adapter::annotated(
            state,
            owner,
            &id,
            label,
            action.as_ref(),
            (ControlRole::Button, (!compact).then_some(active)),
            keyboard,
        );
        rows = rows.push(if compact {
            container(row).id(control_id(state, &id)).into()
        } else {
            row
        });
    }
    Element::new(ManagementRows {
        account: &context.account_id,
        tab: Tab::Files,
        keys,
        content: rows.into(),
    })
}

fn selected_folder_inspector<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    directory: Option<&'a centeral::service::UiSnapshot>,
    context: &'a Context,
    compact: bool,
) -> Element<'a, Message> {
    use super::super::{ManagementRowKey, ManagementRows, Tab};
    let selected = selected_inspector_folder(state);
    let (key, inspector): (_, Element<'_, Message>) = if let Some(set) = selected {
        let card = view_set(
            state,
            owner,
            directory,
            set,
            if compact {
                FolderPresentation::CompactInspector
            } else {
                FolderPresentation::Inspector
            },
        )
        .map(move |action| Message::FolderOverviewAction {
            account: context.account_id.clone(),
            generation: context.generation,
            expected: set.clone(),
            inspection: state.compact_inspection,
            action: Box::new(action),
        });
        (
            ManagementRowKey::Folder(context.generation, set.id.clone()),
            card,
        )
    } else {
        (
            ManagementRowKey::Empty,
            text("Select a folder to view its status and actions.")
                .size(14)
                .into(),
        )
    };
    Element::new(ManagementRows {
        account: &context.account_id,
        tab: Tab::Files,
        keys: vec![key],
        content: column![inspector].into(),
    })
}

fn folder_dashboard<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    directory: Option<&'a centeral::service::UiSnapshot>,
    context: &'a Context,
    attached: &[&'a SyncSet],
) -> Element<'a, Message> {
    let list = folder_overview_rows(state, owner, context, attached, false);
    let inspector = selected_folder_inspector(state, owner, directory, context, false);
    row![
        container(list).width(320),
        container(inspector).width(Length::Fill)
    ]
    .spacing(14)
    .align_y(iced::alignment::Vertical::Top)
    .into()
}

fn compact_folder_dashboard<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    directory: Option<&'a centeral::service::UiSnapshot>,
    context: &'a Context,
    attached: &[&'a SyncSet],
) -> Element<'a, Message> {
    let (Some(set), Some(inspection)) = (selected_compact_folder(state), state.compact_inspection)
    else {
        return folder_overview_rows(state, owner, context, attached, true);
    };
    let back = control(
        state,
        owner,
        "folder-overview-back",
        "Back to folders",
        no_form(state),
        Message::BackToFolderOverview {
            account: context.account_id.clone(),
            generation: context.generation,
            expected: set.clone(),
            inspection,
        },
    );
    column![
        container(back).id(control_id(state, "folder-overview-back")),
        selected_folder_inspector(state, owner, directory, context, true)
    ]
    .spacing(6)
    .into()
}

fn compact_overview_name(state: &State, set: &SyncSet) -> String {
    let peers: Vec<_> = state
        .snapshot
        .iter()
        .flat_map(|snapshot| &snapshot.sets)
        .filter(|row| row.id != set.id && row.name == set.name)
        .collect();
    if peers.is_empty() {
        return set.name.clone();
    }
    let mut parent = set.local_root.as_path();
    while let Some(ancestor) = parent.parent() {
        let suffix = set
            .local_root
            .strip_prefix(ancestor)
            .expect("local ancestor");
        if !suffix.as_os_str().is_empty()
            && peers.iter().all(|row| !row.local_root.ends_with(suffix))
        {
            return format!("{} · …/{}", set.name, suffix.display());
        }
        parent = ancestor;
    }
    format!("{} · {}", set.name, set.local_root.display())
}

fn short_id(id: &str) -> String {
    let characters = id.chars().collect::<Vec<_>>();
    if characters.len() <= 16 {
        id.to_owned()
    } else {
        format!(
            "{}…{}",
            characters[..8].iter().collect::<String>(),
            characters[characters.len() - 4..]
                .iter()
                .collect::<String>(),
        )
    }
}

fn folder_disclosure_allowed(state: &State, expected: &SyncSet) -> bool {
    state.pending.is_none() && folder_disclosure_current(state, expected)
}

fn folder_disclosure_current(state: &State, expected: &SyncSet) -> bool {
    state.context.is_some()
        && no_form(state)
        && state
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.sets.contains(expected))
}

fn folder_path_label(path: &std::path::Path, allow_abbreviation: bool) -> String {
    let full = path.display().to_string();
    let components = path.components().collect::<Vec<_>>();
    if !allow_abbreviation || full.chars().count() <= 64 || components.len() <= 4 {
        full
    } else {
        // Elide only whole ancestors so parent and folder names remain intact.
        let mut abbreviated = components[..2].iter().collect::<PathBuf>();
        abbreviated.push("…");
        abbreviated.extend(&components[components.len() - 2..]);
        abbreviated.display().to_string()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FolderPresentation {
    Card,
    Compact,
    Inspector,
    CompactInspector,
}

fn inspector_field(label: &'static str, value: String) -> Element<'static, Message> {
    row![
        text(label)
            .size(12)
            .width(100)
            .style(super::super::muted_text_style),
        text(value)
            .size(13)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph),
    ]
    .spacing(10)
    .align_y(iced::alignment::Vertical::Top)
    .into()
}

fn view_set<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    directory: Option<&'a centeral::service::UiSnapshot>,
    set: &'a SyncSet,
    presentation: FolderPresentation,
) -> Element<'a, Message> {
    let inspector = matches!(
        presentation,
        FolderPresentation::Inspector | FolderPresentation::CompactInspector
    );
    let own = eligible(state, set);
    let unconfirmed = set.account_id.is_none();
    let details_open = state.expanded_folder_details.contains(&set.id);
    let details_available = folder_disclosure_allowed(state, set);
    let copies_open =
        !set.preserved_copies.is_empty() && state.expanded_preserved_copies.contains(&set.id);
    let status = if unconfirmed {
        "Confirm an account before syncing"
    } else if !own {
        "Return to this folder's account to manage it"
    } else if set.enabled {
        "Automatic sync every 30 seconds"
    } else {
        "Automatic sync paused"
    };
    let failed_run = runs::needs_review(state, set);
    let executing = runs::executing_current_folder(state, set);
    let prominent_run = own && !unconfirmed && (failed_run || executing);
    let badge = if unconfirmed {
        "Review account"
    } else if !own {
        "Other account"
    } else if failed_run {
        runs::FAILED_RUN_LABEL
    } else if executing {
        "Syncing now"
    } else if set.enabled {
        "Auto sync on"
    } else {
        "Auto sync paused"
    };
    let access_summary = sharing::overview(state, set);
    let run_status = runs::summary(state, set);
    let file_progress = runs::file_summary(state, set);
    let run_details = runs::details(state, set);
    let last_activity = set.last_sync_ms.map(super::super::relative_time);
    let activity = last_activity.as_ref().map_or_else(
        || "Not synced yet".to_owned(),
        |time| format!("Last sync activity {time}"),
    );
    let badge_label = text(badge).size(12);
    let badge_label = if failed_run && own && !unconfirmed {
        badge_label.style(super::super::error_status_text_style)
    } else {
        badge_label
    };
    let title = row![
        text(&set.name)
            .size(18)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
    ];
    // The selected list row and the recovery action already identify a failed run.
    let title = if inspector && failed_run && own && !unconfirmed {
        title
    } else {
        title.push(
            container(badge_label)
                .padding([4, 8])
                .style(super::super::surface_style),
        )
    }
    .width(Length::Fill)
    .spacing(10)
    .align_y(iced::alignment::Vertical::Center);
    let prioritize_recovery = matches!(presentation, FolderPresentation::Inspector)
        && own
        && failed_run
        && !details_open
        && folder_disclosure_allowed(state, set);
    let details_button = control_with_style(
        state,
        owner,
        &format!("folder-details:{}", set.id),
        (
            if details_open {
                "Hide details"
            } else if failed_run {
                "Review sync error"
            } else if own {
                "Details & sharing"
            } else {
                "Details"
            },
            None,
        ),
        // Pending work disables activation in control while retaining existing focus.
        folder_disclosure_current(state, set),
        Message::ToggleFolderDetails(set.clone()),
        prioritize_recovery.then_some(super::super::subtle_button_style),
    );
    let copies_summary: Element<'_, Message> = if set.preserved_copies.is_empty() {
        Space::new().height(0).into()
    } else {
        control(
            state,
            owner,
            &format!("preserved-review:{}", set.id),
            &format!(
                "{} {} ({})",
                if copies_open { "Hide" } else { "Review" },
                if set.preserved_copies.len() == 1 {
                    "copy"
                } else {
                    "copies"
                },
                set.preserved_copies.len()
            ),
            folder_disclosure_current(state, set),
            Message::TogglePreservedCopies(set.clone()),
        )
    };
    let actions: Element<'_, Message> = if own {
        row![
            control_with_style(
                state,
                owner,
                &format!("sync:{}", set.id),
                ("Sync now", None),
                set.enabled && no_form(state),
                Message::Sync(set.id.clone()),
                prioritize_recovery.then_some(folder_auxiliary_button_style),
            ),
            control(
                state,
                owner,
                &format!("enabled:{}", set.id),
                if set.enabled { "Pause" } else { "Resume" },
                no_form(state),
                Message::SetEnabled(set.id.clone(), !set.enabled)
            ),
            details_button,
            copies_summary,
        ]
        .spacing(8)
        .into()
    } else if unconfirmed {
        row![
            control(
                state,
                owner,
                &format!("account:{}", set.id),
                "Review account",
                discovery_ready(state) && no_form(state),
                Message::AskConfirmAccount(set.id.clone())
            ),
            details_button,
            copies_summary
        ]
        .spacing(8)
        .into()
    } else {
        row![details_button, copies_summary].spacing(8).into()
    };
    let preserved_details: Element<'_, Message> = if copies_open && !set.preserved_copies.is_empty()
    {
        let current_root = format!("Current local folder\n{}", set.local_root.display());
        let mut paths = column![
            text("Preserved local copies").size(15),
            text(current_root.clone()).size(13).wrapping(text::Wrapping::WordOrGlyph),
            text(
                "Relative paths use the folder root in effect when recorded. Copies may have moved or changed. No files are opened or changed here."
            )
            .size(13)
        ]
        .spacing(7);
        let mut recorded = Vec::new();
        for path in &set.preserved_copies {
            let label = if std::path::Path::new(path).is_absolute() {
                "Recorded absolute path"
            } else {
                "Recorded relative path"
            };
            paths = paths.push(
                column![
                    text(label).size(12).style(super::super::muted_text_style),
                    text(path).size(13).wrapping(text::Wrapping::WordOrGlyph),
                ]
                .spacing(3),
            );
            recorded.push(format!("{label}: {path}"));
        }
        semantic_adapter::group(
            state,
            &format!("preserved-details:{}", set.id),
            format!(
                "Preserved local copies for {}. {current_root}. Relative paths use the folder root in effect when recorded. Copies may have moved or changed. {}. No files are opened or changed here.",
                set.name,
                recorded.join("; ")
            ),
            container(paths)
                .padding(12)
                .width(Length::Fill)
                .style(super::super::surface_style),
        )
    } else {
        Space::new().height(0).into()
    };
    let details: Element<'_, Message> = if details_open {
        let groups = state
            .snapshot
            .as_ref()
            .filter(|_| own)
            .map_or(&[][..], |snapshot| snapshot.groups.as_slice());
        let captions = sharing::GroupCaptions::new(groups);
        let shared = if unconfirmed {
            "Confirm the account to review access".to_owned()
        } else if !own {
            "Return to this folder's account to review access".to_owned()
        } else if set.group_ids.is_empty() {
            "Your linked devices".to_owned()
        } else {
            format!(
                "Your devices + {}",
                set.group_ids
                    .iter()
                    .map(|id| match groups.iter().find(|group| group.id == *id) {
                        Some(group) => match captions.for_group(group) {
                            (name, Some(id)) => format!("{name} ({id})"),
                            (name, None) => name.to_owned(),
                        },
                        None => format!("Group {id}"),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let sharing_help = if discovery_ready(state) {
            "Choose a group to share this folder, or review current access. Changes require confirmation."
        } else {
            "Current group grants are unavailable. Refresh to review access; saved choices are not proof of current sharing."
        };
        let last_run: Element<'_, Message> = run_details
            .as_ref()
            .filter(|_| !failed_run)
            .map(|detail| local_run_result(detail, runs::successful_report(state, set)))
            .unwrap_or_else(|| Space::new().height(0).into());
        let mut sharing_body = iced::widget::Column::from_vec(vec![
            text(format!("Saved sharing requirements: {shared}"))
                .size(13)
                .wrapping(text::Wrapping::WordOrGlyph)
                .into(),
            text(sharing_help)
                .size(12)
                .style(super::super::muted_text_style)
                .into(),
        ])
        .width(Length::Fill)
        .spacing(8);
        if own && discovery_ready(state) {
            let mut shown = false;
            for group in groups {
                let count = sharing::granted_resources(group, set);
                let reviewable = sharing::reviewable_set(state, &set.id, &group.id).is_some();
                if count == 0 && !reviewable && !set.group_ids.contains(&group.id) {
                    continue;
                }
                shown = true;
                let (name, identity) = captions.for_group(group);
                let status = match count {
                    3 => "Shared",
                    0 => "Not shared",
                    _ => "Sharing needs attention",
                };
                // This can be the only grant row for a group the viewer cannot manage.
                // Identify the observed grant here, not just on an optional action button.
                let mut grant_label = format!("{name} · {status}");
                if let Some(id) = identity {
                    grant_label.push_str("\nGroup ID: ");
                    grant_label.push_str(id);
                }
                sharing_body = sharing_body.push(semantic_adapter::readable(
                    state,
                    &format!("group-grant:{}:{}:{}", set.id.len(), set.id, group.id),
                    grant_label.clone(),
                    false,
                    text(grant_label)
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                ));
                if reviewable {
                    let label = if count == 0 {
                        format!("Share with {name}")
                    } else if count < 3 {
                        format!("Repair sharing with {name}")
                    } else {
                        format!("Review sharing with {name}")
                    };
                    sharing_body = sharing_body.push(control_with_style(
                        state,
                        owner,
                        &format!("review-sharing:{}:{}", set.id, group.id),
                        (&label, identity),
                        no_form(state),
                        Message::ReviewSharing(set.id.clone(), group.id.clone()),
                        None,
                    ));
                }
                if count != 0 && sharing::can_review_unsharing(state, &set.id, &group.id) {
                    sharing_body = sharing_body.push(control_with_style(
                        state,
                        owner,
                        &format!("review-unsharing:{}:{}", set.id, group.id),
                        (&format!("Stop sharing with {name}"), identity),
                        no_form(state),
                        Message::ReviewUnsharing(set.id.clone(), group.id.clone()),
                        None,
                    ));
                } else if !reviewable {
                    let help = if !set.mode.publishes()
                        && state
                            .context
                            .as_ref()
                            .is_some_and(|context| can_share_new_space(group, &context.account_id))
                    {
                        "To add sharing, first choose a sending direction. Receive-only folders can still stop sharing."
                    } else {
                        "A current group admin can change sharing."
                    };
                    sharing_body = sharing_body.push(text(help).size(12));
                }
            }
            if !shown {
                sharing_body = sharing_body.push(text("No current group grants or groups you administer. Create or join a group in People, then refresh here.").size(12));
            }
        }
        // Keep peer status adjacent to the folder summary. The variable group
        // rows and optional local result retain their own slots across updates.
        let mut body = iced::widget::Column::from_vec(vec![
            completed_query::view(state, owner, set, directory),
            last_run,
            sharing_body.into(),
            text(format!("Local folder: {}", set.local_root.display()))
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph)
                .into(),
            text(format!("Space ID: {}", wrapped_id(&set.id)))
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph)
                .into(),
        ])
        .width(Length::Fill)
        .spacing(8);
        if own {
            body = body.push(control(
                state,
                owner,
                &format!("mode:{}", set.id),
                "Change direction",
                no_form(state),
                Message::AskMode(set.clone()),
            ));
        }
        body = body.push(control(
            state,
            owner,
            &format!("remove:{}", set.id),
            "Remove attachment",
            (own || unconfirmed) && no_form(state),
            Message::AskRemove(set.id.clone()),
        ));
        semantic_adapter::group(
            state,
            &format!("folder-details-body:{}", set.id),
            format!(
                "Folder details. Space ID {}. Saved sharing requirements: {shared}. {sharing_help} {}",
                set.id,
                run_details.as_deref().filter(|_| !failed_run).unwrap_or("")
            ),
            container(body)
                .padding(iced::Padding {
                    top: 8.0,
                    ..iced::Padding::new(12.0)
                })
                .width(Length::Fill)
                .style(super::super::surface_style),
        )
    } else {
        Space::new().height(0).into()
    };
    let failure: Element<'_, Message> = if details_open && failed_run {
        let detail = run_details.as_deref().unwrap_or_default();
        semantic_adapter::readable(
            state,
            &format!("folder-run-error:{}", set.id),
            detail.to_owned(),
            false,
            container(
                text(detail.to_owned())
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph)
                    .style(super::super::error_status_text_style),
            )
            .width(Length::Fill)
            .padding(iced::Padding {
                top: 8.0,
                ..iced::Padding::ZERO
            })
            .id(iced::widget::Id::from(control_id(
                state,
                &format!("folder-error-body:{}", set.id),
            ))),
        )
    } else {
        Space::new().height(0).into()
    };
    let title = container(title)
        .width(Length::Fill)
        .id(iced::widget::Id::from(control_id(
            state,
            &format!("folder-title:{}", set.id),
        )))
        .into();
    let action_row = container(actions)
        .id(iced::widget::Id::from(control_id(
            state,
            &format!("folder-actions:{}", set.id),
        )))
        .padding(iced::Padding {
            top: 8.0,
            ..iced::Padding::ZERO
        })
        .into();
    let run_summary = |active: bool| -> Element<'_, Message> {
        run_status
            .as_ref()
            .filter(|_| prominent_run == active && !failed_run)
            .map(|status| {
                container(
                    text(status.clone())
                        .size(if active { 14 } else { 12 })
                        .wrapping(text::Wrapping::WordOrGlyph),
                )
                .width(Length::Fill)
                .padding(iced::Padding {
                    top: 4.0,
                    ..iced::Padding::ZERO
                })
                .into()
            })
            .unwrap_or_else(|| Space::new().height(0).into())
    };
    let progress: Element<'_, Message> = file_progress
        .as_ref()
        .map(|progress| {
            container(
                text(progress.clone())
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
            )
            .width(Length::Fill)
            .padding(iced::Padding {
                top: 4.0,
                ..iced::Padding::ZERO
            })
            .into()
        })
        .unwrap_or_else(|| Space::new().height(0).into());
    let metadata = row![
        text(modes::label(set.mode))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
            .width(Length::Fill),
        text(activity.clone())
            .size(12)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(super::super::muted_text_style),
    ]
    .width(Length::Fill)
    .spacing(12)
    .align_y(iced::alignment::Vertical::Center);
    // Each presentation retains its action and disclosure slots across updates.
    let mut body: Vec<Element<'_, Message>> = if inspector {
        let fields = column![
            inspector_field("Sync", format!("{} · {status}", modes::label(set.mode))),
            inspector_field("Sharing", access_summary.clone()),
            inspector_field(
                "Last activity",
                last_activity.unwrap_or_else(|| "Not synced yet".to_owned()),
            ),
            inspector_field(
                "Local folder",
                folder_path_label(
                    &set.local_root,
                    presentation != FolderPresentation::CompactInspector
                        && (details_open || details_available)
                ),
            ),
        ]
        .spacing(4);
        // Keep the recovery action above fields that can wrap to many lines.
        vec![
            title,
            action_row,
            failure,
            run_summary(true),
            progress,
            run_summary(false),
            container(fields)
                .width(Length::Fill)
                .padding(iced::Padding {
                    top: 10.0,
                    ..iced::Padding::ZERO
                })
                .into(),
        ]
    } else {
        let path = container(
            text(folder_path_label(
                &set.local_root,
                details_open || details_available,
            ))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(super::super::muted_text_style),
        )
        .width(Length::Fill)
        .padding(iced::Padding {
            top: 4.0,
            ..iced::Padding::ZERO
        })
        .into();
        let schedule = if prominent_run {
            container(text(status).size(12).style(super::super::muted_text_style))
                .width(Length::Fill)
                .padding(iced::Padding {
                    top: 4.0,
                    ..iced::Padding::ZERO
                })
                .into()
        } else {
            Space::new().height(0).into()
        };
        let metadata = container(metadata)
            .width(Length::Fill)
            .padding(iced::Padding {
                top: 4.0,
                ..iced::Padding::ZERO
            })
            .into();
        let sharing = container(
            text(access_summary.clone())
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(super::super::muted_text_style),
        )
        .width(Length::Fill)
        .padding(iced::Padding {
            top: 4.0,
            ..iced::Padding::ZERO
        })
        .into();
        let mut body = vec![
            title,
            path,
            run_summary(true),
            progress,
            schedule,
            metadata,
            run_summary(false),
            action_row,
            failure,
            sharing,
        ];
        if executing && prominent_run {
            // Active phase and file progress precede the path during a run.
            body[1..4].rotate_left(1);
        }
        body
    };
    body.push(
        container(preserved_details)
            .padding(iced::Padding {
                top: if copies_open { 10.0 } else { 0.0 },
                ..iced::Padding::ZERO
            })
            .into(),
    );
    body.push(
        container(details)
            .padding(iced::Padding {
                top: if details_open { 10.0 } else { 0.0 },
                ..iced::Padding::ZERO
            })
            .into(),
    );
    let body = iced::widget::Column::from_vec(body)
        .width(Length::Fill)
        .spacing(0);
    semantic_adapter::group(
        state,
        &format!("attached-row:{}", set.id),
        format!(
            "{}. {}. {}. {}. Direction {}. {} recorded preserved copies. Folder details {}. Preserved copy details {}. {}. {} {access_summary}",
            set.name,
            set.local_root.display(),
            status,
            activity,
            modes::label(set.mode),
            set.preserved_copies.len(),
            if details_open {
                "expanded"
            } else {
                "collapsed"
            },
            if copies_open { "expanded" } else { "collapsed" },
            run_details
                .as_deref()
                .filter(|_| !failed_run)
                .or(run_status.as_deref())
                .unwrap_or("No run result recorded in this app session."),
            file_progress.as_deref().unwrap_or("")
        ),
        container(body)
            .padding(if presentation == FolderPresentation::Card {
                12
            } else {
                10
            })
            .width(Length::Fill)
            .style(super::super::elevated_surface_style),
    )
}

fn group_choice(
    state: &State,
    owner: &Accessibility,
    id: &str,
    label: String,
    selected: bool,
) -> Element<'static, Message> {
    let editable = draft_editable(state);
    let id = id.to_owned();
    let activation = editable.then(|| Message::ToggleGroup(id.clone(), !selected));
    let input_id = id.clone();
    let keyboard = keyboard::keyboard_control_with_temporary_disable(
        control_id(state, &format!("group:{id}")),
        activation.clone(),
        !editable && state.context.is_some(),
        checkbox(selected)
            .label(label.clone())
            .text_wrapping(text::Wrapping::WordOrGlyph)
            .on_toggle_maybe(
                editable.then_some(move |value| Message::ToggleGroup(input_id.clone(), value)),
            ),
    );
    semantic_adapter::annotated(
        state,
        owner,
        &format!("group:{id}"),
        label,
        activation.as_ref(),
        (ControlRole::CheckBox, Some(selected)),
        keyboard,
    )
}

fn view_draft<'a>(
    state: &'a State,
    owner: &Accessibility,
    draft: &'a Draft,
    compact: bool,
) -> Element<'a, Message> {
    let editable = draft_editable(state);
    let description = format!(
        "{}. Local folder: {}. {}",
        if draft.attach.is_some() {
            "Attach a shared folder"
        } else {
            "Add a folder"
        },
        draft
            .folder
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "Choose a folder".into()),
        draft
            .attach
            .as_ref()
            .map(|available| {
                let groups = sharing::available_groups(state, available)
                    .iter()
                    .map(|(group, status)| {
                        let name = available_group_name(group);
                        format!("Group: {name}. Group ID: {}. {status}.", group.id)
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(
                    "Shared space {}. Access account ID: {}. {}. {}. {groups}",
                    available.id,
                    available.account_id,
                    available_access_label(state, available),
                    sharing::available_overview(state, available),
                )
            })
            .unwrap_or_else(
                || "Share with groups. Your own linked devices already have access.".into()
            )
    );
    let mut form = column![
        text(if draft.attach.is_some() {
            "Attach a shared folder"
        } else {
            "Add a folder"
        })
        .size(18),
        text("Name (optional)").size(13),
        semantic_adapter::name_input(
            state,
            owner,
            text_input("Folder name", &draft.name)
                .id(control_id(state, "folder-name"))
                .style(super::super::text_input_style)
                .on_input_maybe(editable.then_some(Message::NameChanged))
                .on_submit_maybe(
                    (state.pending.is_none() && validate_draft(state).is_ok())
                        .then_some(Message::Save)
                )
        ),
        text("Local folder").size(13),
        text(draft.folder.as_ref().map_or_else(
            || "Choose a folder".into(),
            |path| path.display().to_string()
        ))
        .size(14)
        .wrapping(text::Wrapping::WordOrGlyph),
        control(
            state,
            owner,
            "choose-folder",
            "Choose folder",
            true,
            Message::ChooseFolder
        ),
    ]
    .spacing(if compact { 8 } else { 10 });
    form = form.push(modes::draft_options(state, owner, draft));
    if let Some(available) = &draft.attach {
        form = form
            .push(
                text(format!("Shared space {}", wrapped_id(&available.id)))
                    .size(12)
                    .wrapping(text::Wrapping::WordOrGlyph),
            )
            .push(
                text(format!(
                    "Access account ID: {}",
                    wrapped_id(&available.account_id)
                ))
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph),
            )
            .push(text(available_access_label(state, available)).size(13))
            .push(
                text(sharing::available_overview(state, available))
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        for (group, status) in sharing::available_groups(state, available) {
            let name = available_group_name(group);
            form = form.push(
                text(format!(
                    "Group: {name} — {status}\nGroup ID: {}",
                    wrapped_id(&group.id)
                ))
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
    } else {
        form = form
            .push(text("Groups to review").size(15))
            .push(text("Your linked devices already have access. Selected group sharing requires a separate review after saving.").size(13));
        if let (Some(snapshot), Some(context)) = (&state.snapshot, &state.context) {
            let captions = sharing::GroupCaptions::new(&snapshot.groups);
            let mut shown = BTreeSet::new();
            for group in &snapshot.groups {
                let permitted = can_share_new_space(group, &context.account_id);
                let selected = draft.groups.contains(&group.id);
                if permitted || selected {
                    shown.insert(group.id.clone());
                    let (name, identity) = captions.for_group(group);
                    let mut label = name.to_owned();
                    if !permitted {
                        label.push_str(" - admin access unavailable");
                    }
                    if let Some(id) = identity {
                        label.push('\n');
                        label.push_str(id);
                    }
                    form = form.push(group_choice(state, owner, &group.id, label, selected));
                }
            }
            for missing in draft.groups.difference(&shown) {
                form = form.push(group_choice(
                    state,
                    owner,
                    missing,
                    format!("Unavailable group {missing} - deselect to continue"),
                    true,
                ));
            }
        }
    }
    if let Err(error) = validate_draft(state) {
        // The empty folder affordance is already explicit; other validation needs
        // visible text because the pinned Save action is disabled until corrected.
        if draft.folder.is_some() || draft.name.trim().len() > 240 {
            form = form.push(semantic_adapter::readable(
                state,
                "draft-validation",
                error.clone(),
                true,
                text(error).size(14).style(error_text),
            ));
        }
    }
    semantic_adapter::group(
        state,
        "draft-description",
        description,
        container(form)
            .id(control_id(
                state,
                &format!("draft-context:{}", draft.review_id),
            ))
            .padding(if compact { 12 } else { 16 })
            .width(Length::Fill)
            .style(super::super::elevated_surface_style),
    )
}

fn wrapped_id(id: &str) -> String {
    // IDs are opaque; wrap their display without splitting a Unicode scalar.
    let mut display = String::with_capacity(id.len());
    for (index, character) in id.chars().enumerate() {
        if index > 0 && index % 16 == 0 {
            display.push(' ');
        }
        display.push(character);
    }
    display
}

fn error_text(theme: &Theme) -> text::Style {
    super::super::error_status_text_style(theme)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum RenderFixture {
    Empty,
    Loading,
    Error,
    Draft,
    UnavailableGroup,
}

#[cfg(test)]
pub(crate) fn render_fixture(kind: RenderFixture) -> State {
    let mut state = tests::ready();
    state.snapshot.as_mut().unwrap().sets.clear();
    if matches!(
        kind,
        RenderFixture::Draft | RenderFixture::Error | RenderFixture::UnavailableGroup
    ) {
        state.draft = Some(Draft {
            name: "Documents draft".into(),
            folder: Some(PathBuf::from("/unused/Documents")),
            ..Draft::default()
        });
    }
    match kind {
        RenderFixture::Loading => {
            state.snapshot = None;
            let _ = admit(&mut state, "Checking saved folders", false);
        }
        RenderFixture::Error => {
            state.error = Some(format!("{}FILES_ERROR_TAIL", "The folder could not finish syncing. Your draft and local files are kept. Review the connection and retry. ".repeat(8)));
        }
        RenderFixture::UnavailableGroup => {
            state.draft.as_mut().unwrap().groups.insert("b".repeat(64));
        }
        RenderFixture::Empty | RenderFixture::Draft => {}
    }
    state
}

/// Synthetic long form and catalog for the existing viewport regression; no I/O.
#[cfg(test)]
pub(crate) fn save_result_render_fixture() -> State {
    let mut state = render_fixture(RenderFixture::Draft);
    state.draft.as_mut().unwrap().name = "Saved viewport folder".into();
    let account_id = state.context.as_ref().unwrap().account_id.clone();
    let snapshot = state.snapshot.as_mut().unwrap();
    for index in 0..20 {
        snapshot.groups.push(GroupRecord {
            id: format!("{index:064x}"),
            name: format!("Synthetic group {index:02} for the scrollable Save form"),
            members: vec![centeral_sdk::protocol::GroupMember {
                public_key: account_id.clone(),
                role: centeral_sdk::protocol::GroupRole::Admin,
            }],
            resources: Vec::new(),
            created_at: 1,
        });
        snapshot.available.push(AvailableSet {
            id: format!("{:032x}", index + 100),
            name: format!("Existing available folder {index:02}"),
            account_id: account_id.clone(),
            can_write: Some(false),
        });
    }
    state
}

/// Model an already admitted Save worker reply, not an executed filesystem save.
/// Return two mismatched tickets before the exact accepted completion.
#[cfg(test)]
pub(crate) fn save_result_render_reply(state: &mut State) -> (Message, [Message; 2]) {
    assert!(state.pending.is_none());
    let draft = state.draft.clone().expect("owned presentation draft");
    let mut saved = tests::ready()
        .snapshot
        .unwrap()
        .sets
        .into_iter()
        .next()
        .unwrap();
    saved.name = draft.name;
    saved.local_root = draft.folder.expect("synthetic selected folder");
    saved.account_id = Some(state.context.as_ref().unwrap().account_id.clone());
    saved.mode = draft.mode;
    saved.group_ids = draft.groups.into_iter().collect();
    let mut snapshot = state
        .snapshot
        .clone()
        .expect("current presentation catalog");
    assert!(snapshot.sets.is_empty());
    snapshot.sets.push(saved.clone());
    let ticket = admit_inner(state, "Saving folder", true).expect("one admitted fixture Save");
    state.pending.as_mut().unwrap().saves_draft = true;
    let outcome = Outcome {
        refresh_failed: false,
        sync_runs: Vec::new(),
        snapshot,
        completion: Completion::SaveDraft,
        notice: Some(format!("{} is saved on this device.", saved.name)),
        error: None,
    };
    let mut wrong_sequence = ticket.clone();
    wrong_sequence.sequence = wrong_sequence.sequence.wrapping_add(1);
    let mut wrong_generation = ticket.clone();
    wrong_generation.context.generation = wrong_generation.context.generation.wrapping_add(1);
    let rejected = [
        Message::Completed(wrong_sequence, Ok(outcome.clone())),
        Message::Completed(wrong_generation, Ok(outcome.clone())),
    ];
    (Message::Completed(ticket, Ok(outcome)), rejected)
}

#[cfg(test)]
pub(crate) fn cancel_focus_fixture(generation: u64, available: bool) -> State {
    let mut state = render_fixture(RenderFixture::Empty);
    state.context.as_mut().unwrap().generation = generation;
    if available {
        state
            .snapshot
            .as_mut()
            .unwrap()
            .available
            .push(AvailableSet {
                id: "e".repeat(32),
                name: "Shared documents".into(),
                account_id: "a".repeat(64),
                can_write: Some(false),
            });
    }
    state
}

#[cfg(test)]
pub(crate) fn cancel_context_fixture(generation: u64, name: &str) -> State {
    let mut state = cancel_focus_fixture(generation, true);
    let available = &mut state.snapshot.as_mut().unwrap().available;
    available[0].name = name.into();
    available.push(AvailableSet {
        id: "f".repeat(32),
        name: "A different shared folder below the selected row".into(),
        account_id: "a".repeat(64),
        can_write: Some(false),
    });
    state
}

#[cfg(test)]
pub(crate) fn removal_focus_fixture() -> State {
    let mut state = tests::ready();
    let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
    drop(update(&mut state, Message::ToggleFolderDetails(expected)));
    state
}

#[cfg(test)]
pub(crate) fn pending_failure_fixture(context: Context, failure: &str) -> (State, Message) {
    let mut state = State::default();
    let pending = set_context(&mut state, Some(context));
    let ticket = state
        .pending
        .as_ref()
        .expect("fixture admission")
        .ticket
        .clone();
    drop(pending);
    (state, Message::Completed(ticket, Err(failure.into())))
}

/// Inspect actual operation feedback, including failures carried in a refreshed outcome.
#[cfg(test)]
pub(crate) fn queued_save_feedback(result: &Result<Outcome, String>) -> (bool, Option<&str>) {
    match result {
        Ok(outcome) => (
            outcome.completion == Completion::SaveDraft,
            outcome.error.as_deref(),
        ),
        Err(error) => (false, Some(error.as_str())),
    }
}

/// Admits the production Save future against isolated storage, without polling it.
#[cfg(test)]
pub(crate) fn queued_save_fixture(
    context: Context,
    config_dir: PathBuf,
    folder: PathBuf,
    name: &str,
) -> (State, Task<Message>) {
    let draft = Draft {
        name: name.into(),
        folder: Some(folder),
        ..Draft::default()
    };
    let mut state = State {
        context: Some(context),
        draft: Some(draft.clone()),
        ..State::default()
    };
    let task = begin_at_config(
        &mut state,
        "Saving folder",
        Operation::Save(draft),
        config_dir,
    );
    (state, task)
}

#[cfg(test)]
fn sharing_review_documents(
    root: &std::path::Path,
    capture: Option<&std::path::Path>,
) -> std::io::Result<PathBuf> {
    if let Some(folder) = capture {
        // Borrow this folder for the disabled set's read-only review. Never
        // create it, put engine state in it, or take responsibility for cleanup.
        if !folder.is_absolute() || !std::fs::metadata(folder)?.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected an absolute directory",
            ));
        }
        return folder.canonicalize();
    }
    let folder = root.join("documents");
    std::fs::create_dir_all(&folder)?;
    Ok(folder)
}

#[cfg(test)]
pub(crate) async fn sharing_render_fixture(
    pending_setup: bool,
) -> (tempfile::TempDir, State, Message) {
    // The accepted review paints the full saved folder path. Let paired capture
    // producers use the same real documents folder, not two random temp names.
    let documents =
        if !pending_setup && std::env::var_os("CENTERAL_MINIMUM_LAYOUT_CAPTURE_DIR").is_some() {
            std::env::var_os("CENTERAL_FILES_SHARING_CAPTURE_DOCUMENTS").map(PathBuf::from)
        } else {
            None
        };
    sharing_group_render_fixture_inner(
        pending_setup,
        true,
        false,
        0,
        SyncMode::SendReceive,
        documents,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn sharing_group_render_fixture(
    pending_setup: bool,
    configured_group: bool,
    revoke: bool,
) -> (tempfile::TempDir, State, Message) {
    sharing_group_render_fixture_inner(
        pending_setup,
        configured_group,
        revoke,
        if revoke { 3 } else { 0 },
        SyncMode::SendReceive,
        None,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn sharing_partial_group_render_fixture(
    revoke: bool,
) -> (tempfile::TempDir, State, Message) {
    sharing_group_render_fixture_inner(false, false, revoke, 1, SyncMode::SendReceive, None).await
}

#[cfg(test)]
pub(crate) async fn sharing_receive_only_revoke_fixture() -> (tempfile::TempDir, State, Message) {
    sharing_group_render_fixture_inner(false, true, true, 3, SyncMode::ReceiveOnly, None).await
}

#[cfg(test)]
async fn sharing_group_render_fixture_inner(
    pending_setup: bool,
    configured_group: bool,
    revoke: bool,
    grant_count: usize,
    mode: SyncMode,
    capture_documents: Option<PathBuf>,
) -> (tempfile::TempDir, State, Message) {
    assert!(
        capture_documents.is_none()
            || (!pending_setup && configured_group && !revoke && grant_count == 0)
    );
    assert!(!pending_setup || (configured_group && !revoke));
    assert!(grant_count <= 3);
    use centeral_sdk::protocol::{
        ConnectionPolicy, GroupAccessSnapshot, GroupMember, GroupRole, Request,
        ResourceAccessRecord, ResourceKey, ResourceKind, ResourceRecord, Response,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Fixture(Arc<Mutex<FixtureState>>);
    struct FixtureState {
        group: GroupAccessSnapshot,
        resources: Vec<ResourceRecord>,
        unexpected: usize,
        allow_setup: bool,
        registrations: usize,
    }
    impl centeral_sdk::Handler for Fixture {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            assert_eq!(app_id, centeralsync_core::APP_ID);
            let mut state = self.0.lock().unwrap();
            match request {
                Request::Ping => Response::Pong,
                Request::GetIdentity => Response::Identity {
                    public_key: "a".repeat(64),
                    connection_policy: ConnectionPolicy::Open,
                },
                Request::ListGroups => Response::Groups(vec![state.group.group.clone()]),
                Request::RegisterApp(registration) if state.allow_setup => {
                    state.registrations += 1;
                    Response::App(centeral_sdk::protocol::AppRecord {
                        id: app_id.into(),
                        display_name: registration.display_name,
                        protocols: registration.protocols,
                    })
                }
                Request::GetGroupAccessSnapshot { group_id }
                    if group_id == state.group.group.id =>
                {
                    Response::GroupAccessSnapshot(state.group.clone())
                }
                Request::ListResources => Response::Resources(state.resources.clone()),
                Request::GetResourceAccess {
                    resource_id,
                    expected_public_key,
                } => {
                    let found = state
                        .resources
                        .iter()
                        .find(|record| {
                            record.key.resource_id == resource_id
                                && record.public_key == expected_public_key
                        })
                        .unwrap();
                    Response::ResourceAccess(ResourceAccessRecord {
                        key: found.key.clone(),
                        public_key: found.public_key.clone(),
                        can_read: true,
                        can_write: true,
                        grants: vec![],
                    })
                }
                _ => {
                    state.unexpected += 1;
                    Response::Error {
                        code: "fixture_read_only".into(),
                        message: "No mutation is admitted by this presentation fixture".into(),
                    }
                }
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let documents = sharing_review_documents(&root, capture_documents.as_deref()).expect(
        "prepare review documents (capture override must be an existing absolute directory)",
    );
    let endpoint_path = root.join("endpoint.json");
    let mut group = GroupAccessSnapshot {
        group: GroupRecord {
            id: "be".repeat(32),
            name: "Owned review group".into(),
            members: (0..8)
                .map(|index| GroupMember {
                    public_key: if index == 0 {
                        "a".repeat(64)
                    } else {
                        format!("{index:02x}").repeat(32)
                    },
                    role: if index == 0 {
                        GroupRole::Admin
                    } else if index % 2 == 0 {
                        GroupRole::Member
                    } else {
                        GroupRole::Spectator
                    },
                })
                .collect(),
            resources: vec![ResourceKey {
                app_id: "fixture.browser".into(),
                resource_id: "extension-settings".into(),
            }],
            created_at: 1,
        },
        revision: "owned-review-revision".into(),
    };
    group.group.resources.extend(
        ["files", "manifest", "entries"]
            .into_iter()
            .take(grant_count)
            .map(|suffix| ResourceKey {
                app_id: centeralsync_core::APP_ID.into(),
                resource_id: format!("sync/{}/{suffix}", "11".repeat(16)),
            }),
    );
    let shared = Arc::new(Mutex::new(FixtureState {
        group: group.clone(),
        resources: Vec::new(),
        unexpected: 0,
        allow_setup: pending_setup,
        registrations: 0,
    }));
    let server = centeral_sdk::Server::bind(&endpoint_path, Fixture(shared.clone()))
        .await
        .unwrap();
    let endpoint: centeral_sdk::Endpoint =
        serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut server_task = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let owned = shared.clone();
    let config_dir = root.join("sync-config");
    let context = Context {
        account_id: "a".repeat(64),
        generation: 7,
        endpoint,
        config_dir: root.join("provider-config"),
    };
    let mut exercise = tokio::spawn(async move {
        let mut engine =
            SyncEngine::open_with_endpoint(config_dir.clone(), endpoint_path.clone()).unwrap();
        // Load a real pre-mode attachment for the active case. The pending case
        // is created through the public staged-attachment API below.
        let set: SyncSet = serde_json::from_value(serde_json::json!({
            "id": "11".repeat(16), "name": "Owned documents",
            "local_root": documents, "account_id": context.account_id,
            "group_ids": if configured_group { vec![group.group.id.clone()] } else { vec![] }, "enabled": false,
            "mode": mode, "resource_creation_pending": false
        }))
        .unwrap();
        if !pending_setup {
            drop(engine);
            let path = config_dir.join("config.json");
            let mut legacy: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let mut entry = serde_json::to_value(&set).unwrap();
            if mode == SyncMode::SendReceive {
                entry.as_object_mut().unwrap().remove("mode");
            }
            entry
                .as_object_mut()
                .unwrap()
                .remove("resource_creation_pending");
            legacy["sets"] = if mode == SyncMode::SendReceive {
                serde_json::json!([entry])
            } else {
                serde_json::json!({"version": 2, "items": [entry]})
            };
            std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
            engine =
                SyncEngine::open_with_endpoint(config_dir.clone(), endpoint_path.clone()).unwrap();
            assert_eq!(engine.sets(), std::slice::from_ref(&set));
        }
        let metadata = std::collections::BTreeMap::from([
            ("centeralsync.set_id".into(), set.id.clone()),
            ("centeralsync.name".into(), set.name.clone()),
            ("centeralsync.alpha".into(), "true".into()),
        ]);
        owned.lock().unwrap().resources = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (suffix, kind))| ResourceRecord {
            key: ResourceKey {
                app_id: centeralsync_core::APP_ID.into(),
                resource_id: format!("sync/{}/{suffix}", set.id),
            },
            display_name: set.name.clone(),
            kind,
            public_key: format!("{:02x}", index + 10).repeat(32),
            metadata: metadata.clone(),
        })
        .collect();
        let pending = if pending_setup {
            let available = AvailableSet {
                id: set.id.clone(),
                name: set.name.clone(),
                account_id: context.account_id.clone(),
                can_write: None,
            };
            let error = engine
                .attach_set_for_account_with_mode(
                    &available,
                    &set.name,
                    set.local_root.clone(),
                    set.group_ids.clone(),
                    centeralsync_core::SyncMode::SendReceive,
                )
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                centeralsync_core::Error::SharingReviewRequired { .. }
            ));
            let pending = engine.pending_creations().unwrap().pop().unwrap();
            assert!(pending.ready_for_sharing());
            assert!(engine.sets().is_empty());
            Some(pending)
        } else {
            None
        };
        owned.lock().unwrap().allow_setup = false;
        let registrations = owned.lock().unwrap().registrations;
        let paths = [
            config_dir.join("config.json"),
            config_dir.join("state/pending-creations.json"),
            config_dir
                .join("state")
                .join(format!("{}.bundle.json", set.id)),
        ];
        let read_optional = |path: &PathBuf| match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("owned fixture snapshot failed: {error}"),
        };
        let before: Vec<_> = paths.iter().map(&read_optional).collect();
        let capability = match &pending {
            Some(pending) => engine
                .review_pending_sharing(pending, &group.group.id)
                .await
                .unwrap(),
            None if revoke => engine
                .review_group_unsharing(&set, &group.group.id)
                .await
                .unwrap(),
            None if !configured_group => engine
                .review_group_sharing(&set, &group.group.id)
                .await
                .unwrap(),
            None => engine.review_sharing(&set, &group.group.id).await.unwrap(),
        };
        assert_eq!(
            capability.description().expected_set.local_root,
            set.local_root
        );
        assert_eq!(capability.pending_creation(), pending.as_ref());
        assert_eq!(paths.iter().map(&read_optional).collect::<Vec<_>>(), before);
        assert_eq!(owned.lock().unwrap().registrations, registrations);
        let sets = engine.sets().to_vec();
        let pending_creations = engine.pending_creations().unwrap();
        let mut state = State {
            context: Some(context),
            snapshot: Some(Snapshot {
                sets,
                pending_creations,
                pending_error: None,
                account_id: Some("a".repeat(64)),
                groups: vec![group.group],
                available: vec![],
                discovery_error: None,
            }),
            ..State::default()
        };
        if !pending_setup {
            let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
            drop(update(&mut state, Message::ToggleFolderDetails(expected)));
        }
        let ticket = admit(&mut state, "Reviewing folder sharing", true).unwrap();
        (
            state,
            Message::SharingReviewed(ticket, Box::new(Ok(capability))),
        )
    });
    let result = tokio::time::timeout(Duration::from_secs(15), &mut exercise).await;
    if result.is_err() {
        exercise.abort();
        let _ = exercise.await;
    }
    let _ = stop.send(());
    let closed = tokio::time::timeout(Duration::from_secs(3), &mut server_task).await;
    if closed.is_err() {
        server_task.abort();
        let _ = server_task.await;
    }
    closed
        .expect("owned presentation Server closes")
        .expect("owned Server task joins")
        .unwrap();
    assert_eq!(
        shared.lock().unwrap().unexpected,
        0,
        "review must issue no mutation or unexpected RPC"
    );
    let (state, completion) = result
        .expect("bounded read-only review")
        .expect("owned review task joins");
    (directory, state, completion)
}

#[cfg(test)]
pub(crate) fn add_sharing_overview_neighbors(state: &mut State) {
    let sets = &mut state.snapshot.as_mut().unwrap().sets;
    assert_eq!(sets.len(), 1);
    let original = sets[0].clone();
    for (id, name) in [("22", "Reference"), ("33", "Archive")] {
        let mut neighbor = original.clone();
        neighbor.id = id.repeat(16);
        neighbor.name = name.into();
        neighbor.local_root = original.local_root.with_file_name(name);
        neighbor.group_ids.clear();
        sets.push(neighbor);
    }
}

#[cfg(test)]
pub(crate) fn sharing_render_ids(state: &State) -> (u64, String, String, String) {
    let review = state
        .sharing_review
        .as_ref()
        .expect("actual reviewed capability");
    let description = review.capability.description();
    (
        review.id,
        control_id(state, &format!("sharing-cancel:{}", review.id)),
        control_id(state, &format!("sharing-confirm:{}", review.id)),
        control_id(
            state,
            &format!(
                "{}:{}:{}",
                if review.capability.pending_creation().is_some() {
                    "pending-sharing"
                } else if review.capability.is_revocation() {
                    "review-unsharing"
                } else {
                    "review-sharing"
                },
                description.expected_set.id,
                description.group.group.id
            ),
        ),
    )
}

/// Synthetic failed discovery observation; no Provider request or saved mutation.
#[cfg(test)]
pub(crate) fn sharing_render_discovery_unavailable(state: &mut State) {
    let _ = semantic_adapter::transition(state, |state| {
        state.snapshot.as_mut().unwrap().discovery_error =
            Some("Owned fixture group discovery unavailable".into());
        Task::none()
    });
}

#[cfg(test)]
pub(crate) fn sharing_render_revoke_admin(state: &mut State) {
    let _ = semantic_adapter::transition(state, |state| {
        let account = &state.context.as_ref().unwrap().account_id;
        for group in &mut state.snapshot.as_mut().unwrap().groups {
            for member in &mut group.members {
                if &member.public_key == account {
                    member.role = centeral_sdk::protocol::GroupRole::Spectator;
                }
            }
        }
        Task::none()
    });
}

#[cfg(test)]
pub(crate) fn direction_render_fixture(attach: bool) -> State {
    let mut state = render_fixture(RenderFixture::Draft);
    let draft = state.draft.as_mut().unwrap();
    draft.review_id = 19;
    if attach {
        draft.attach = Some(AvailableSet {
            id: "e".repeat(32),
            name: "Shared documents".into(),
            account_id: "a".repeat(64),
            can_write: None,
        });
        state.snapshot.as_mut().unwrap().available = vec![draft.attach.clone().unwrap()];
    }
    state
}

#[cfg(test)]
pub(crate) fn direction_render_draft(state: &State) -> (u64, SyncMode) {
    let draft = state.draft.as_ref().unwrap();
    (draft.review_id, draft.mode)
}

#[cfg(test)]
pub(crate) fn direction_render_existing() -> (State, SyncSet) {
    let mut state = tests::ready();
    let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
    drop(update(
        &mut state,
        Message::ToggleFolderDetails(expected.clone()),
    ));
    (state, expected)
}

#[cfg(test)]
pub(crate) fn direction_render_review(state: &State) -> (u64, SyncMode, String, String) {
    let review = state.mode_review.as_ref().unwrap();
    (
        review.id,
        review.selected,
        control_id(state, &format!("mode-cancel:{}", review.id)),
        control_id(state, &format!("mode-confirm:{}", review.id)),
    )
}

#[cfg(test)]
pub(crate) fn operational_render_fixture()
-> (tempfile::TempDir, State, SyncSet, Vec<(PathBuf, Vec<u8>)>) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config = root.join("sync-config");
    let folder_root = root
        .join("owned-layout-with-an-intentionally-long-ancestor")
        .join("shared-folders");
    let documents = folder_root.join("Documents");
    let photos = folder_root.join("Camera uploads");
    std::fs::create_dir_all(&documents).unwrap();
    std::fs::create_dir_all(&photos).unwrap();
    let copies = [
        documents.join("Finance/November planning and year-end review/.centeralsync-preserved-fixture/Quarterly budget reconciliation notes.txt"),
        documents.join("Project-notes.remote-conflict-2026-11-06.txt"),
    ];
    for path in &copies {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"Synthetic preserved-copy presentation fixture.\n").unwrap();
    }
    drop(SyncEngine::open(config.clone()).unwrap());
    let path = config.join("config.json");
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    legacy["sets"] = serde_json::json!([
        {
            "id": "11".repeat(16), "name": "Documents", "local_root": documents,
            "account_id": "a".repeat(64), "group_ids": ["be".repeat(32)],
            "enabled": false, "preserved_copies": [copies[0].strip_prefix(&documents).unwrap().display().to_string(), copies[1].display().to_string()]
        },
        {
            "id": "22".repeat(16), "name": "Camera uploads", "local_root": photos,
            "account_id": "a".repeat(64), "group_ids": [], "enabled": true,
            "last_sync_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
        }
    ]);
    std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
    let reopen_started = std::time::Instant::now();
    eprintln!("owned-files-fixture config-reopen-start");
    let engine = SyncEngine::open(config).unwrap();
    eprintln!(
        "owned-files-fixture config-reopen-ready elapsed_ms={}",
        reopen_started.elapsed().as_millis()
    );
    let mut state = tests::ready();
    let snapshot = state.snapshot.as_mut().unwrap();
    snapshot.sets = engine.sets().to_vec();
    snapshot.groups = vec![GroupRecord {
        id: "be".repeat(32),
        name: "Design team".into(),
        members: vec![centeral_sdk::protocol::GroupMember {
            public_key: "a".repeat(64),
            role: centeral_sdk::protocol::GroupRole::Admin,
        }],
        resources: vec![],
        created_at: 1,
    }];
    let expected = snapshot.sets[0].clone();
    assert!(!expected.enabled && expected.preserved_copies.len() == 2);
    assert!(state.expanded_folder_details.is_empty());
    assert!(state.expanded_preserved_copies.is_empty());
    let saved = [path, copies[0].clone(), copies[1].clone()]
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    eprintln!(
        "owned-files-fixture return-ready elapsed_ms={}",
        reopen_started.elapsed().as_millis()
    );
    (directory, state, expected, saved)
}

#[cfg(test)]
pub(crate) fn operational_review_filter_fixture()
-> (tempfile::TempDir, State, Vec<(PathBuf, Vec<u8>)>) {
    let (directory, mut state, _, saved) = operational_render_fixture();
    let snapshot = state.snapshot.as_mut().unwrap();
    let mut reference = snapshot.sets[1].clone();
    reference.id = "33".repeat(16);
    reference.name = "Reference library".into();
    reference.local_root = directory.path().join("Reference library");
    reference.mode = SyncMode::ReceiveOnly;
    snapshot.sets.push(reference);
    snapshot.available.push(AvailableSet {
        id: "44".repeat(16),
        name: "Field handoff".into(),
        account_id: state.context.as_ref().unwrap().account_id.clone(),
        can_write: Some(false),
    });
    (directory, state, saved)
}

#[cfg(test)]
pub(crate) fn operational_dashboard_fixture() -> (tempfile::TempDir, State, Vec<(PathBuf, Vec<u8>)>)
{
    let (directory, mut state, saved) = operational_review_filter_fixture();
    let snapshot = state.snapshot.as_mut().unwrap();
    let mut recordings = snapshot.sets[2].clone();
    recordings.id = "55".repeat(16);
    recordings.name = "Studio recordings".into();
    recordings.local_root = directory.path().join("Studio recordings");
    recordings.mode = SyncMode::SendOnly;
    snapshot.sets.push(recordings);
    (directory, state, saved)
}

#[cfg(test)]
pub(crate) fn operational_review_refresh_fixture(
    state: &mut State,
    resolves_camera: bool,
) -> Message {
    let mut snapshot = state.snapshot.clone().unwrap();
    if resolves_camera {
        // A refreshed catalog reflects newer folder activity and retires the
        // old failed observation without first hiding it under a running job.
        let camera = &mut snapshot.sets[1];
        camera.last_sync_ms = Some(camera.last_sync_ms.unwrap_or(0) + 1);
    }
    let ticket = admit(state, "Refreshing folders", false).unwrap();
    Message::Completed(
        ticket,
        Ok(Outcome {
            refresh_failed: false,
            snapshot,
            completion: Completion::Refresh,
            sync_runs: Vec::new(),
            notice: None,
            error: None,
        }),
    )
}

#[cfg(test)]
pub(crate) fn operational_disclosure_poll_fixture()
-> (tempfile::TempDir, State, SyncSet, Vec<(PathBuf, Vec<u8>)>) {
    let (directory, mut state, expected, saved) = operational_render_fixture();
    // Retain only the paused presentation row so a successful poll cannot start sync.
    state
        .snapshot
        .as_mut()
        .unwrap()
        .sets
        .retain(|set| set == &expected);
    assert!(!expected.enabled);
    (directory, state, expected, saved)
}

/// Admit the real Tick reducer without polling its I/O future; return an unchanged read.
#[cfg(test)]
pub(crate) fn operational_poll_render_reply(state: &mut State) -> Message {
    let snapshot = state
        .snapshot
        .clone()
        .expect("configured presentation fixture");
    assert!(snapshot.sets.iter().all(|set| !set.enabled));
    assert!(state.pending.is_none());
    let task = update(state, Message::Tick);
    assert!(task.units() > 0);
    drop(task);
    let pending = state
        .pending
        .as_ref()
        .expect("Tick admitted an ordinary poll");
    assert_eq!(pending.background, Some(BackgroundOperation::Poll));
    assert_eq!(pending.resolves_background, Some(BackgroundOperation::Poll));
    assert!(pending.sync_targets.is_empty());
    assert_eq!(Some(&pending.ticket.context), state.context.as_ref());
    assert_eq!(state.snapshot.as_ref(), Some(&snapshot));
    Message::Completed(
        pending.ticket.clone(),
        Ok(Outcome {
            refresh_failed: false,
            snapshot,
            completion: Completion::Poll,
            notice: None,
            error: None,
            sync_runs: Vec::new(),
        }),
    )
}

/// Retain a prior notice while a local retry poll finishes before Cancel focus.
#[cfg(test)]
pub(crate) fn cancel_retry_render_reply(state: &mut State) -> Message {
    // Multiline feedback guarantees overflow for the fixed-control scroll oracle.
    state.notice = Some("Previous local result\n".repeat(80));
    sharing_render_discovery_unavailable(state);
    operational_poll_render_reply(state)
}

/// Change only the synthetic reply; Cancel must still observe ready discovery.
#[cfg(test)]
pub(crate) fn cancel_changed_poll_render_reply(state: &mut State, unavailable: bool) -> Message {
    assert!(discovery_ready(state));
    assert!(state.draft.is_some());
    assert!(state.snapshot.as_ref().unwrap().sets.is_empty());
    let mut reply = operational_poll_render_reply(state);
    let Message::Completed(ticket, Ok(outcome)) = &mut reply else {
        panic!("the existing poll fixture returns its admitted completion");
    };
    assert_eq!(&state.pending.as_ref().unwrap().ticket, &*ticket);
    assert!(!state.pending.as_ref().unwrap().blocks_draft);
    if unavailable {
        outcome.snapshot.discovery_error = Some("Discovery changed before Cancel returned".into());
    } else {
        assert!(state.draft.as_ref().unwrap().attach.is_some());
        outcome.snapshot.available.clear();
    }
    // Overflow at both tested widths exposes any unintended return-to-top.
    outcome.notice = Some("Cancellation race poll completed\n".repeat(80));
    assert!(discovery_ready(state));
    reply
}

#[cfg(test)]
pub(crate) fn operational_render_change_snapshot(state: &mut State) {
    let _ = semantic_adapter::transition(state, |state| {
        let first = &mut state.snapshot.as_mut().unwrap().sets[0];
        first.name = "Updated documents".into();
        Task::none()
    });
}

#[cfg(test)]
pub(crate) fn native_running_files_render_fixture(
    captured: Option<centeral_sdk::native_folder_session::NativeCompletedCheck>,
) -> State {
    let mut state = tests::ready();
    let report = captured.unwrap_or_else(completed_views::running_check_fixture);
    let folder = &mut state.snapshot.as_mut().unwrap().sets[0];
    folder.id = report.bundle.set_id().to_owned();
    let folder = folder.clone();
    state.expanded_folder_details.insert(folder.id.clone());
    runs::record(
        &mut state,
        std::slice::from_ref(&folder),
        vec![runs::Run {
            expected: folder.clone(),
            observed: Some(folder.clone()),
            result: Ok(SyncReport {
                uploaded: 1,
                ..SyncReport::default()
            }),
        }],
    );
    completed_query::seed_running_render_fixture(&mut state, folder, report);
    state
}

/// A single automatic folder projected from the established owned fixture.
#[cfg(test)]
pub(crate) fn operational_no_change_render_fixture(source: &State) -> (State, Message) {
    let mut state = tests::ready();
    let mut snapshot = source
        .snapshot
        .clone()
        .expect("owned Files render snapshot");
    snapshot.sets.retain(|set| set.enabled);
    let [folder] = snapshot.sets.as_slice() else {
        panic!("one automatic folder in the owned fixture")
    };
    let folder = folder.clone();
    state.snapshot = Some(snapshot.clone());
    let ticket = admit(&mut state, "Syncing folders", false).unwrap();
    let pending = state.pending.as_mut().unwrap();
    pending.background = Some(BackgroundOperation::Sync);
    pending.resolves_background = Some(BackgroundOperation::Sync);
    pending.sync_targets = vec![folder.clone()];
    let report = SyncReport::default();
    let reply = Message::Completed(
        ticket,
        Ok(Outcome {
            refresh_failed: false,
            sync_runs: vec![runs::Run {
                expected: folder.clone(),
                observed: Some(folder),
                result: Ok(report.clone()),
            }],
            snapshot,
            completion: Completion::Refresh,
            notice: Some(sync_result_notice(1, &report, false)),
            error: None,
        }),
    );
    (state, reply)
}

/// Synthetic worker reply for the existing presentation fixture, not a sync run.
#[cfg(test)]
pub(crate) fn operational_run_feedback_fixture(state: &mut State) -> Message {
    operational_run_result_fixture(
        state,
        Ok(SyncReport {
            uploaded: 2,
            downloaded: 1,
            ..SyncReport::default()
        }),
    )
}

#[cfg(test)]
pub(crate) fn operational_run_result_fixture(
    state: &mut State,
    result: Result<SyncReport, String>,
) -> Message {
    let expected = state.snapshot.as_ref().unwrap().sets[1].clone();
    assert!(expected.enabled);
    let ticket = admit(state, "Syncing folder", false).unwrap();
    state.pending.as_mut().unwrap().sync_targets = vec![expected.clone()];
    Message::Completed(
        ticket,
        Ok(Outcome {
            refresh_failed: false,
            snapshot: state.snapshot.clone().unwrap(),
            completion: Completion::Refresh,
            notice: None,
            error: None,
            sync_runs: vec![runs::Run {
                expected: expected.clone(),
                observed: Some(expected),
                result,
            }],
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_captures_can_borrow_one_existing_folder_without_writing_it() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let common = tempfile::tempdir().unwrap();
        let target = common.path().canonicalize().unwrap();
        let existing = target.join("keep.txt");
        std::fs::write(&existing, b"unchanged").unwrap();
        for root in [a.path(), b.path()] {
            assert_eq!(
                sharing_review_documents(root, Some(&target)).unwrap(),
                target
            );
            assert!(!root.join("documents").exists());
        }
        assert_eq!(target.read_dir().unwrap().count(), 1);
        assert_eq!(std::fs::read(&existing).unwrap(), b"unchanged");
        assert!(sharing_review_documents(a.path(), Some(&existing)).is_err());
        let missing = target.join("missing");
        assert!(sharing_review_documents(a.path(), Some(&missing)).is_err());
        assert!(!missing.exists());
        assert!(
            sharing_review_documents(a.path(), Some(std::path::Path::new("relative"))).is_err()
        );
        assert_ne!(
            sharing_review_documents(a.path(), None).unwrap(),
            sharing_review_documents(b.path(), None).unwrap()
        );
    }

    #[test]
    fn current_group_grants_survive_reloaded_snapshot_without_saved_selection() {
        use centeral_sdk::protocol::{GroupMember, GroupRole, ResourceKey};
        let mut state = ready();
        let set = state.snapshot.as_ref().unwrap().sets[0].clone();
        assert!(set.group_ids.is_empty());
        let mut group = GroupRecord {
            id: "unconfigured-group".into(),
            name: "New team".into(),
            created_at: 1,
            members: vec![GroupMember {
                public_key: "a".repeat(64),
                role: GroupRole::Admin,
            }],
            resources: vec![ResourceKey {
                app_id: "another-app".into(),
                resource_id: format!("sync/{}/files", set.id),
            }],
        };
        state.snapshot.as_mut().unwrap().groups = vec![group.clone()];
        assert!(sharing::reviewable_set(&state, &set.id, &group.id).is_some());
        assert_eq!(sharing::granted_resources(&group, &set), 0);
        assert!(!sharing::can_review_unsharing(&state, &set.id, &group.id));
        assert_eq!(
            sharing::overview(&state, &set),
            "Your linked devices · Not shared with a group"
        );
        for (index, suffix) in ["files", "manifest", "entries"].iter().enumerate() {
            group.resources.push(ResourceKey {
                app_id: centeralsync_core::APP_ID.into(),
                resource_id: format!("sync/{}/{suffix}", set.id),
            });
            // Recreate the UI state as a fresh load would, with no prior review or selected group.
            state = ready();
            state.snapshot.as_mut().unwrap().groups = vec![group.clone()];
            assert!(
                state.snapshot.as_ref().unwrap().sets[0]
                    .group_ids
                    .is_empty()
            );
            assert_eq!(sharing::granted_resources(&group, &set), index + 1);
            assert!(sharing::can_review_unsharing(&state, &set.id, &group.id));
            assert_eq!(
                sharing::overview(&state, &set),
                if index == 2 {
                    "Your linked devices · Shared with 1 group: New team"
                } else {
                    "Your linked devices · Sharing needs attention in 1 group"
                }
            );
        }
        state.snapshot.as_mut().unwrap().discovery_error =
            Some("owned unavailable snapshot".into());
        assert!(sharing::reviewable_set(&state, &set.id, &group.id).is_none());
        assert!(!sharing::can_review_unsharing(&state, &set.id, &group.id));
        assert_eq!(
            sharing::overview(&state, &set),
            "Your linked devices · Group access unavailable"
        );
        state.snapshot.as_mut().unwrap().discovery_error = None;
        state.snapshot.as_mut().unwrap().groups.push(group.clone());
        assert_eq!(
            sharing::overview(&state, &set),
            "Your linked devices · Group access unavailable"
        );
        state.snapshot.as_mut().unwrap().groups.pop();
        let mut replaced = set.clone();
        replaced.name = "Replacement attachment".into();
        assert_eq!(
            sharing::overview(&state, &replaced),
            "Your linked devices · Group access unavailable"
        );
        state.snapshot.as_mut().unwrap().account_id = Some("other-account".into());
        assert_eq!(
            sharing::overview(&state, &set),
            "Your linked devices · Group access unavailable"
        );
        // Available rows carry only their own successful discovery observation.
        // Even an Admin group's complete grants do not imply write permission.
        state = ready();
        let mut available = AvailableSet {
            id: set.id.clone(),
            name: "Available documents".into(),
            account_id: "a".repeat(64),
            can_write: Some(false),
        };
        state.snapshot.as_mut().unwrap().available = vec![available.clone()];
        state.snapshot.as_mut().unwrap().groups = vec![group.clone()];
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read only"
        );
        assert_eq!(
            sharing::available_overview(&state, &available),
            "Shared with 1 group: New team"
        );
        assert_eq!(
            sharing::available_groups(&state, &available)[0],
            (&group, "Shared")
        );
        group.name = format!("  {}  ", "Long group name ".repeat(4));
        let mut second = group.clone();
        second.id = "second".into();
        second.name = "Z team".into();
        let mut third = group.clone();
        third.id = "third".into();
        third.name = "ZZ team".into();
        state.snapshot.as_mut().unwrap().groups = vec![third, second, group.clone()];
        let summary = sharing::available_overview(&state, &available);
        assert!(summary.contains("Long group name Long gro…") && summary.contains("+1 more"));
        assert!(!summary.contains(&group.name));
        assert_eq!(
            sharing::available_groups(&state, &available)[0].0.name,
            group.name
        );
        assert_eq!(available_group_name(&group), group.name);
        let mut unnamed = group.clone();
        unnamed.name = " \t\n ".into();
        assert_eq!(available_group_name(&unnamed), "Unnamed group");
        state.snapshot.as_mut().unwrap().groups[0].resources.pop();
        assert!(
            sharing::available_overview(&state, &available)
                .contains("Sharing needs attention in 1 group")
        );
        assert!(
            sharing::available_groups(&state, &available)
                .iter()
                .any(|(group, status)| group.id == "third" && *status == "Sharing needs attention")
        );
        available.can_write = Some(true);
        state.snapshot.as_mut().unwrap().available = vec![available.clone()];
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read and write"
        );
        let old = available.clone();
        available.can_write = None;
        state.snapshot.as_mut().unwrap().available = vec![available.clone()];
        assert_eq!(
            available_access_label(&state, &old),
            "Folder access not confirmed"
        );
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        available = old.clone();
        state.snapshot.as_mut().unwrap().available = vec![available.clone()];
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read and write"
        );
        state
            .snapshot
            .as_mut()
            .unwrap()
            .available
            .push(available.clone());
        assert_eq!(
            sharing::available_overview(&state, &available),
            "Group sharing status unavailable"
        );
        assert!(sharing::available_groups(&state, &available).is_empty());
        // Each stale-state guard starts again from an otherwise positive row.
        available = old;
        state.snapshot.as_mut().unwrap().available = vec![available.clone()];
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read and write"
        );
        state.snapshot.as_mut().unwrap().discovery_error = Some("unavailable".into());
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        assert_eq!(
            sharing::available_overview(&state, &available),
            "Group sharing status unavailable"
        );
        state.snapshot.as_mut().unwrap().discovery_error = None;
        assert!(
            sharing::available_overview(&state, &available).starts_with("Shared with 2 groups")
        );
        state.snapshot.as_mut().unwrap().groups.push(group.clone());
        assert_eq!(
            sharing::available_overview(&state, &available),
            "Group sharing status unavailable"
        );
        state.snapshot.as_mut().unwrap().groups.pop();
        assert!(!sharing::available_groups(&state, &available).is_empty());
        state.snapshot.as_mut().unwrap().account_id = Some("other-account".into());
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        assert_eq!(
            sharing::available_overview(&state, &available),
            "Group sharing status unavailable"
        );
        state.snapshot.as_mut().unwrap().account_id = Some(available.account_id.clone());
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read and write"
        );
        let ticket = admit(&mut state, "Owned refresh", false).unwrap();
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        assert!(sharing::available_groups(&state, &available).is_empty());
        drop(update(
            &mut state,
            Message::Completed(ticket, Err("owned reopen failure".into())),
        ));
        assert!(state.pending.is_none());
        assert!(
            state.snapshot.as_ref().unwrap().available[0]
                .can_write
                .is_none()
        );
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        assert_eq!(
            sharing::available_overview(&state, &available),
            "Group sharing status unavailable"
        );
        drop(update(&mut state, Message::DismissError));
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        assert!(sharing::available_groups(&state, &available).is_empty());
        // Only a successful new discovery completion supplies a new observation.
        let mut refreshed = state.snapshot.as_ref().unwrap().clone();
        refreshed.available = vec![available.clone()];
        let ticket = admit(&mut state, "Owned fresh discovery", false).unwrap();
        drop(update(
            &mut state,
            Message::Completed(
                ticket,
                Ok(Outcome {
                    refresh_failed: false,
                    sync_runs: Vec::new(),
                    snapshot: refreshed,
                    completion: Completion::Refresh,
                    notice: None,
                    error: None,
                }),
            ),
        ));
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read and write"
        );
        assert!(!sharing::available_groups(&state, &available).is_empty());
        state = ready();
        let mut foreign = set.clone();
        foreign.account_id = Some("other-account".into());
        assert_eq!(
            sharing::overview(&state, &foreign),
            "Return to this folder's account to review access"
        );
        foreign.account_id = None;
        assert_eq!(
            sharing::overview(&state, &foreign),
            "Confirm the account to review access"
        );
    }

    #[tokio::test]
    async fn new_group_review_is_explicit_single_use_and_rejects_changed_group() {
        let (_directory, mut state, completion) =
            sharing_group_render_fixture(false, false, false).await;
        assert!(
            state.snapshot.as_ref().unwrap().sets[0]
                .group_ids
                .is_empty()
        );
        drop(update(&mut state, completion));
        let id = state.sharing_review.as_ref().unwrap().id;
        let original = state.snapshot.as_ref().unwrap().groups[0].clone();
        assert!(sharing::can_confirm(&state, id));
        // A completed background run changes bookkeeping, not reviewed folder access.
        state.snapshot.as_mut().unwrap().sets[0].last_sync_ms = Some(123);
        state.snapshot.as_mut().unwrap().sets[0]
            .preserved_copies
            .push("retained-conflict-copy.txt".into());
        assert!(sharing::can_confirm(&state, id));
        let current = state.snapshot.as_ref().unwrap().sets[0].clone();
        for field in 0..8 {
            let mut changed = current.clone();
            match field {
                0 => {
                    changed.id = if changed.id == "c".repeat(32) {
                        "d".repeat(32)
                    } else {
                        "c".repeat(32)
                    }
                }
                1 => changed.name.push_str(" renamed"),
                2 => changed.local_root.push("different-root"),
                3 => changed.account_id = Some("ef".repeat(32)),
                4 => {
                    let added = "ef".repeat(32);
                    assert!(!changed.group_ids.contains(&added));
                    changed.group_ids.push(added);
                }
                5 => changed.enabled = !changed.enabled,
                6 => changed.mode = SyncMode::ReceiveOnly,
                7 => changed.resource_creation_pending = !changed.resource_creation_pending,
                _ => unreachable!(),
            }
            state.snapshot.as_mut().unwrap().sets[0] = changed;
            assert!(
                !sharing::can_confirm(&state, id),
                "changed folder field {field}"
            );
            assert_eq!(update(&mut state, Message::ConfirmSharing(id)).units(), 0);
            assert!(!state.sharing_review.as_ref().unwrap().consumed);
        }
        state.snapshot.as_mut().unwrap().sets[0] = current.clone();
        let context = state.context.take();
        assert!(!sharing::can_confirm(&state, id));
        state.context = context;
        assert!(sharing::can_confirm(&state, id));
        state.snapshot.as_mut().unwrap().groups[0]
            .name
            .push_str(" changed");
        assert!(!sharing::can_confirm(&state, id));
        assert_eq!(update(&mut state, Message::ConfirmSharing(id)).units(), 0);
        state.snapshot.as_mut().unwrap().groups[0] = original;
        // Admit but do not poll: this test never dispatches to default config or a live Provider.
        let submitted = update(&mut state, Message::ConfirmSharing(id));
        assert!(submitted.units() > 0);
        assert!(state.sharing_review.as_ref().unwrap().consumed);
        assert_eq!(update(&mut state, Message::ConfirmSharing(id)).units(), 0);
        drop(submitted);
        assert_eq!(state.snapshot.as_ref().unwrap().sets[0], current);
    }

    #[tokio::test]
    async fn receive_only_folder_can_review_revoke_without_enabling_sending() {
        let (_directory, mut state, completion) = sharing_receive_only_revoke_fixture().await;
        let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
        let group = state.snapshot.as_ref().unwrap().groups[0].id.clone();
        assert_eq!(expected.mode, SyncMode::ReceiveOnly);
        assert!(sharing::reviewable_set(&state, &expected.id, &group).is_none());
        assert!(sharing::can_review_unsharing(&state, &expected.id, &group));
        drop(update(&mut state, completion));
        let id = state.sharing_review.as_ref().unwrap().id;
        assert!(
            state
                .sharing_review
                .as_ref()
                .unwrap()
                .capability
                .is_revocation()
        );
        assert!(sharing::can_confirm(&state, id));
        assert!(sharing::can_refresh(&state, id));
        drop(update(&mut state, Message::CancelSharing(id)));
        assert_eq!(state.snapshot.as_ref().unwrap().sets[0], expected);
        assert!(state.sharing_review.is_none());
        assert!(state.pending.is_none());
    }

    #[tokio::test]
    async fn unconfigured_group_revoke_review_preserves_snapshot_until_confirmation() {
        let (_directory, mut state, completion) =
            sharing_group_render_fixture(false, false, true).await;
        let original = state.snapshot.clone();
        drop(update(&mut state, completion));
        let review = state.sharing_review.as_ref().unwrap();
        let id = review.id;
        assert!(review.capability.is_revocation());
        assert_eq!(review.capability.description().bundle.len(), 3);
        assert!(sharing::can_confirm(&state, id));
        drop(update(&mut state, Message::CancelSharing(id)));
        assert!(state.sharing_review.is_none());
        assert!(state.pending.is_none());
        assert_eq!(state.snapshot, original);
    }

    #[test]
    fn committed_action_survives_failed_refresh_without_stale_admission() {
        for completion in [
            Completion::ModeChanged,
            Completion::SetupFinished,
            Completion::SaveDraft,
        ] {
            let mut state = ready();
            let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
            let available = AvailableSet {
                id: "e".repeat(32),
                name: "Available".into(),
                account_id: "a".repeat(64),
                can_write: Some(true),
            };
            state.snapshot.as_mut().unwrap().available = vec![available.clone()];
            assert_eq!(
                available_access_label(&state, &available),
                "Folder access: Read and write"
            );
            if completion == Completion::ModeChanged {
                drop(modes::ask(&mut state, expected.clone()));
            } else if completion == Completion::SaveDraft {
                state.draft = Some(Draft::default());
            }
            let ticket = admit(&mut state, "Owned completed action", true).unwrap();
            let outcome = finish_outcome(
                completion,
                Some("Known committed result".into()),
                Vec::new(),
                Err("owned injected reopen failure".into()),
            );
            assert!(outcome.refresh_failed);
            assert_eq!(outcome.completion, completion);
            let result = update(&mut state, Message::Completed(ticket, Ok(outcome)));
            assert_eq!(result.units(), 0, "no automatic action or refresh retry");
            assert!(
                state.snapshot.is_none(),
                "unavailable state cannot expose stale rows"
            );
            assert!(state.pending.is_none());
            assert_eq!(
                available_access_label(&state, &available),
                "Folder access not confirmed"
            );
            assert!(sharing::available_groups(&state, &available).is_empty());
            assert_eq!(state.notice.as_deref(), Some("Known committed result"));
            assert!(state.error.as_ref().unwrap().contains("Choose Refresh"));
            if completion == Completion::ModeChanged {
                assert!(state.mode_review.is_none());
            }
            if completion == Completion::SaveDraft {
                assert!(state.draft.is_none());
            }
            assert_eq!(
                update(&mut state, Message::Sync(expected.id.clone())).units(),
                0
            );
            assert_eq!(update(&mut state, Message::AskMode(expected)).units(), 0);
        }
    }

    #[test]
    fn opaque_identifier_wrapping_preserves_unicode() {
        let id = "\u{00e9}".repeat(20);
        assert_eq!(wrapped_id(&id).replace(' ', ""), id);
    }

    fn context(generation: u64) -> Context {
        Context {
            account_id: "a".repeat(64),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-test-token".into(),
            },
            config_dir: PathBuf::from("/unused/config"),
        }
    }

    fn set() -> SyncSet {
        SyncSet {
            id: "1".repeat(32),
            name: "Documents".into(),
            local_root: PathBuf::from("/unused/documents"),
            account_id: Some("a".repeat(64)),
            group_ids: Vec::new(),
            enabled: true,
            last_sync_ms: None,
            mode: SyncMode::SendReceive,
            resource_creation_pending: false,
            preserved_copies: Vec::new(),
        }
    }

    pub(super) fn ready() -> State {
        State {
            context: Some(context(1)),
            snapshot: Some(Snapshot {
                pending_creations: Vec::new(),
                pending_error: None,
                sets: vec![set()],
                account_id: Some("a".repeat(64)),
                groups: Vec::new(),
                available: Vec::new(),
                discovery_error: None,
            }),
            ..State::default()
        }
    }

    #[test]
    fn account_switch_waits_for_owned_operation_and_discards_old_result() {
        let mut state = ready();
        let available = AvailableSet {
            id: "e".repeat(32),
            name: "Available".into(),
            account_id: "a".repeat(64),
            can_write: Some(false),
        };
        state.snapshot.as_mut().unwrap().available = vec![available.clone()];
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access: Read only"
        );
        let ticket = admit(&mut state, "Syncing folder", false).unwrap();
        let _ = set_context(&mut state, None);
        assert!(!is_quiescent(&state));
        assert!(state.snapshot.is_none());
        let _ = update(
            &mut state,
            Message::Completed(
                ticket,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot: Snapshot {
                        pending_creations: Vec::new(),
                        pending_error: None,
                        sets: vec![set()],
                        account_id: Some("a".repeat(64)),
                        groups: Vec::new(),
                        available: Vec::new(),
                        discovery_error: None,
                    },
                    completion: Completion::SaveDraft,
                    notice: Some("old result".into()),
                    error: None,
                }),
            ),
        );
        assert!(is_quiescent(&state));
        assert!(state.snapshot.is_none());
        assert!(state.notice.is_none());
        assert_eq!(
            available_access_label(&state, &available),
            "Folder access not confirmed"
        );
        assert!(sharing::available_groups(&state, &available).is_empty());
    }

    #[test]
    fn old_chooser_cannot_fill_new_generation_draft() {
        let mut state = ready();
        state.draft = Some(Draft::default());
        let ticket = admit(&mut state, "Choosing a folder", true).unwrap();
        let _ = set_context(&mut state, Some(context(2)));
        let _ = update(
            &mut state,
            Message::FolderChosen(ticket, Some(PathBuf::from("/stale"))),
        );
        assert!(state.draft.is_none());
        assert!(
            state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.ticket.context.generation == 2)
        );
    }

    #[test]
    fn failed_first_sync_keeps_saved_attachment_and_closes_create_form() {
        let mut state = ready();
        state.draft = Some(Draft::default());
        let ticket = admit(&mut state, "Saving folder", true).unwrap();
        let snapshot = state.snapshot.clone().unwrap();
        let _ = update(
            &mut state,
            Message::Completed(
                ticket,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::SaveDraft,
                    notice: Some("Folder saved".into()),
                    error: Some("First sync failed; use Sync now".into()),
                }),
            ),
        );
        assert!(state.draft.is_none());
        assert_eq!(state.snapshot.as_ref().unwrap().sets.len(), 1);
        assert!(
            state
                .error
                .as_ref()
                .is_some_and(|error| error.contains("Sync now"))
        );
    }

    #[test]
    fn unavailable_selected_group_is_not_silently_removed() {
        let mut state = ready();
        state.draft = Some(Draft {
            folder: Some(PathBuf::from("/unused/folder")),
            groups: BTreeSet::from(["missing-group".into()]),
            ..Draft::default()
        });
        assert!(
            validate_draft(&state)
                .unwrap_err()
                .contains("selected group")
        );
        assert!(
            state
                .draft
                .as_ref()
                .unwrap()
                .groups
                .contains("missing-group")
        );
        let _ = update(
            &mut state,
            Message::ToggleGroup("missing-group".into(), false),
        );
        assert!(validate_draft(&state).is_ok());
    }

    #[test]
    fn mutation_admission_is_serial_and_unknown_completion_cannot_release_it() {
        let mut state = ready();
        let ticket = admit(&mut state, "Syncing folder", false).unwrap();
        assert!(admit(&mut state, "Second sync", false).is_none());
        let mut unrelated = ticket;
        unrelated.sequence += 1;
        assert!(!finish_ticket(&mut state, &unrelated));
        assert!(!is_quiescent(&state));
    }
    #[test]
    fn pause_completion_preserves_an_unrelated_draft_and_clears_prior_error() {
        let mut state = ready();
        state.draft = Some(Draft {
            name: "unsaved name".into(),
            ..Draft::default()
        });
        state.error = Some("previous sync failed".into());
        let ticket = admit(&mut state, "Saving sync preference", false).unwrap();
        let snapshot = state.snapshot.clone().unwrap();
        let _ = update(
            &mut state,
            Message::Completed(
                ticket,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::Refresh,
                    notice: Some("Paused".into()),
                    error: None,
                }),
            ),
        );
        assert_eq!(state.draft.as_ref().unwrap().name, "unsaved name");
        assert!(state.error.is_none());
    }

    #[test]
    fn draft_does_not_suspend_automatic_sync_or_name_editing() {
        let mut state = ready();
        state.draft = Some(Draft::default());
        let _ = update(&mut state, Message::Tick);
        assert!(!is_quiescent(&state));
        let _ = update(&mut state, Message::NameChanged("typed during sync".into()));
        assert_eq!(state.draft.as_ref().unwrap().name, "typed during sync");
    }

    #[test]
    fn draft_cancel_and_escape_preserve_pending_work_and_respect_blocking_operations() {
        for attach in [false, true] {
            for (label, blocks_draft, saves_draft) in [
                ("Checking saved folders", false, false),
                ("Saving folder", true, true),
                ("Choosing a folder", true, false),
            ] {
                for escape in [false, true] {
                    let mut state = cancel_focus_fixture(1, attach);
                    let open = if attach {
                        Message::Attach("e".repeat(32))
                    } else {
                        Message::Add
                    };
                    drop(update(&mut state, open));
                    drop(update(
                        &mut state,
                        Message::NameChanged("Local draft".into()),
                    ));
                    state.draft.as_mut().unwrap().folder = Some(PathBuf::from("/unused/folder"));
                    let draft = state.draft.clone().unwrap();
                    state.error = Some("Existing feedback".into());
                    // Admission only records local state. No worker or chooser is started.
                    let ticket = admit_inner(&mut state, label, blocks_draft).unwrap();
                    state.pending.as_mut().unwrap().saves_draft = saves_draft;
                    let sequence = state.sequence;

                    if escape {
                        let dismissal = dismiss_overlay(&mut state);
                        assert_eq!(dismissal.is_some(), !blocks_draft);
                        drop(dismissal);
                    } else {
                        drop(update(&mut state, Message::CancelDraft));
                    }

                    let pending = state.pending.as_ref().unwrap();
                    assert_eq!(pending.ticket, ticket);
                    assert_eq!(pending.label, label);
                    assert_eq!(pending.blocks_draft, blocks_draft);
                    assert_eq!(pending.saves_draft, saves_draft);
                    assert_eq!(state.sequence, sequence);
                    if blocks_draft {
                        assert_eq!(state.draft.as_ref(), Some(&draft));
                        assert_eq!(state.error.as_deref(), Some("Existing feedback"));
                    } else {
                        assert!(state.draft.is_none());
                        assert!(state.error.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn actual_draft_cancel_button_allows_only_nonblocking_pending_work() {
        use iced::{Event, Point, Renderer, Size, mouse};

        #[derive(Default)]
        struct ControlState {
            enabled: Option<bool>,
            activation_available: bool,
        }
        impl iced::advanced::widget::Operation for ControlState {
            fn traverse(
                &mut self,
                visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
            ) {
                visit(self);
            }

            fn custom(
                &mut self,
                _: Option<&iced::widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if let Some(described) =
                    state.downcast_mut::<iced_winit::accessibility::SemanticRoleControl>()
                {
                    assert!(self.enabled.is_none(), "one semantic control");
                    self.enabled = Some(described.control.enabled);
                    self.activation_available = described.control.activate.is_some();
                }
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut renderer = runtime
            .block_on(<Renderer as iced::advanced::renderer::Headless>::new(
                iced::Font::default(),
                16.0.into(),
                Some("tiny-skia"),
            ))
            .expect("existing CPU renderer");
        let owner = Accessibility::new();
        for attach in [false, true] {
            for (pending_label, blocks_draft, saves_draft) in [
                ("Checking saved folders", false, false),
                ("Saving folder", true, true),
                ("Choosing a folder", true, false),
            ] {
                let mut state = cancel_focus_fixture(1, attach);
                let open = if attach {
                    Message::Attach("e".repeat(32))
                } else {
                    Message::Add
                };
                drop(update(&mut state, open));
                state.draft.as_mut().unwrap().folder = Some(PathBuf::from("/unused/folder"));
                assert!(validate_draft(&state).is_ok());
                let ticket = admit_inner(&mut state, pending_label, blocks_draft).unwrap();
                state.pending.as_mut().unwrap().saves_draft = saves_draft;

                for (id, label, message) in [
                    ("draft-cancel", "Cancel", Message::CancelDraft),
                    ("draft-save", "Save and sync", Message::Save),
                    ("choose-folder", "Choose folder", Message::ChooseFolder),
                    ("refresh", "Refresh", Message::Refresh),
                ] {
                    let mut ui = iced_runtime::UserInterface::build(
                        control(&state, &owner, id, label, true, message.clone()),
                        Size::new(520.0, 480.0),
                        iced_runtime::user_interface::Cache::default(),
                        &mut renderer,
                    );
                    let mut messages = Vec::new();
                    let _ = ui.update(
                        &[
                            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                        ],
                        mouse::Cursor::Available(Point::new(5.0, 5.0)),
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    if id == "draft-cancel" && !blocks_draft {
                        assert!(matches!(messages.as_slice(), [Message::CancelDraft]));
                    } else {
                        assert!(
                            messages.is_empty(),
                            "{id} must stay disabled during {pending_label}"
                        );
                    }
                    let allowed = id == "draft-cancel" && !blocks_draft;
                    let mut semantics = ControlState::default();
                    ui.operate(&renderer, &mut semantics);
                    assert_eq!(semantics.enabled, Some(allowed));
                    assert_eq!(semantics.activation_available, allowed);
                    let target = semantic_adapter::target(&state, &message);
                    if allowed {
                        assert!(matches!(
                            target.expect("enabled semantic target").resolve(&state),
                            Some(Message::CancelDraft)
                        ));
                    } else {
                        assert!(target.is_none());
                    }
                    assert_eq!(state.pending.as_ref().unwrap().ticket, ticket);
                }
            }
        }
    }

    #[test]
    fn legacy_attachment_requires_explicit_account_confirmation() {
        let mut state = ready();
        let saved = &mut state.snapshot.as_mut().unwrap().sets[0];
        saved.account_id = None;
        let id = saved.id.clone();
        assert!(sync_targets(&state).is_none());
        let _ = update(&mut state, Message::AskConfirmAccount(id));
        assert!(state.confirm_account.is_some());
        assert!(is_quiescent(&state));
    }

    #[test]
    fn initial_load_failure_is_visible_in_background_status() {
        assert!(awaiting_initial_context(&State::default()));
        let mut state = State {
            context: Some(context(1)),
            ..State::default()
        };
        let ticket = admit(&mut state, "Loading folders", false).unwrap();
        let _ = update(
            &mut state,
            Message::Completed(ticket, Err("Cannot read saved folders".into())),
        );
        assert!(state.snapshot.is_none());
        assert_eq!(status_label(&state), "Needs attention");
        assert!(!awaiting_initial_context(&state));
        assert!(is_quiescent(&state));
    }

    #[test]
    fn retiring_operation_failure_is_retained_without_holding_teardown() {
        for partial_success in [false, true] {
            let mut state = ready();
            let snapshot = state.snapshot.clone().unwrap();
            let ticket = admit(&mut state, "Saving folder", true).unwrap();
            let _ = set_context(&mut state, None);
            assert!(!is_quiescent(&state));
            assert!(!awaiting_initial_context(&state));
            let result = if partial_success {
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::SaveDraft,
                    notice: Some("Folder saved".into()),
                    error: Some("First sync did not finish".into()),
                })
            } else {
                Err("First sync did not finish".into())
            };
            let _ = update(&mut state, Message::Completed(ticket, result));
            assert!(is_quiescent(&state));
            assert!(state.snapshot.is_none());
            assert_eq!(shutdown_error(&state), Some("First sync did not finish"));
            assert_eq!(state.shutdown_error.as_ref().unwrap().0, 1);
            let _ = set_context(&mut state, None);
            assert_eq!(shutdown_error(&state), Some("First sync did not finish"));
            let _ = set_context(&mut state, Some(context(2)));
            assert!(shutdown_error(&state).is_none());
        }
    }

    #[test]
    fn replaced_generation_failure_does_not_contaminate_successor_shutdown() {
        let mut state = ready();
        let snapshot = state.snapshot.clone().unwrap();
        let ticket = admit(&mut state, "Syncing folder", false).unwrap();
        let _ = set_context(&mut state, Some(context(2)));
        let _ = update(
            &mut state,
            Message::Completed(ticket, Err("Previous generation sync failed".into())),
        );
        assert!(shutdown_error(&state).is_none());
        let replacement = state.pending.as_ref().unwrap().ticket.clone();
        assert_eq!(replacement.context.generation, 2);
        let _ = update(
            &mut state,
            Message::Completed(
                replacement,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::Refresh,
                    notice: None,
                    error: None,
                }),
            ),
        );
        assert!(is_quiescent(&state));
        let _ = set_context(&mut state, None);
        assert!(shutdown_error(&state).is_none());
    }

    #[test]
    fn startup_load_syncs_existing_enabled_folders_once_without_opening_view() {
        for enabled in [false, true] {
            let mut snapshot = ready().snapshot.unwrap();
            snapshot.sets[0].enabled = enabled;
            let saved = snapshot.sets.clone();
            let mut state = State::default();
            let _ = set_context(&mut state, Some(context(1)));
            let load = state.pending.as_ref().unwrap().ticket.clone();
            let _ = update(
                &mut state,
                Message::Completed(
                    load,
                    Ok(Outcome {
                        sync_runs: Vec::new(),
                        refresh_failed: false,
                        snapshot: snapshot.clone(),
                        completion: Completion::Load,
                        notice: None,
                        error: None,
                    }),
                ),
            );
            assert!(!state.startup_sync_pending);
            assert_eq!(state.snapshot.as_ref().unwrap().sets, saved);
            assert_eq!(is_quiescent(&state), !enabled);
            if enabled {
                let pending = state.pending.as_ref().unwrap();
                assert_eq!(pending.label, "Syncing folders");
                let sync = pending.ticket.clone();
                let _ = update(
                    &mut state,
                    Message::Completed(
                        sync,
                        Ok(Outcome {
                            sync_runs: Vec::new(),
                            refresh_failed: false,
                            snapshot,
                            completion: Completion::Refresh,
                            notice: None,
                            error: Some("Sync will retry on the regular interval".into()),
                        }),
                    ),
                );
                assert!(is_quiescent(&state));
            }
            let _ = set_context(&mut state, Some(context(1)));
            assert!(!state.startup_sync_pending);
            assert!(is_quiescent(&state));
        }
    }

    #[test]
    fn startup_sync_waits_for_successful_load_after_error() {
        let mut state = State::default();
        let _ = set_context(&mut state, Some(context(1)));
        let load = state.pending.as_ref().unwrap().ticket.clone();
        let _ = update(
            &mut state,
            Message::Completed(load, Err("Configuration unavailable".into())),
        );
        assert!(state.startup_sync_pending);
        assert!(is_quiescent(&state));
        let _ = update(&mut state, Message::Refresh);
        let retry = state.pending.as_ref().unwrap().ticket.clone();
        let _ = update(
            &mut state,
            Message::Completed(
                retry,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot: ready().snapshot.unwrap(),
                    completion: Completion::Load,
                    notice: None,
                    error: None,
                }),
            ),
        );
        assert!(!state.startup_sync_pending);
        assert!(state.error.is_none());
        assert_eq!(state.pending.as_ref().unwrap().label, "Syncing folders");
    }

    #[test]
    fn runtime_suspension_restores_draft_only_for_same_account() {
        for target in 0..3 {
            let mut state = render_fixture(RenderFixture::Draft);
            state.remove = Some(set());
            let _ = suspend_context(&mut state);
            assert!(is_quiescent(&state));
            assert!(state.draft.is_none());
            assert!(state.remove.is_none());
            let mut next = context(2);
            if target == 1 {
                next.account_id = "c".repeat(64);
            } else if target == 2 {
                let _ = set_context(&mut state, None);
            }
            let _ = set_context(&mut state, Some(next));
            if target == 0 {
                let draft = state.draft.as_ref().unwrap();
                assert_eq!(draft.name, "Documents draft");
                assert_eq!(
                    draft.folder.as_deref(),
                    Some(std::path::Path::new("/unused/Documents"))
                );
            } else {
                assert!(state.draft.is_none());
            }
        }
    }

    #[test]
    fn suspended_save_settles_committed_draft_and_retains_failed_save_for_retry() {
        for result_kind in 0..3 {
            let mut state = render_fixture(RenderFixture::Draft);
            let snapshot = state.snapshot.clone().unwrap();
            let draft = state.draft.clone().unwrap();
            let _ = begin(&mut state, "Saving folder", Operation::Save(draft));
            let ticket = state.pending.as_ref().unwrap().ticket.clone();
            let _ = suspend_context(&mut state);
            assert!(!is_quiescent(&state));
            let result = if result_kind == 2 {
                Err("Save was not committed".into())
            } else {
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::SaveDraft,
                    notice: Some("Folder saved".into()),
                    error: (result_kind == 1).then(|| "Saved, but first sync failed".into()),
                })
            };
            let _ = update(&mut state, Message::Completed(ticket, result));
            assert!(is_quiescent(&state));
            assert_eq!(shutdown_error(&state).is_some(), result_kind != 0);
            let _ = set_context(&mut state, Some(context(2)));
            assert_eq!(state.draft.is_some(), result_kind == 2);
        }
    }

    #[test]
    fn replacement_waits_for_suspended_save_before_restoring_any_draft() {
        let mut state = render_fixture(RenderFixture::Draft);
        let snapshot = state.snapshot.clone().unwrap();
        let draft = state.draft.clone().unwrap();
        let _ = begin(&mut state, "Saving folder", Operation::Save(draft));
        let ticket = state.pending.as_ref().unwrap().ticket.clone();
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, Some(context(2)));
        assert!(state.draft.is_none());
        let _ = update(
            &mut state,
            Message::Completed(
                ticket,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::SaveDraft,
                    notice: None,
                    error: None,
                }),
            ),
        );
        assert!(state.suspended_draft.is_none());
        assert!(state.draft.is_none());
        assert_eq!(state.pending.as_ref().unwrap().ticket.context.generation, 2);
    }

    #[test]
    fn suspended_chooser_cannot_replace_preserved_draft_folder() {
        let mut state = render_fixture(RenderFixture::Draft);
        let ticket = admit(&mut state, "Choosing a folder", true).unwrap();
        let _ = suspend_context(&mut state);
        let _ = set_context(&mut state, Some(context(2)));
        let _ = update(
            &mut state,
            Message::FolderChosen(ticket, Some(PathBuf::from("/stale"))),
        );
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.name, "Documents draft");
        assert_eq!(
            draft.folder.as_deref(),
            Some(std::path::Path::new("/unused/Documents"))
        );
    }

    #[test]
    fn periodic_poll_observes_new_enabled_shared_configuration_without_looping() {
        let mut state = render_fixture(RenderFixture::Empty);
        let _ = update(&mut state, Message::Tick);
        let poll = state.pending.as_ref().unwrap().ticket.clone();
        assert_eq!(
            state.pending.as_ref().unwrap().label,
            "Checking saved folders"
        );
        let snapshot = ready().snapshot.unwrap();
        let _ = update(
            &mut state,
            Message::Completed(
                poll,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot: snapshot.clone(),
                    completion: Completion::Poll,
                    notice: None,
                    error: None,
                }),
            ),
        );
        let sync = state.pending.as_ref().unwrap().ticket.clone();
        assert_eq!(state.pending.as_ref().unwrap().label, "Syncing folders");
        let _ = update(
            &mut state,
            Message::Completed(
                sync,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::Refresh,
                    notice: None,
                    error: Some("Sync failed; wait for the next poll".into()),
                }),
            ),
        );
        assert!(is_quiescent(&state));
        let _ = update(&mut state, Message::Tick);
        assert_eq!(
            state.pending.as_ref().unwrap().label,
            "Checking saved folders"
        );
    }

    #[test]
    fn remove_confirmation_accepts_history_updates_but_account_review_stays_exact() {
        for confirm_account in [false, true] {
            for config_changed in [false, true] {
                let mut state = ready();
                if confirm_account {
                    state.snapshot.as_mut().unwrap().sets[0].account_id = None;
                }
                let saved = state.snapshot.as_ref().unwrap().sets[0].clone();
                let _ = update(
                    &mut state,
                    if confirm_account {
                        Message::AskConfirmAccount(saved.id.clone())
                    } else {
                        Message::AskRemove(saved.id.clone())
                    },
                );
                let current = &mut state.snapshot.as_mut().unwrap().sets[0];
                current.last_sync_ms = Some(123);
                current.preserved_copies.push("conflict-copy.txt".into());
                if config_changed {
                    current.local_root = PathBuf::from("/different/attachment");
                }
                let _ = update(
                    &mut state,
                    if confirm_account {
                        Message::ConfirmAccount
                    } else {
                        Message::ConfirmRemove
                    },
                );
                assert_eq!(is_quiescent(&state), config_changed || confirm_account);
                assert_eq!(state.error.is_some(), config_changed || confirm_account);
            }
        }
    }

    #[test]
    fn removing_attachment_retires_only_its_single_background_sync_failure() {
        for (other_error, remove_succeeds) in [(false, true), (true, true), (false, false)] {
            let mut state = ready();
            let set = set();
            let _ = begin_background(
                &mut state,
                "Syncing folders",
                Operation::SyncAll(vec![set.clone()]),
            );
            let ticket = state.pending.as_ref().unwrap().ticket.clone();
            let snapshot = state.snapshot.as_ref().unwrap().clone();
            let error = "The admitted folder execution session closed.".to_owned();
            let mut banner = folder_sync_error(&set, &error);
            if other_error {
                banner.push_str("\nFolder status could not be refreshed.");
            }
            let _ = update(
                &mut state,
                Message::Completed(
                    ticket,
                    Ok(Outcome {
                        sync_runs: vec![runs::Run {
                            expected: set.clone(),
                            observed: Some(set.clone()),
                            result: Err(error),
                        }],
                        refresh_failed: false,
                        snapshot,
                        completion: Completion::Refresh,
                        notice: None,
                        error: Some(banner.clone()),
                    }),
                ),
            );
            assert_eq!(state.background_error.as_ref().unwrap().message, banner);
            let _ = update(&mut state, Message::AskRemove(set.id.clone()));
            let _ = update(&mut state, Message::ConfirmRemove);
            let ticket = state.pending.as_ref().unwrap().ticket.clone();
            let result = if remove_succeeds {
                let mut snapshot = state.snapshot.as_ref().unwrap().clone();
                snapshot.sets.clear();
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::RemoveAttachment,
                    notice: Some(
                        "Attachment removed. Local files and shared copies were kept.".into(),
                    ),
                    error: None,
                })
            } else {
                Err("Removal failed".into())
            };
            let _ = update(&mut state, Message::Completed(ticket, result));
            assert_eq!(
                state.background_error.is_none(),
                remove_succeeds && !other_error
            );
            if remove_succeeds {
                assert!(state.remove.is_none() && state.error.is_none());
                assert_eq!(
                    state.notice.as_deref(),
                    Some("Attachment removed. Local files and shared copies were kept.")
                );
            } else {
                assert!(state.remove.is_some());
                assert_eq!(state.error.as_deref(), Some("Removal failed"));
            }
        }
    }

    #[test]
    fn background_poll_and_sync_keep_foreground_error_until_explicit_save_succeeds() {
        let mut state = render_fixture(RenderFixture::Draft);
        let _ = update(&mut state, Message::NameChanged("x".repeat(241)));
        let _ = update(&mut state, Message::Save);
        let foreground_error = state.error.clone().expect("invalid name is reported");
        let snapshot = ready().snapshot.unwrap();
        for fail_sync in [true, false] {
            let _ = update(&mut state, Message::Tick);
            let poll = state.pending.as_ref().unwrap().ticket.clone();
            let _ = update(
                &mut state,
                Message::Completed(
                    poll,
                    Ok(Outcome {
                        sync_runs: Vec::new(),
                        refresh_failed: false,
                        snapshot: snapshot.clone(),
                        completion: Completion::Poll,
                        notice: None,
                        error: None,
                    }),
                ),
            );
            assert_eq!(state.error.as_deref(), Some(foreground_error.as_str()));
            if !fail_sync {
                assert!(
                    state.background_error.is_some(),
                    "a fresh config read does not resolve a sync failure"
                );
            }
            let sync = state.pending.as_ref().unwrap().ticket.clone();
            let result = if fail_sync {
                Err("Automatic sync failed".into())
            } else {
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot: snapshot.clone(),
                    completion: Completion::Refresh,
                    notice: Some("Automatic sync finished".into()),
                    error: None,
                })
            };
            let _ = update(&mut state, Message::Completed(sync, result));
            assert_eq!(state.error.as_deref(), Some(foreground_error.as_str()));
            assert_eq!(state.background_error.is_some(), fail_sync);
            assert!(is_quiescent(&state));
        }
        let _ = update(&mut state, Message::NameChanged("Fixed draft".into()));
        let _ = update(&mut state, Message::Save);
        let save = state.pending.as_ref().unwrap().ticket.clone();
        let _ = update(
            &mut state,
            Message::Completed(
                save,
                Ok(Outcome {
                    sync_runs: Vec::new(),
                    refresh_failed: false,
                    snapshot,
                    completion: Completion::SaveDraft,
                    notice: None,
                    error: None,
                }),
            ),
        );
        assert!(state.error.is_none());
        assert!(state.background_error.is_none());
        assert!(state.draft.is_none());
    }

    #[test]
    fn explicit_retry_clears_only_the_matching_complete_background_scope() {
        for sync_failure in [false, true] {
            let mut state = ready();
            let snapshot = state.snapshot.clone().unwrap();
            let _ = update(&mut state, Message::Tick);
            if sync_failure {
                let poll = state.pending.as_ref().unwrap().ticket.clone();
                let _ = update(
                    &mut state,
                    Message::Completed(
                        poll,
                        Ok(Outcome {
                            sync_runs: Vec::new(),
                            refresh_failed: false,
                            snapshot: snapshot.clone(),
                            completion: Completion::Poll,
                            notice: None,
                            error: None,
                        }),
                    ),
                );
            }
            let failed = state.pending.as_ref().unwrap().ticket.clone();
            let _ = update(
                &mut state,
                Message::Completed(failed, Err("Background work failed".into())),
            );
            assert!(state.background_error.is_some());
            if sync_failure {
                let _ = update(&mut state, Message::Sync(snapshot.sets[0].id.clone()));
                let single = state.pending.as_ref().unwrap().ticket.clone();
                let _ = update(
                    &mut state,
                    Message::Completed(
                        single,
                        Ok(Outcome {
                            sync_runs: Vec::new(),
                            refresh_failed: false,
                            snapshot: snapshot.clone(),
                            completion: Completion::Refresh,
                            notice: None,
                            error: None,
                        }),
                    ),
                );
                assert!(
                    state.background_error.is_some(),
                    "one folder is not the entire failed batch"
                );
                state.draft = render_fixture(RenderFixture::Draft).draft;
                let _ = update(&mut state, Message::Save);
                let save = state.pending.as_ref().unwrap().ticket.clone();
                let _ = update(
                    &mut state,
                    Message::Completed(
                        save,
                        Ok(Outcome {
                            sync_runs: Vec::new(),
                            refresh_failed: false,
                            snapshot: snapshot.clone(),
                            completion: Completion::SaveDraft,
                            notice: None,
                            error: None,
                        }),
                    ),
                );
                assert!(
                    state.background_error.is_some(),
                    "saving another folder does not resolve the failed batch"
                );
            }
            let _ = update(
                &mut state,
                if sync_failure {
                    Message::SyncAll
                } else {
                    Message::Refresh
                },
            );
            let retry = state.pending.as_ref().unwrap().ticket.clone();
            let _ = update(
                &mut state,
                Message::Completed(
                    retry,
                    Ok(Outcome {
                        sync_runs: Vec::new(),
                        refresh_failed: false,
                        snapshot,
                        completion: if sync_failure {
                            Completion::Refresh
                        } else {
                            Completion::Load
                        },
                        notice: None,
                        error: None,
                    }),
                ),
            );
            assert!(state.background_error.is_none());
            assert_ne!(status_label(&state), "Needs attention");
            assert!(is_quiescent(&state));
        }
    }
}
