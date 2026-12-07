//! Private presentation consumer. No SDK mutations or filesystem authority here.
/// Presentation-only state from the existing reducer fixtures. No executor or RPC.
#[cfg(test)]
pub(crate) fn populated_render_fixture() -> State {
    tests::populated_for_render()
}

#[cfg(test)]
pub(crate) fn local_report_render_fixture(case: &str) -> State {
    tests::local_report_for_render(case)
}
#[cfg(test)]
pub(crate) fn peer_report_render_fixture(case: &str) -> State {
    tests::peer_report_for_render(case)
}

#[cfg(test)]
#[path = "managed_files_view_tests.rs"]
mod tests;
use super::managed::{
    Action, Attachment, Context, LocalReview, PeerAction, PeerCandidate, PeerObservedRun,
    PeerOutcome, PendingApproval, State,
};
use crate::app::keyboard;
use crate::app::semantics::Accessibility;

#[path = "managed_files_semantics.rs"]
mod semantic_adapter;
pub use semantic_adapter::{SemanticTarget, semantic_revision};

#[path = "managed_folder_access.rs"]
mod folder_access;
pub use folder_access::{
    FolderAccessIntent, FolderAccessSnapshot, access_intent_current, folder_access_control_id,
    reconcile_access,
};

pub fn resolve_semantic(ui: &UiState, state: &State, target: SemanticTarget) -> Option<Message> {
    semantic_adapter::resolve(ui, state, target)
}
use centeral_sdk::managed_sync::{ManagedSyncRequestRecord, ManagedSyncStatus};
use centeral_sdk::protocol::AppRecord;
use centeralsync_core::{RootSnapshot, SyncMode};
use iced::widget::{Space, button, column, container, row, scrollable, text};
use iced::{Element, Length, Task};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerToken {
    pub generation: u64,
    pub context: Context,
    pub request: ManagedSyncRequestRecord,
}

#[derive(Clone, Debug)]
pub enum Effect {
    ReviewAccess(Box<FolderAccessIntent>),
    ConfirmDeferred { context: Context, action: Action },
    ChooseFolder(PickerToken),
    Run { context: Context, action: Action },
}

#[derive(Clone, Debug)]
pub enum Message {
    ToggleAccess(Context, Attachment),
    ReviewAccess(Box<FolderAccessIntent>),
    AllApplications(Option<Context>),
    Review(Context, ManagedSyncRequestRecord),
    ChooseFolder(u64),
    FolderChosen(PickerToken, Result<Option<RootSnapshot>, String>),
    Direction(u64, SyncMode),
    Relinquished(u64, bool),
    Approve(u64),
    AskAction(Context, Action),
    AskDeferred(Context, Action),
    ConfirmAction(u64),
    Cancel(u64),
    Run(Context, Action),
    ToggleCopies(Context, Attachment),
    ToggleTechnicalDetails(Context, u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Form {
    Approval {
        token: PickerToken,
        root: Option<RootSnapshot>,
        mode: SyncMode,
        relinquished: bool,
        choosing: bool,
        error: Option<String>,
    },
    Confirm {
        deferred: bool,
        generation: u64,
        context: Context,
        action: Action,
    },
}

#[derive(Default, Debug)]
pub struct UiState {
    semantic_revision: u64,
    semantic_cache: Option<semantic_adapter::AdmissionState>,
    sequence: u64,
    application_filter: Option<String>,
    expanded_copies: Vec<(Context, Attachment)>,
    expanded_access: Vec<(Context, Attachment)>,
    folder_access: Option<folder_access::Snapshot>,
    technical_details: Option<(Context, u64)>,
    form: Option<Form>,
    // Retained after Cancel/context replacement until the actual picker returns.
    picker: Option<PickerToken>,
}

impl Form {
    fn generation(&self) -> u64 {
        match self {
            Self::Approval { token, .. } => token.generation,
            Self::Confirm { generation, .. } => *generation,
        }
    }
    fn context(&self) -> &Context {
        match self {
            Self::Approval { token, .. } => &token.context,
            Self::Confirm { context, .. } => context,
        }
    }
}

fn technical_form<'a>(
    ui: &'a UiState,
    state: &State,
    context: &Context,
    generation: u64,
) -> Option<&'a Form> {
    ui.form.as_ref().filter(|form| {
        form.generation() == generation
            && form.context() == context
            && state.context() == Some(context)
            && matches!(
                form,
                Form::Approval { .. }
                    | Form::Confirm {
                        action: Action::Decline(_) | Action::CancelApproval(_),
                        ..
                    }
            )
    })
}
fn technical_expanded(ui: &UiState, context: &Context, generation: u64) -> bool {
    ui.technical_details
        .as_ref()
        .is_some_and(|(bound, selected)| bound == context && *selected == generation)
}

fn request_current(state: &State, context: &Context, request: &ManagedSyncRequestRecord) -> bool {
    state.pending().is_none() && request_snapshot_current(state, context, request)
}

// A background read withholds actions without changing the reviewed snapshot.
fn request_snapshot_current(
    state: &State,
    context: &Context,
    request: &ManagedSyncRequestRecord,
) -> bool {
    state.context() == Some(context)
        && state.loaded()
        && state.deferred().is_none()
        && request.status == ManagedSyncStatus::Pending
        && !state.application_held(&request.app_id)
        && request.intent.expected_account == context.account_id
        && state
            .requests()
            .iter()
            .filter(|row| *row == request)
            .count()
            == 1
        && !state.pending_approvals().iter().any(|p| {
            p.review.request.app_id == request.app_id
                && p.review.request.operation_id == request.operation_id
        })
}

fn integration_name<'a>(apps: &'a [AppRecord], id: &'a str) -> &'a str {
    let mut matching = apps.iter().filter(|app| app.id == id);
    match (matching.next(), matching.next()) {
        (Some(app), None) if !app.display_name.trim().is_empty() => &app.display_name,
        _ => id,
    }
}
fn integration_identity(apps: &[AppRecord], id: &str) -> String {
    let name = integration_name(apps, id);
    if name == id {
        id.to_owned()
    } else {
        format!("{name} · {id}")
    }
}

fn matching_set(item: &Attachment) -> Option<&centeralsync_core::SyncSet> {
    item.set.as_ref().filter(|set| {
        set.id == item.sync_point_id
            && set.account_id.as_deref() == Some(item.account_id.as_str())
            && set.local_root == item.local_root
            && set.mode == item.mode
    })
}

fn attachment_name<'a>(state: &'a State, item: &'a Attachment) -> &'a str {
    let mut requests = state.requests().iter().filter(|request| {
        state.loaded()
            && state
                .context()
                .is_some_and(|context| context.account_id == item.account_id)
            && !item.needs_review
            && request.attachment_id.as_deref() == Some(item.id.as_str())
            && request.app_id == item.application_id
            && request.intent.expected_account == item.account_id
            && request.revision == item.revision
            && request.status != ManagedSyncStatus::NeedsReview
            && request.selected_mode
                == Some(match item.mode {
                    SyncMode::SendReceive => {
                        centeral_sdk::managed_sync::ManagedSyncMode::SendReceive
                    }
                    SyncMode::SendOnly => centeral_sdk::managed_sync::ManagedSyncMode::SendOnly,
                    SyncMode::ReceiveOnly => {
                        centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly
                    }
                })
            && request.intent.descriptor.set_id() == item.sync_point_id
    });
    if let Some(request) = requests.next()
        && requests.next().is_none()
        && !request.intent.descriptor.name().trim().is_empty()
    {
        return request.intent.descriptor.name();
    }
    if let Some(set) = matching_set(item)
        && !set.name.trim().is_empty()
    {
        return &set.name;
    }
    if !item.application_name.trim().is_empty() && item.application_name != item.application_id {
        &item.application_name
    } else {
        "Application folder"
    }
}

fn preserved_copies(item: &Attachment) -> &[String] {
    matching_set(item).map_or(&[], |set| set.preserved_copies.as_slice())
}

fn copies_current(state: &State, context: &Context, item: &Attachment) -> bool {
    state.context() == Some(context)
        && item.account_id == context.account_id
        && state.loaded()
        && !preserved_copies(item).is_empty()
        && state
            .attachments()
            .iter()
            .filter(|row| row.id == item.id)
            .count()
            == 1
        && state.attachments().iter().any(|row| row == item)
}

fn copies_expanded(ui: &UiState, context: &Context, item: &Attachment) -> bool {
    ui.expanded_copies
        .iter()
        .any(|(bound, row)| bound == context && row == item)
}

fn service_waiting(state: &State, row: &Attachment) -> bool {
    state.requests().iter().any(|request| {
        request.attachment_id.as_deref() == Some(row.id.as_str())
            && matches!(
                request.status,
                ManagedSyncStatus::Pausing
                    | ManagedSyncStatus::Stopping
                    | ManagedSyncStatus::NeedsReview
            )
    })
}

fn action_current(state: &State, action: &Action) -> bool {
    match action {
        Action::Refresh => state.context().is_some() && state.pending().is_none(),
        Action::Peer(action) => state.peer_action_current(action),
        Action::Sync(row) => {
            state.can_sync(row) && !row.needs_review && !service_waiting(state, row)
        }
        Action::Resume(row) => {
            state.can_change(row)
                && !row.enabled
                && !row.needs_review
                && !state.application_held(&row.application_id)
                && !service_waiting(state, row)
        }
        Action::Recover(row) => state.can_recover(row),
        Action::AcknowledgeDrain(row) => state.can_acknowledge_deferred(row),
        Action::FinishSetup(row) => state.can_finish_setup(row) && !row.needs_review,
        Action::StopApplication(_) => false,
        Action::Decline(request) => state
            .context()
            .is_some_and(|context| request_current(state, context, request)),
        Action::Pause(row) | Action::Stop(row) => {
            let ordinary = state.can_change(row);
            let draining = state.deferred().is_none()
                && state.attachments().iter().any(|current| current == row)
                && state.pending().is_some_and(|ticket| {
                    state.context() == Some(&ticket.context)
                        && matches!(&ticket.action, Action::Sync(active) if active == row)
                });
            (ordinary || draining)
                && !row.stopped
                && (!matches!(action, Action::Pause(_)) || row.enabled)
        }
        Action::ResolveApproval(pending) | Action::CancelApproval(pending) => {
            state.pending().is_none()
                && state.deferred().is_none()
                && state.loaded()
                && (!matches!(action, Action::ResolveApproval(_))
                    || !state.application_held(&pending.review.request.app_id))
                && state
                    .context()
                    .is_some_and(|c| c.account_id == pending.review.request.intent.expected_account)
                && state
                    .pending_approvals()
                    .iter()
                    .filter(|p| *p == pending)
                    .count()
                    == 1
        }
        Action::Approve(review) => {
            request_current(
                state,
                match state.context() {
                    Some(c) => c,
                    None => return false,
                },
                &review.request,
            ) && review.caller_relinquished
        }
    }
}

fn deferred_current(state: &State, action: &Action) -> bool {
    let (Some(old), Some(context)) = (state.deferred(), state.context()) else {
        return false;
    };
    let (captured, current) = match (old, action) {
        (Action::Pause(old), Action::Pause(next)) if next.enabled => (old, next),
        (Action::Stop(old), Action::Stop(next)) => (old, next),
        _ => return false,
    };
    state.loaded()
        && state.pending().is_none()
        && !current.stopped
        && captured.id == current.id
        && captured.account_id == current.account_id
        && current.account_id == context.account_id
        && state
            .attachments()
            .iter()
            .filter(|row| *row == current)
            .count()
            == 1
}

/// Presentation scope only. Existing work and native folders are untouched.
pub fn select_application(ui: &mut UiState, app_id: Option<String>) -> bool {
    if ui.picker.is_some()
        || app_id
            .as_ref()
            .is_some_and(|id| !centeral_sdk::protocol::validate_app_id(id))
    {
        return false;
    }
    if ui.form.is_some() || ui.application_filter != app_id {
        semantic_adapter::invalidate(ui);
    }
    ui.form = None;
    ui.technical_details = None;
    if ui.application_filter != app_id {
        ui.expanded_copies.clear();
    }
    ui.application_filter = app_id;
    true
}
fn in_scope(ui: &UiState, app_id: &str) -> bool {
    ui.application_filter
        .as_deref()
        .is_none_or(|selected| selected == app_id)
}

pub fn reconcile(ui: &mut UiState, state: &State) {
    ui.expanded_access
        .retain(|(context, item)| folder_access::row_current(state, context, item));
    if ui
        .folder_access
        .as_ref()
        .is_some_and(|snapshot| state.context() != Some(&snapshot.context))
    {
        ui.folder_access = None;
    }
    if ui
        .technical_details
        .as_ref()
        .is_some_and(|(context, generation)| {
            technical_form(ui, state, context, *generation).is_none()
        })
    {
        ui.technical_details = None;
    }
    ui.expanded_copies
        .retain(|(context, item)| copies_current(state, context, item));
    if ui
        .form
        .as_ref()
        .is_some_and(|form| state.context() != Some(form.context()))
    {
        ui.form = None;
    }
    semantic_adapter::synchronize(ui, state);
}

fn launcher(context: &Context, action: &Action) -> String {
    let key = match action {
        Action::Pause(row) | Action::Resume(row) => row_key("attachment", row),
        Action::AcknowledgeDrain(row) => row_key("acknowledge", row),
        Action::Sync(row) => row_key("sync", row),
        Action::Stop(row) => row_key("stop", row),
        Action::Recover(row) => row_key("recover", row),
        Action::FinishSetup(row) => row_key("finish", row),
        Action::ResolveApproval(p) => request_key(&p.review.request),
        Action::CancelApproval(p) => format!("cancel-approval:{}", request_key(&p.review.request)),
        Action::Approve(r) => request_key(&r.request),
        Action::Decline(r) => format!("decline:{}", request_key(r)),
        Action::StopApplication(app) => format!("app:{app}"),
        Action::Refresh => "refresh".into(),
        Action::Peer(action) => row_key("peer-reports", action.attachment()),
    };
    control_id(context, &key)
}
fn request_key(request: &ManagedSyncRequestRecord) -> String {
    format!(
        "request:{}:{}:{}:{}",
        request.app_id,
        request.operation_id.namespace,
        request.operation_id.sequence,
        request.revision
    )
}
fn row_key(prefix: &str, row: &Attachment) -> String {
    format!("{prefix}:{}:{}", row.id, row.revision)
}

fn control_id(context: &Context, suffix: &str) -> String {
    format!(
        "managed-folders:{}:{}:{suffix}",
        context.account_id, context.generation
    )
}

pub fn update(
    ui: &mut UiState,
    state: &State,
    message: Message,
) -> (Task<Message>, Option<Effect>) {
    reconcile(ui, state);
    let result = update_inner(ui, state, message);
    semantic_adapter::synchronize(ui, state);
    result
}

fn update_inner(
    ui: &mut UiState,
    state: &State,
    message: Message,
) -> (Task<Message>, Option<Effect>) {
    let none = || (Task::none(), None);
    match message {
        Message::ToggleAccess(context, item) => {
            if ui.form.is_some()
                || ui.picker.is_some()
                || !in_scope(ui, &item.application_id)
                || !folder_access::row_current(state, &context, &item)
            {
                return none();
            }
            if let Some(index) = ui
                .expanded_access
                .iter()
                .position(|(bound, row)| bound == &context && row == &item)
            {
                ui.expanded_access.remove(index);
            } else {
                ui.expanded_access.push((context, item));
            }
            none()
        }
        Message::ReviewAccess(intent) => {
            if !folder_access::expanded(ui, &intent.context, &intent.expected_attachment)
                || !access_intent_current(ui, state, &intent)
            {
                return none();
            }
            (Task::none(), Some(Effect::ReviewAccess(intent)))
        }
        Message::ToggleTechnicalDetails(context, generation) => {
            if technical_form(ui, state, &context, generation).is_none() {
                return none();
            }
            ui.technical_details = if technical_expanded(ui, &context, generation) {
                None
            } else {
                Some((context, generation))
            };
            none()
        }
        Message::ToggleCopies(context, item) => {
            if ui.form.is_some()
                || ui.picker.is_some()
                || !in_scope(ui, &item.application_id)
                || !copies_current(state, &context, &item)
            {
                return none();
            }
            if let Some(index) = ui
                .expanded_copies
                .iter()
                .position(|(bound, row)| bound == &context && row == &item)
            {
                ui.expanded_copies.remove(index);
            } else {
                ui.expanded_copies.push((context, item));
            }
            none()
        }
        Message::AllApplications(expected) => {
            if ui.form.is_none() && ui.picker.is_none() && state.context() == expected.as_ref() {
                ui.application_filter = None;
                ui.expanded_copies.clear();
                return (
                    expected.as_ref().map_or_else(Task::none, |context| {
                        keyboard::focus_if_present(control_id(context, "refresh"))
                    }),
                    None,
                );
            }
            none()
        }
        Message::Review(context, request) => {
            if ui.form.is_some()
                || ui.picker.is_some()
                || !request_current(state, &context, &request)
            {
                return none();
            }
            let Some(generation) = ui.sequence.checked_add(1) else {
                return none();
            };
            ui.sequence = generation;
            ui.form = Some(Form::Approval {
                token: PickerToken {
                    generation,
                    context: context.clone(),
                    request,
                },
                root: None,
                mode: SyncMode::ReceiveOnly,
                relinquished: false,
                choosing: false,
                error: None,
            });
            (
                keyboard::focus_if_present(control_id(&context, &format!("cancel:{generation}"))),
                None,
            )
        }
        Message::ChooseFolder(generation) => {
            if ui.picker.is_some() {
                return none();
            }
            let Some(Form::Approval {
                token,
                choosing,
                error,
                ..
            }) = ui.form.as_mut()
            else {
                return none();
            };
            if token.generation != generation
                || *choosing
                || !request_current(state, &token.context, &token.request)
            {
                return none();
            }
            *choosing = true;
            *error = None;
            ui.picker = Some(token.clone());
            (Task::none(), Some(Effect::ChooseFolder(token.clone())))
        }
        Message::FolderChosen(expected, result) => {
            if ui.picker.as_ref() != Some(&expected) {
                return none();
            }
            ui.picker = None;
            let Some(Form::Approval {
                token,
                root,
                choosing,
                error,
                relinquished,
                ..
            }) = ui.form.as_mut()
            else {
                return none();
            };
            if *token != expected || !*choosing {
                return none();
            }
            *choosing = false;
            if !request_current(state, &token.context, &token.request) {
                *root = None;
                *error = Some("The request changed or became unavailable while choosing a folder. No folder was accepted. Cancel and refresh, or choose again when the request is available.".into());
                return none();
            }
            match result {
                Ok(Some(selected)) => {
                    *root = Some(selected);
                    *relinquished = false;
                    *error = None;
                }
                Ok(None) => {
                    *error = Some(
                        if root.is_some() {
                            "No new folder was selected. Your previous folder is unchanged."
                        } else {
                            "No folder was selected. Choose a folder to continue."
                        }
                        .into(),
                    );
                }
                Err(failure) => *error = Some(failure),
            }
            (
                keyboard::focus_if_present(control_id(
                    &token.context,
                    &format!("choose:{}", token.generation),
                )),
                None,
            )
        }
        Message::Direction(generation, next) => {
            if let Some(Form::Approval {
                token,
                mode,
                choosing,
                ..
            }) = ui.form.as_mut()
                && token.generation == generation
                && !*choosing
                && request_current(state, &token.context, &token.request)
            {
                *mode = next;
            }
            none()
        }
        Message::Relinquished(generation, next) => {
            if let Some(Form::Approval {
                token,
                relinquished,
                choosing,
                ..
            }) = ui.form.as_mut()
                && token.generation == generation
                && !*choosing
                && request_current(state, &token.context, &token.request)
            {
                *relinquished = next;
            }
            none()
        }
        Message::Approve(generation) => {
            let Some(Form::Approval {
                token,
                root: Some(root),
                mode,
                relinquished: true,
                choosing: false,
                ..
            }) = ui.form.as_ref()
            else {
                return none();
            };
            if token.generation != generation
                || !request_current(state, &token.context, &token.request)
            {
                return none();
            }
            let context = token.context.clone();
            let action = Action::Approve(LocalReview {
                request: token.request.clone(),
                root: root.clone(),
                mode: *mode,
                caller_relinquished: true,
            });
            ui.form = None;
            (Task::none(), Some(Effect::Run { context, action }))
        }
        Message::AskDeferred(context, action) => {
            if ui.form.is_some()
                || ui.picker.is_some()
                || state.context() != Some(&context)
                || !deferred_current(state, &action)
            {
                return none();
            }
            let Some(generation) = ui.sequence.checked_add(1) else {
                return none();
            };
            ui.sequence = generation;
            ui.form = Some(Form::Confirm {
                deferred: true,
                generation,
                context: context.clone(),
                action,
            });
            (
                keyboard::focus_if_present(control_id(&context, &format!("cancel:{generation}"))),
                None,
            )
        }
        Message::AskAction(context, action) => {
            if ui.form.is_some()
                || ui.picker.is_some()
                || state.context() != Some(&context)
                || !action_current(state, &action)
                || !matches!(
                    action,
                    Action::Pause(_)
                        | Action::Stop(_)
                        | Action::CancelApproval(_)
                        | Action::Recover(_)
                        | Action::Decline(_)
                )
            {
                return none();
            }
            let Some(generation) = ui.sequence.checked_add(1) else {
                return none();
            };
            ui.sequence = generation;
            ui.form = Some(Form::Confirm {
                deferred: false,
                generation,
                context: context.clone(),
                action,
            });
            (
                keyboard::focus_if_present(control_id(&context, &format!("cancel:{generation}"))),
                None,
            )
        }
        Message::ConfirmAction(generation) => {
            let Some(Form::Confirm {
                generation: current,
                deferred,
                context,
                action,
            }) = ui.form.as_ref()
            else {
                return none();
            };
            if *current != generation
                || state.context() != Some(context)
                || !(if *deferred {
                    deferred_current(state, action)
                } else {
                    action_current(state, action)
                })
            {
                return none();
            }
            let effect = if *deferred {
                Effect::ConfirmDeferred {
                    context: context.clone(),
                    action: action.clone(),
                }
            } else {
                Effect::Run {
                    context: context.clone(),
                    action: action.clone(),
                }
            };
            ui.form = None;
            (Task::none(), Some(effect))
        }
        Message::Cancel(generation) => {
            let Some(form) = ui.form.as_ref() else {
                return none();
            };
            if form.generation() != generation || state.context() != Some(form.context()) {
                return none();
            }
            let focus = match form {
                Form::Approval { token, .. } => {
                    if request_current(state, &token.context, &token.request) {
                        control_id(&token.context, &request_key(&token.request))
                    } else {
                        control_id(&token.context, "refresh")
                    }
                }
                Form::Confirm {
                    context,
                    action,
                    deferred,
                    ..
                } => {
                    if *deferred && deferred_current(state, action) {
                        control_id(context, "deferred-review")
                    } else if action_current(state, action) {
                        launcher(context, action)
                    } else {
                        control_id(context, "refresh")
                    }
                }
            };
            ui.form = None;
            ui.technical_details = None;
            (keyboard::focus_if_present(focus), None)
        }
        Message::Run(context, action) => {
            if ui.form.is_some()
                || ui.picker.is_some()
                || state.context() != Some(&context)
                || !action_current(state, &action)
                || matches!(
                    action,
                    Action::Approve(_)
                        | Action::Pause(_)
                        | Action::Stop(_)
                        | Action::CancelApproval(_)
                        | Action::Recover(_)
                        | Action::Decline(_)
                )
            {
                return none();
            }
            (Task::none(), Some(Effect::Run { context, action }))
        }
    }
}

pub fn dismiss(ui: &mut UiState, state: &State) -> (Task<Message>, Option<Effect>) {
    match ui.form.as_ref() {
        Some(form) => update(ui, state, Message::Cancel(form.generation())),
        None => (Task::none(), None),
    }
}
pub fn has_form(ui: &UiState, state: &State) -> bool {
    ui.form
        .as_ref()
        .is_some_and(|f| state.context() == Some(f.context()))
}

pub fn keyboard_focus_scope(ui: &UiState, state: &State) -> Option<iced::widget::Id> {
    ui.form
        .as_ref()
        .filter(|form| state.context() == Some(form.context()))
        .map(|form| {
            iced::widget::Id::from(control_id(
                form.context(),
                &format!("review:{}", form.generation()),
            ))
        })
}

pub fn peer_in_scope(ui: &UiState, state: &State) -> bool {
    state
        .peer_attachment()
        .is_none_or(|row| in_scope(ui, &row.application_id))
}

pub fn is_quiescent(ui: &UiState) -> bool {
    ui.picker.is_none()
}

fn line(value: impl Into<String>) -> Element<'static, Message> {
    text(value.into())
        .size(14)
        .width(Length::Fill)
        .wrapping(text::Wrapping::WordOrGlyph)
        .into()
}
fn card<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content)
        .padding(12)
        .width(Length::Fill)
        .style(super::super::elevated_surface_style)
        .into()
}
fn mode_label(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::SendReceive => "Send and receive",
        SyncMode::SendOnly => "Send only",
        SyncMode::ReceiveOnly => "Receive only",
    }
}
fn mode_effect(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::SendReceive => {
            "Read and publish local changes; apply remote changes and deletions here. Conflicting edits may need review."
        }
        SyncMode::SendOnly => {
            "Read and publish local changes; do not apply remote changes here. This choice does not revoke existing filesystem permissions."
        }
        SyncMode::ReceiveOnly => {
            "Apply remote changes and deletions here; do not publish local edits. Conflicting local edits are preserved for review."
        }
    }
}
fn bundle(request: &ManagedSyncRequestRecord) -> Element<'static, Message> {
    let mut body = column![
        line(format!("Application ID: {}", request.app_id)),
        line(format!("Account: {}", request.intent.expected_account)),
        line(format!(
            "Folder point: {}",
            request.intent.descriptor.set_id()
        )),
        line(format!("Request revision: {}", request.revision))
    ]
    .width(Length::Fill)
    .spacing(8);
    for resource in &request.intent.expected_bundle {
        body = body.push(line(format!(
            "{} · {:?}\nIdentity: {}",
            resource.key.resource_id, resource.kind, resource.public_key
        )));
    }
    body.into()
}

fn technical_disclosure(
    ui: &UiState,
    form: &Form,
    state: &State,
    owner: &Accessibility,
    request: &ManagedSyncRequestRecord,
) -> Element<'static, Message> {
    let context = form.context();
    let generation = form.generation();
    let expanded = technical_expanded(ui, context, generation);
    let toggle = semantic_adapter::control(
        ui,
        state,
        owner,
        control_id(context, &format!("technical:{generation}")),
        if expanded {
            "Hide account and resource details"
        } else {
            "Show account and resource details"
        },
        technical_form(ui, state, context, generation)
            .is_some()
            .then(|| Message::ToggleTechnicalDetails(context.clone(), generation)),
    );
    let details = if expanded {
        bundle(request)
    } else {
        Space::new().height(0).into()
    };
    iced::widget::Column::from_vec(vec![toggle, details])
        .width(Length::Fill)
        .spacing(8)
        .into()
}

pub fn view<'a>(
    ui: &'a UiState,
    state: &'a State,
    owner: &'a Accessibility,
    apps: &[AppRecord],
) -> Element<'a, Message> {
    let control = |id: String, label: &str, message: Option<Message>| {
        semantic_adapter::control(ui, state, owner, id, label, message)
    };
    if let Some(form) = ui
        .form
        .as_ref()
        .filter(|f| state.context() == Some(f.context()))
    {
        return view_form(ui, form, state, owner, apps);
    }
    if ui.picker.is_some() {
        return column![text("Application folders").size(24), line("Waiting for the folder picker to close. Its result will not approve a canceled or replaced review.")].spacing(12).into();
    }
    let context = state.context();
    let all_apps: Element<'_, Message> = if ui.application_filter.is_some() {
        control(
            "managed-folders-all-apps".into(),
            "All apps",
            Some(Message::AllApplications(context.cloned())),
        )
    } else {
        Space::new().width(0).height(0).into()
    };
    let refresh: Element<'_, Message> = context
        .map(|context| {
            control(
                control_id(context, "refresh"),
                "Refresh",
                action_current(state, &Action::Refresh)
                    .then(|| Message::Run(context.clone(), Action::Refresh)),
            )
        })
        .unwrap_or_else(|| Space::new().width(0).height(0).into());
    // Fixed header slots keep Refresh stable when a filter or snapshot changes.
    let header = iced::widget::Row::from_vec(vec![
        crate::app::semantics_groups::text(
            "managed-folder-pane-heading",
            iced_winit::accessibility::TextRole::Heading,
            "Managed for your apps".into(),
            false,
            text("Managed for your apps").size(16).width(Length::Fill),
        ),
        all_apps,
        refresh,
    ])
    .width(Length::Fill)
    .spacing(8)
    .align_y(iced::alignment::Vertical::Center);
    let mut body = iced::widget::Column::from_vec(vec![header.into()])
        .width(Length::Fill)
        .spacing(8);
    if let Some(app) = &ui.application_filter {
        body = body.push(line(format!("Showing application: {app}")));
    }
    let Some(context) = context else {
        return body
            .push(line(
                "Application folders are unavailable until your account connection is ready.",
            ))
            .into();
    };
    if let Some(error) = state.error() {
        body = body.push(card(line(error)));
    }
    if let Some(error) = state.shutdown_error() {
        body = body.push(card(line(format!("Cleanup needs attention: {error}"))));
    }
    if let Some(deferred) = state.deferred() {
        if state.pending().is_some() {
            body = body.push(line(match deferred {
                Action::Stop(_) => {
                    "Stopping after current work finishes. Files and remote access will be kept."
                }
                _ => "Pausing after current work finishes.",
            }));
        } else {
            body = body.push(line("The pending pause or stop needs review of the current folder state. It has not been replayed."));
            if let Action::Pause(old) | Action::Stop(old) = deferred
                && let Some(current) = state
                    .attachments()
                    .iter()
                    .find(|row| row.id == old.id && row.account_id == old.account_id)
            {
                if state.can_acknowledge_deferred(current) {
                    body = body.push(control(
                        control_id(context, &row_key("acknowledge", current)),
                        if current.stopped {
                            "Acknowledge stopped state"
                        } else {
                            "Acknowledge paused state"
                        },
                        Some(Message::Run(
                            context.clone(),
                            Action::AcknowledgeDrain(current.clone()),
                        )),
                    ));
                }
                let action = if matches!(deferred, Action::Pause(_)) {
                    Action::Pause(current.clone())
                } else {
                    Action::Stop(current.clone())
                };
                body = body.push(control(
                    control_id(context, "deferred-review"),
                    "Review pending action",
                    deferred_current(state, &action)
                        .then(|| Message::AskDeferred(context.clone(), action)),
                ));
            }
        }
    } else if state.pending().is_some() {
        body = body.push(line("Working on application folders…"));
    }
    if !state.loaded() {
        body = body.push(line(
            "Folder status has not loaded. Refresh to read the current requests and attachments.",
        ));
    } else {
        for pending in state
            .pending_approvals()
            .iter()
            .filter(|pending| in_scope(ui, &pending.review.request.app_id))
        {
            body = body.push(pending_card(ui, context, state, pending, owner, apps));
        }
        for request in state.requests().iter().filter(|r| {
            in_scope(ui, &r.app_id)
                && r.status == ManagedSyncStatus::Pending
                && !state.pending_approvals().iter().any(|p| {
                    p.review.request.app_id == r.app_id
                        && p.review.request.operation_id == r.operation_id
                })
        }) {
            body = body.push(card(
                column![
                    text(request.intent.descriptor.name().to_owned()).size(18),
                    line(format!(
                        "Requested by {}",
                        integration_name(apps, &request.app_id)
                    )),
                    line("Choose a local folder and sync direction before approving."),
                    row![
                        control(
                            control_id(context, &request_key(request)),
                            "Review request",
                            request_current(state, context, request)
                                .then(|| Message::Review(context.clone(), request.clone())),
                        ),
                        control(
                            control_id(context, &format!("decline:{}", request_key(request))),
                            "Decline request",
                            request_current(state, context, request).then(|| Message::AskAction(
                                context.clone(),
                                Action::Decline(request.clone())
                            )),
                        ),
                    ]
                    .spacing(8)
                    .wrap()
                ]
                .spacing(8),
            ));
        }
        for attachment in state
            .attachments()
            .iter()
            .filter(|row| in_scope(ui, &row.application_id))
        {
            body = body.push(attachment_card(ui, context, state, attachment, owner, apps));
        }
        for request in state.requests().iter().filter(|r| {
            in_scope(ui, &r.app_id)
                && r.status != ManagedSyncStatus::Pending
                && !r
                    .attachment_id
                    .as_ref()
                    .is_some_and(|id| state.attachments().iter().any(|row| &row.id == id))
        }) {
            body = body.push(card(column![line(request.intent.descriptor.name().to_owned()), line(format!("{} · {:?}", request.app_id, request.status)), line(if request.status.is_terminal() { "This saved request is closed and will not be restarted." } else { "No ready local attachment is shown. Refresh to read the current management state." })].spacing(8)));
        }
        if !state.requests().iter().any(|r| in_scope(ui, &r.app_id))
            && !state
                .attachments()
                .iter()
                .any(|row| in_scope(ui, &row.application_id))
            && !state
                .pending_approvals()
                .iter()
                .any(|p| in_scope(ui, &p.review.request.app_id))
        {
            body = body.push(card(line("No application folders yet. An app can request a sync point; you choose its local folder and direction here.")));
        }
    }
    scrollable(body)
        .id("managed-folders-content")
        .spacing(4)
        .height(Length::Fill)
        .into()
}

fn pending_card<'a>(
    ui: &UiState,
    context: &Context,
    state: &State,
    pending: &'a PendingApproval,
    owner: &Accessibility,
    apps: &[AppRecord],
) -> Element<'a, Message> {
    let control = |id: String, label: &str, message: Option<Message>| {
        semantic_adapter::control(ui, state, owner, id, label, message)
    };
    let resolve = Action::ResolveApproval(pending.clone());
    let cancel = Action::CancelApproval(pending.clone());
    card(column![text(pending.review.request.intent.descriptor.name().to_owned()).size(18), line(format!("Approval needs resolution · {}", integration_identity(apps, &pending.review.request.app_id))), line(pending.review.root.selected_path().display().to_string()), line("The saved approval identity is retained. Resolve checks its actual outcome; it does not create a new approval."), control(control_id(context, &request_key(&pending.review.request)), "Resolve approval", action_current(state, &resolve).then(|| Message::Run(context.clone(), resolve))), control(control_id(context, &format!("cancel-approval:{}", request_key(&pending.review.request))), "Cancel saved approval", action_current(state, &cancel).then(|| Message::AskAction(context.clone(), cancel)))].spacing(8))
}

#[derive(Debug, PartialEq, Eq)]
struct LocalRunPresentation {
    summary: String,
    summary_is_error: bool,
    age: Option<String>,
    retained_error: Option<String>,
}

fn local_run_presentation(
    state: &State,
    item: &Attachment,
    needs_review: bool,
) -> LocalRunPresentation {
    use centeral::service::{
        ManagedLocalRunObservation as Observation, ManagedLocalRunStatus as Status,
    };
    let retained_error = if needs_review {
        item.last_result.clone()
    } else {
        None
    };
    if state
        .pending()
        .is_some_and(|ticket| matches!(&ticket.action, Action::Sync(row) if row == item))
    {
        return LocalRunPresentation {
            summary: "Sync requested; waiting for its result".into(),
            summary_is_error: false,
            age: None,
            retained_error,
        };
    }
    if let Some(report) = state.local_report(item) {
        let (summary, age) = match &report.status {
            Status::Current {
                observation: Observation::LocalCompleted(completed),
                receipt_age,
                ..
            } => {
                let mut changes = Vec::new();
                if completed.uploaded > 0 {
                    changes.push(format!(
                        "{} {}",
                        completed.uploaded,
                        if completed.uploaded == 1 {
                            "upload"
                        } else {
                            "uploads"
                        }
                    ));
                }
                if completed.downloaded > 0 {
                    changes.push(format!(
                        "{} {}",
                        completed.downloaded,
                        if completed.downloaded == 1 {
                            "download"
                        } else {
                            "downloads"
                        }
                    ));
                }
                if completed.deleted_local > 0 {
                    changes.push(format!(
                        "{} {}",
                        completed.deleted_local,
                        if completed.deleted_local == 1 {
                            "local deletion"
                        } else {
                            "local deletions"
                        }
                    ));
                }
                if completed.deleted_remote > 0 {
                    changes.push(format!(
                        "{} {}",
                        completed.deleted_remote,
                        if completed.deleted_remote == 1 {
                            "shared deletion"
                        } else {
                            "shared deletions"
                        }
                    ));
                }
                if completed.conflicts > 0 {
                    changes.push(format!(
                        "{} {}",
                        completed.conflicts,
                        if completed.conflicts == 1 {
                            "conflict"
                        } else {
                            "conflicts"
                        }
                    ));
                }
                if completed.preserved_local > 0 {
                    changes.push(format!(
                        "{} {}",
                        completed.preserved_local,
                        if completed.preserved_local == 1 {
                            "copy preserved"
                        } else {
                            "copies preserved"
                        }
                    ));
                }
                let summary = if changes.is_empty() {
                    "Completed · no changes reported".into()
                } else {
                    format!("Completed · {}", changes.join(" · "))
                };
                let age = receipt_age
                    .checked_add(report.captured_at.elapsed())
                    .map(local_report_age)
                    .unwrap_or_else(|| "Report age unavailable".into());
                (summary, Some(age))
            }
            Status::Current {
                observation: Observation::Running,
                receipt_age,
                ..
            } => {
                let age = receipt_age
                    .checked_add(report.captured_at.elapsed())
                    .map(local_report_age)
                    .unwrap_or_else(|| "Report age unavailable".into());
                ("Reported running".into(), Some(age))
            }
            Status::Ambiguous => ("Multiple folder owners · report unavailable".into(), None),
            Status::Unknown | Status::Unavailable | Status::Current { .. } => {
                ("Run report unavailable".into(), None)
            }
        };
        let age = age.or_else(|| {
            if matches!(&report.status, Status::Unknown | Status::Unavailable) {
                item.last_completed_sync_ms
                    .map(|at| format!("Saved local completion {}", crate::app::relative_time(at)))
            } else {
                None
            }
        });
        return LocalRunPresentation {
            summary,
            summary_is_error: false,
            age,
            retained_error,
        };
    }
    // Saved completion history is independent of a current Provider observation.
    // Unknown is never presented as never-synced or as remote convergence.
    LocalRunPresentation {
        summary_is_error: retained_error.is_some(),
        summary: retained_error
            .clone()
            .unwrap_or_else(|| "Run report unavailable".into()),
        age: item
            .last_completed_sync_ms
            .map(|at| format!("Saved local completion {}", crate::app::relative_time(at))),
        retained_error: None,
    }
}

fn local_report_age(age: std::time::Duration) -> String {
    let seconds = age.as_secs();
    if seconds < 60 {
        "Reported just now".into()
    } else if seconds < 3600 {
        format!("Reported {} min ago", seconds / 60)
    } else if seconds < 86400 {
        format!("Reported {} hr ago", seconds / 3600)
    } else {
        let days = seconds / 86400;
        format!(
            "Reported {days} day{} ago",
            if days == 1 { "" } else { "s" }
        )
    }
}

fn peer_report_summary(state: &State, item: &Attachment) -> (String, Vec<String>) {
    use centeral::service::PeerManagedRunStatus as Status;
    let Some(peer) = state.peer_view(item) else {
        return ("Not checked".into(), vec![]);
    };
    if state.peer_pending().is_some_and(|ticket| matches!(&ticket.action,
        Action::Peer(PeerAction::Check { binding, generation, .. }) if binding.as_ref() == &peer.binding && *generation == peer.generation)) {
        return ("Checking device…".into(), vec![]);
    }
    match &peer.outcome {
        PeerOutcome::NotChecked => ("Not checked".into(), vec![]),
        PeerOutcome::Cancelled => ("Check cancelled".into(), vec![]),
        PeerOutcome::Unsupported => ("This device does not support run reports".into(), vec![]),
        PeerOutcome::Unavailable => (
            "Run report unavailable. Check again when the device and folder are available.".into(),
            vec![],
        ),
        PeerOutcome::Report(report) => {
            let (summary, age) = match &report.status {
                Status::Unavailable => ("Device reported no available run report".into(), None),
                Status::ReportedRunning {
                    age_at_peer_snapshot,
                    query_elapsed,
                } => (
                    "Reported running".into(),
                    Some((*age_at_peer_snapshot, *query_elapsed)),
                ),
                Status::ReportedCompleted {
                    age_at_peer_snapshot,
                    query_elapsed,
                    uploaded,
                    downloaded,
                    deleted_local,
                    deleted_remote,
                    conflicts,
                    preserved_local,
                } => {
                    let counts = [
                        (*uploaded, "upload", "uploads"),
                        (*downloaded, "download", "downloads"),
                        (*deleted_local, "local deletion", "local deletions"),
                        (*deleted_remote, "shared deletion", "shared deletions"),
                        (*conflicts, "conflict", "conflicts"),
                        (*preserved_local, "copy preserved", "copies preserved"),
                    ]
                    .into_iter()
                    .filter(|(count, _, _)| *count > 0)
                    .map(|(count, singular, plural)| {
                        format!("{count} {}", if count == 1 { singular } else { plural })
                    })
                    .collect::<Vec<_>>();
                    (
                        if counts.is_empty() {
                            "Reported completed · no changes reported".into()
                        } else {
                            format!("Reported completed · {}", counts.join(" · "))
                        },
                        Some((*age_at_peer_snapshot, *query_elapsed)),
                    )
                }
            };
            let mut details = vec![format!(
                "Last checked {} ago",
                peer_elapsed(report.received.elapsed())
            )];
            if let Some((snapshot_age, query_elapsed)) = age {
                details.push(format!(
                    "Run was {} old when reported",
                    peer_elapsed(snapshot_age)
                ));
                if peer.show_identities {
                    details.push(format!("Query to reply: {}", peer_elapsed(query_elapsed)));
                }
            }
            (summary, details)
        }
    }
}
fn peer_elapsed(value: std::time::Duration) -> String {
    let seconds = value.as_secs();
    if seconds < 1 {
        "less than 1 sec".into()
    } else if seconds < 60 {
        format!("{seconds} sec")
    } else if seconds < 3600 {
        format!("{} min", seconds / 60)
    } else if seconds < 86400 {
        format!("{} hr", seconds / 3600)
    } else {
        format!("{} days", seconds / 86400)
    }
}
pub(crate) fn completed_view_presentation(
    state: &State,
    item: &Attachment,
) -> super::files::completed_views::Presentation {
    use super::files::completed_views;
    let Some(peer) = state.peer_view(item) else {
        return completed_views::unavailable();
    };
    if state.peer_pending().is_some() || state.pending().is_some() {
        return completed_views::unavailable();
    }
    let (PeerOutcome::Report(report), Some(pair)) = (&peer.outcome, &peer.completed_pair) else {
        return completed_views::unavailable();
    };
    let now = std::time::Instant::now();
    let age = now
        .checked_duration_since(pair.captured_at)
        .and_then(|elapsed| pair.local.age.checked_add(elapsed));
    let (peer_age, query_elapsed) = match &report.status {
        centeral::service::PeerManagedRunStatus::ReportedCompleted {
            age_at_peer_snapshot,
            query_elapsed,
            ..
        } => (Some(*age_at_peer_snapshot), Some(*query_elapsed)),
        _ => (None, None),
    };
    completed_views::presentation(
        completed_views::Observations {
            local: Some(&pair.local.view),
            local_age: age,
            peer: report.completed_view.as_ref(),
            peer_age_at_snapshot: peer_age,
            query_elapsed,
            received: Some(report.received),
        },
        now,
    )
}

fn peer_overview_note(label: impl Into<String>) -> Element<'static, Message> {
    text(label.into())
        .size(12)
        .width(Length::Fill)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(super::super::muted_text_style)
        .into()
}

fn peer_choice_identity(candidate: &PeerCandidate, show_identities: bool) -> String {
    if candidate.needs_identity && show_identities {
        format!(
            "{} · device {}",
            candidate.label, candidate.target.device_id
        )
    } else {
        candidate.label.clone()
    }
}

fn peer_reports<'a>(
    ui: &'a UiState,
    context: &'a Context,
    state: &'a State,
    item: &'a Attachment,
    owner: &'a Accessibility,
) -> Element<'a, Message> {
    const WIDE_CHOICES_MIN: f32 = 668.0;
    let control = move |suffix: String, label: &str, action: PeerAction| {
        let enabled = state.peer_action_current(&action);
        semantic_adapter::control(
            ui,
            state,
            owner,
            control_id(context, &suffix),
            label,
            enabled.then(|| Message::Run(context.clone(), Action::Peer(action))),
        )
    };
    let peer = state.peer_view(item);
    let mut body = column![control(
        row_key("peer-reports", item),
        if peer.is_some() {
            "Hide device reports"
        } else {
            "Device reports"
        },
        PeerAction::Toggle(Box::new(item.clone()))
    )]
    .width(Length::Fill)
    .spacing(8);
    let Some(peer) = peer else {
        return body.into();
    };
    body = body.push(line("A device report describes its own last local run. It does not confirm that every device has the same files."));
    let refreshing = state.peer_pending().is_some_and(|ticket| matches!(&ticket.action,
        Action::Peer(PeerAction::Inventory { binding, generation }) if binding.as_ref() == &peer.binding && *generation == peer.generation));
    body = body.push(control(
        row_key("peer-refresh", item),
        if refreshing {
            "Reading devices…"
        } else {
            "Refresh devices"
        },
        PeerAction::Inventory {
            binding: Box::new(peer.binding.clone()),
            generation: peer.generation,
        },
    ));
    if let Some(error) = &peer.inventory_error {
        body = body.push(line(error.clone()));
    }
    if peer.inventory_current && peer.candidates.is_empty() {
        body = body.push(line("No connected devices are available to check."));
    }
    if !peer.candidates.is_empty() {
        body = body.push(line("Choose a device"));
        body = body.push(control(
            row_key("peer-identities", item),
            if peer.show_identities {
                "Hide device identities"
            } else {
                "Device identity details"
            },
            PeerAction::Details {
                binding: Box::new(peer.binding.clone()),
                generation: peer.generation,
            },
        ));
    }
    if !peer.candidates.is_empty() {
        let choices = iced::widget::responsive(move |size| {
            let wide = size.width >= WIDE_CHOICES_MIN;
            let columns = if wide && !peer.show_identities { 2 } else { 1 };
            let mut choices = column![].width(Length::Fill).spacing(8);
            let mut unpaired = None;
            for candidate in &peer.candidates {
                let selected = peer.selected.as_ref() == Some(&candidate.target);
                let identity = peer_choice_identity(candidate, peer.show_identities);
                let label = if selected {
                    format!("Selected: {identity}")
                } else {
                    identity
                };
                let mut cell = column![control(
                    row_key(
                        &format!(
                            "peer-select:{}:{}",
                            candidate.target.device_id, candidate.target.generation
                        ),
                        item,
                    ),
                    &label,
                    PeerAction::Select {
                        binding: Box::new(peer.binding.clone()),
                        generation: peer.generation,
                        target: candidate.target.clone(),
                    },
                )]
                .width(Length::Fill)
                .spacing(8);
                if peer.inventory_current
                    && let Some(sample) = peer
                        .overview
                        .iter()
                        .find(|sample| sample.target == candidate.target)
                {
                    let run = match sample.run {
                        PeerObservedRun::Running => "Running when checked",
                        PeerObservedRun::Completed { .. } => "Last run completed",
                    };
                    let age = format!(
                        "Last successful check {} ago",
                        peer_elapsed(sample.received.elapsed())
                    );
                    cell = cell.push(peer_overview_note(format!("{run} · {age}")));
                    if wide
                        && let PeerObservedRun::Completed {
                            conflicts,
                            preserved_local,
                        } = sample.run
                        && (conflicts > 0 || preserved_local > 0)
                    {
                        let counts = [
                            (conflicts, "conflict", "conflicts"),
                            (preserved_local, "copy preserved", "copies preserved"),
                        ]
                        .into_iter()
                        .filter(|(count, _, _)| *count > 0)
                        .map(|(count, singular, plural)| {
                            format!("{count} {}", if count == 1 { singular } else { plural })
                        })
                        .collect::<Vec<_>>()
                        .join(" · ");
                        cell = cell.push(line(counts));
                    }
                } else if wide && peer.inventory_current {
                    cell = cell.push(peer_overview_note("No saved run report"));
                }
                if peer.show_identities {
                    cell = cell.push(line(format!(
                        "Public account: {}",
                        candidate.target.account_public_key
                    )));
                    if !candidate.needs_identity {
                        cell = cell.push(line(format!(
                            "Public device: {}",
                            candidate.target.device_id
                        )));
                    }
                } else if candidate.needs_identity {
                    cell = cell.push(line(
                        "Open device identity details to choose this exact device.",
                    ));
                }
                // Keep consecutive pairs in the same widget tree across resize
                // and disclosure. A single choice can use the full row.
                if candidate.needs_identity {
                    if let Some(first) = unpaired.take() {
                        choices = choices.push(first);
                    }
                    choices = choices.push(cell);
                } else if let Some(first) = unpaired.take() {
                    choices = choices.push(
                        iced::widget::Grid::new()
                            .columns(columns)
                            .spacing(8)
                            .height(Length::Shrink)
                            .push(first)
                            .push(cell),
                    );
                } else {
                    unpaired = Some(cell);
                }
            }
            if let Some(last) = unpaired {
                choices = choices.push(last);
            }
            choices.into()
        })
        .height(Length::Shrink);
        body = body.push(choices);
    }
    let (summary, ages) = peer_report_summary(state, item);
    let selected_identity = peer.selected.as_ref().and_then(|target| {
        let mut matches = peer
            .candidates
            .iter()
            .filter(|candidate| &candidate.target == target);
        let candidate = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        if candidate.needs_identity && !peer.show_identities {
            return Some("Selected device".into());
        }
        let mut identity = peer_choice_identity(candidate, peer.show_identities);
        if candidate.needs_identity
            && peer.candidates.iter().any(|other| {
                other.label == candidate.label
                    && other.target.device_id == candidate.target.device_id
                    && other.target.account_public_key != candidate.target.account_public_key
            })
        {
            identity.push_str(&format!(
                " · account {}",
                candidate.target.account_public_key
            ));
        }
        Some(identity)
    });
    if let Some(identity) = selected_identity {
        let attributed = format!("{identity}: {summary}");
        body = body.push(
            iced::widget::responsive(move |size| {
                line(if size.width >= WIDE_CHOICES_MIN {
                    attributed.clone()
                } else {
                    summary.clone()
                })
            })
            .height(Length::Shrink),
        );
    } else {
        body = body.push(line(summary));
    }
    for age in ages {
        body = body.push(
            text(age)
                .size(12)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(super::super::muted_text_style),
        );
    }
    if state.peer_view(item).is_some() {
        body = body.push(super::files::completed_views::view(
            completed_view_presentation(state, item),
            12,
        ));
    }
    if let Some(action) = state.peer_check(item) {
        body = body.push(control(row_key("peer-check", item), "Check device", action));
    } else {
        body = body.push(line("Select a device to check its report."));
    }
    body.into()
}

fn attachment_card<'a>(
    ui: &'a UiState,
    context: &'a Context,
    state: &'a State,
    item: &'a Attachment,
    owner: &'a Accessibility,
    apps: &[AppRecord],
) -> Element<'a, Message> {
    let control = |id: String, label: &str, message: Option<Message>| {
        semantic_adapter::control(ui, state, owner, id, label, message)
    };
    let service_status = state
        .requests()
        .iter()
        .find(|request| request.attachment_id.as_deref() == Some(item.id.as_str()))
        .map(|request| request.status);
    let status = if service_status == Some(ManagedSyncStatus::Pausing) {
        "Pausing; waiting for work to finish"
    } else if service_status == Some(ManagedSyncStatus::Stopping) {
        "Stopping; waiting for work to finish"
    } else if item.stopped {
        "Stopped"
    } else if item.needs_review || service_status == Some(ManagedSyncStatus::NeedsReview) {
        "Needs review; automatic sync paused"
    } else if !item.enabled {
        "Paused"
    } else {
        "Enabled"
    };
    let needs_review = item.needs_review || service_status == Some(ManagedSyncStatus::NeedsReview);
    let secondary = |value: String| -> Element<'static, Message> {
        text(value)
            .size(12)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(super::super::muted_text_style)
            .into()
    };
    let identity = column![
        text(attachment_name(state, item).to_owned())
            .size(18)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph),
        secondary(item.local_root.display().to_string()),
        secondary(format!(
            "Application: {}",
            integration_identity(apps, &item.application_id)
        )),
    ]
    .width(Length::Fill)
    .spacing(4);
    let mut health = column![
        text(format!("{} · {status}", mode_label(item.mode)))
            .size(14)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(move |theme| if needs_review {
                super::super::error_status_text_style(theme)
            } else {
                text::Style { color: None }
            })
    ]
    .width(Length::Fill)
    .spacing(4);
    let local = local_run_presentation(state, item, needs_review);
    let summary_is_error = local.summary_is_error;
    health = health
        .push(secondary("This device · Last reported run".into()))
        .push(
            text(local.summary)
                .size(14)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(move |theme| {
                    if summary_is_error {
                        super::super::error_status_text_style(theme)
                    } else {
                        text::Style { color: None }
                    }
                }),
        );
    if let Some(age) = local.age {
        health = health.push(secondary(age));
    }
    if let Some(error) = local.retained_error {
        health = health.push(
            text(error)
                .size(14)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph)
                .style(super::super::error_status_text_style),
        );
    }
    // Fixed group and action slots keep status/disclosure changes from moving widget identity.
    let recovery: Element<'_, Message> = if item.needs_review {
        let action = Action::Recover(item.clone());
        control(
            control_id(context, &row_key("recover", item)),
            "Review interrupted work",
            action_current(state, &action).then(|| Message::AskAction(context.clone(), action)),
        )
    } else {
        Space::new().height(0).into()
    };
    let guidance: Element<'_, Message> = if needs_review {
        line(
            "Review this folder before continuing. Refresh checks its status without restarting sync.",
        )
    } else {
        Space::new().height(0).into()
    };
    let setup: Element<'_, Message> = if item.set.is_none() && !item.stopped {
        let action = Action::FinishSetup(item.clone());
        column![
            line("Finish setting up this folder to start syncing."),
            control(
                control_id(context, &row_key("finish", item)),
                "Finish saved setup",
                action_current(state, &action).then(|| Message::Run(context.clone(), action))
            )
        ]
        .spacing(4)
        .width(Length::Fill)
        .into()
    } else {
        Space::new().height(0).into()
    };
    let copies = preserved_copies(item);
    let expanded = copies_expanded(ui, context, item);
    let copies_review: Element<'_, Message> = if copies.is_empty() {
        Space::new().height(0).into()
    } else {
        control(
            control_id(context, &row_key("copies", item)),
            &format!(
                "{} copies ({})",
                if expanded { "Hide" } else { "Review" },
                copies.len()
            ),
            copies_current(state, context, item)
                .then(|| Message::ToggleCopies(context.clone(), item.clone())),
        )
    };
    let copies_detail: Element<'_, Message> = if expanded {
        let mut paths = column![line("Recorded local copies kept during conflict handling. Showing this list does not change files or mark a conflict resolved.")].width(Length::Fill).spacing(8);
        for path in copies {
            paths = paths.push(line(path));
        }
        paths.into()
    } else {
        Space::new().height(0).into()
    };
    let disclosure: Element<'_, Message> = if copies.is_empty() {
        Space::new().height(0).into()
    } else {
        let mut disclosure = iced::widget::Column::from_vec(vec![copies_review])
            .width(Length::Fill)
            .spacing(8);
        if expanded {
            disclosure = disclosure.push(copies_detail);
        }
        disclosure.into()
    };
    let sync = Action::Sync(item.clone());
    let toggle = if item.enabled {
        Action::Pause(item.clone())
    } else {
        Action::Resume(item.clone())
    };
    let stop = Action::Stop(item.clone());
    let operations = row![
        control(
            control_id(context, &row_key("sync", item)),
            "Sync now",
            action_current(state, &sync).then(|| Message::Run(context.clone(), sync)),
        ),
        control(
            control_id(context, &row_key("attachment", item)),
            if item.enabled { "Pause" } else { "Resume" },
            action_current(state, &toggle).then(|| {
                if item.enabled {
                    Message::AskAction(context.clone(), toggle)
                } else {
                    Message::Run(context.clone(), toggle)
                }
            }),
        ),
        control(
            control_id(context, &row_key("stop", item)),
            "Stop managing",
            action_current(state, &stop).then(|| Message::AskAction(context.clone(), stop)),
        ),
    ]
    .spacing(8)
    .wrap();
    let actions =
        iced::widget::Column::from_vec(vec![guidance, recovery, setup, operations.into()])
            .width(Length::Fill)
            .spacing(if needs_review || (item.set.is_none() && !item.stopped) {
                4
            } else {
                0
            });
    // Sharing retains its own exact snapshot/error/disclosure and is secondary to current work.
    let sharing = column![
        iced::widget::rule::horizontal(1),
        folder_access::view(ui, state, context, item, owner)
    ]
    .width(Length::Fill)
    .spacing(8);
    card(
        column![
            identity,
            health,
            actions,
            disclosure,
            peer_reports(ui, context, state, item, owner),
            sharing
        ]
        .width(Length::Fill)
        .spacing(12),
    )
}

fn view_form<'a>(
    ui: &UiState,
    form: &'a Form,
    state: &State,
    owner: &Accessibility,
    apps: &[AppRecord],
) -> Element<'a, Message> {
    let control = |id: String, label: &str, message: Option<Message>| {
        semantic_adapter::control(ui, state, owner, id, label, message)
    };
    let generation = form.generation();
    let context = form.context();
    // One preview decision controls both the fixed context and exact body name.
    let approval_context = if let Form::Approval { token, mode, .. } = form {
        Some(
            if request_snapshot_current(state, context, &token.request) {
                let name = token.request.intent.descriptor.name();
                let normalized = name.split_whitespace().collect::<Vec<_>>().join(" ");
                let mut characters = normalized.chars();
                let mut preview: String = characters.by_ref().take(20).collect();
                let shortened = characters.next().is_some();
                if shortened {
                    preview.push('…');
                }
                let show_full_name = shortened || normalized != name;
                (
                    format!("Folder: {preview} · {}", mode_label(*mode)),
                    show_full_name,
                )
            } else {
                ("Request changed. Cancel and review again.".to_owned(), true)
            },
        )
    } else {
        None
    };
    let (title, body, confirm_label, confirm) = match form {
        Form::Approval {
            token,
            root,
            mode,
            relinquished,
            choosing,
            error,
        } => {
            let valid = request_current(state, &token.context, &token.request) && !*choosing;
            // Keep the same body slot while avoiding a duplicate exact short name.
            let name: Element<'_, Message> =
                if approval_context.as_ref().is_some_and(|(_, full)| *full) {
                    text(token.request.intent.descriptor.name().to_owned())
                        .size(16)
                        .font(iced::Font {
                            weight: iced::font::Weight::Medium,
                            ..iced::Font::with_name("Space Grotesk")
                        })
                        .width(Length::Fill)
                        .wrapping(text::Wrapping::WordOrGlyph)
                        .into()
                } else {
                    Space::new().height(0).into()
                };
            let mut body = column![
                name,
                line(format!(
                    "Requested by {}",
                    integration_name(apps, &token.request.app_id)
                )),
                row![
                    text("Local folder").size(18),
                    control(
                        control_id(context, &format!("choose:{generation}")),
                        if *choosing {
                            "Choosing folder…"
                        } else {
                            "Choose folder"
                        },
                        valid.then_some(Message::ChooseFolder(generation))
                    ),
                ]
                .width(Length::Fill)
                .align_y(iced::alignment::Vertical::Center)
                .spacing(12)
                .wrap(),
            ]
            .spacing(4);
            if let Some(error) = error {
                body = body.push(
                    container(crate::app::semantics_groups::text(
                        "managed-folder-picker-feedback",
                        iced_winit::accessibility::TextRole::Status,
                        error.clone(),
                        true,
                        line(error),
                    ))
                    .padding(8)
                    .width(Length::Fill)
                    .style(super::super::elevated_surface_style),
                );
            }
            // Keep current recovery feedback beside Choose even when the retained
            // previous path wraps across several lines. The full path stays below.
            body = body.push(line(
                root.as_ref()
                    .map(|r| r.selected_path().display().to_string())
                    .unwrap_or_else(|| "Choose a folder on this device".into()),
            ));
            let section_font = iced::Font {
                weight: iced::font::Weight::Medium,
                ..iced::Font::with_name("Space Grotesk")
            };
            let mut directions = column![crate::app::semantics_groups::text(
                "managed-folder-review-direction-heading",
                iced_winit::accessibility::TextRole::Heading,
                "Sync direction".to_owned(),
                false,
                text("Sync direction")
                    .size(16)
                    .font(section_font)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph),
            )]
            .spacing(4)
            .width(Length::Fill);
            for choice in [
                SyncMode::ReceiveOnly,
                SyncMode::SendReceive,
                SyncMode::SendOnly,
            ] {
                directions = directions.push(control(
                    control_id(context, &format!("direction:{generation}:{choice:?}")),
                    &format!(
                        "{}{}",
                        if choice == *mode { "Selected: " } else { "" },
                        mode_label(choice)
                    ),
                    valid.then_some(Message::Direction(generation, choice)),
                ));
            }
            directions = directions.push(line(mode_effect(*mode))).push(line("Direction does not grant remote group access. Current resource permissions are checked before approval and work."));
            body = body.push(directions);
            let requirements = column![
                crate::app::semantics_groups::text(
                    "managed-folder-review-requirements-heading",
                    iced_winit::accessibility::TextRole::Heading,
                    "Before you approve".to_owned(),
                    false,
                    text("Before you approve").size(16).font(section_font)
                        .width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph),
                ),
                line("Keep other sync apps and services stopped for this folder. Centeral checks known ownership, but cannot detect every sync process."),
                control(
                    control_id(context, &format!("relinquished:{generation}")),
                    if *relinquished {
                        "Confirmed: other sync has stopped"
                    } else {
                        "Confirm other sync has stopped"
                    },
                    valid.then_some(Message::Relinquished(generation, !*relinquished)),
                ),
            ].spacing(4).width(Length::Fill);
            body = body.push(requirements);
            if !request_snapshot_current(state, context, &token.request) {
                body = body.push(line("This request changed or is no longer available. Cancel and refresh before reviewing it again."));
            }
            body = body.push(technical_disclosure(ui, form, state, owner, &token.request));
            (
                "Review application folder",
                body,
                if root.is_some() && error.is_some() {
                    "Approve previous folder"
                } else {
                    "Approve folder"
                },
                (valid && root.is_some() && *relinquished).then_some(Message::Approve(generation)),
            )
        }
        Form::Confirm {
            action, deferred, ..
        } => {
            let current = if *deferred {
                deferred_current(state, action)
            } else {
                action_current(state, action)
            };
            let (title, copy) = match action {
                Action::Pause(_) => (
                    "Pause application folder",
                    "Current work finishes before the folder becomes paused.",
                ),
                Action::Recover(_) => (
                    "Review interrupted work",
                    "Recover the saved local journal without automatically syncing or replaying a remote mutation. Review the recorded result and folder before continuing.",
                ),
                Action::Decline(_) => (
                    "Decline application request",
                    "This request will not create a managed folder. Local files, remote resources and sharing grants are unchanged.",
                ),
                Action::Stop(_) => (
                    "Stop managing folder",
                    "Current work finishes first. Local files, remote resources and sharing grants are kept. This does not revoke remote access.",
                ),
                _ => (
                    "Cancel saved approval",
                    "Resolve the saved approval identity as canceled. Files, remote resources and sharing grants are kept; an unknown outcome remains visible.",
                ),
            };
            let mut body = column![line(copy)].spacing(8);
            match action {
                Action::Pause(a) | Action::Stop(a) | Action::Recover(a) => {
                    body = body.push(line(format!(
                        "{}\n{}\nApplication: {}\nAccount: {}",
                        attachment_name(state, a),
                        a.local_root.display(),
                        integration_identity(apps, &a.application_id),
                        a.account_id
                    )))
                }
                Action::Decline(r) => {
                    body = body
                        .push(line(r.intent.descriptor.name().to_owned()))
                        .push(line(format!(
                            "Requested by {}",
                            integration_name(apps, &r.app_id)
                        )));
                }
                Action::CancelApproval(p) => {
                    body = body
                        .push(line(p.review.request.intent.descriptor.name().to_owned()))
                        .push(line(format!(
                            "Requested by {}",
                            integration_name(apps, &p.review.request.app_id)
                        )))
                        .push(line(p.review.root.selected_path().display().to_string()))
                }
                _ => {}
            }
            if !current {
                body = body.push(line(
                    "The folder state changed. Cancel and review its current state.",
                ));
            }
            match action {
                Action::Decline(request) => {
                    body = body.push(technical_disclosure(ui, form, state, owner, request))
                }
                Action::CancelApproval(pending) => {
                    body = body.push(technical_disclosure(
                        ui,
                        form,
                        state,
                        owner,
                        &pending.review.request,
                    ))
                }
                _ => {}
            }
            (
                title,
                body,
                "Confirm",
                current.then_some(Message::ConfirmAction(generation)),
            )
        }
    };
    let approval = matches!(form, Form::Approval { .. });
    let mut heading = column![crate::app::semantics_groups::text(
        "managed-folder-review-heading",
        iced_winit::accessibility::TextRole::Heading,
        title.to_owned(),
        false,
        text(title)
            .size(if approval { 18 } else { 22 })
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph),
    )]
    .spacing(2);
    if let Some((summary, _)) = approval_context {
        heading = heading.push(crate::app::semantics_groups::text(
            "managed-folder-review-context",
            iced_winit::accessibility::TextRole::Label,
            summary.clone(),
            false,
            text(summary)
                .size(14)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
        ));
    }
    container(
        column![
            heading,
            scrollable(body.width(Length::Fill))
                .id("managed-folder-review-body")
                .spacing(4)
                .height(Length::Fill),
            row![
                control(
                    control_id(context, &format!("cancel:{generation}")),
                    "Cancel",
                    Some(Message::Cancel(generation))
                ),
                control(
                    control_id(context, &format!("confirm:{generation}")),
                    confirm_label,
                    confirm
                )
            ]
            .spacing(8)
        ]
        .spacing(8)
        .width(Length::Fill)
        .height(Length::Fill),
    )
    .id(iced::widget::Id::from(control_id(
        context,
        &format!("review:{generation}"),
    )))
    .height(Length::Fill)
    .width(Length::Fill)
    .max_width(760)
    .into()
}

#[cfg(test)]
pub(crate) fn semantic_fixture_target(
    ui: &UiState,
    state: &State,
    message: &Message,
) -> Option<SemanticTarget> {
    semantic_adapter::target(ui, state, message)
}
