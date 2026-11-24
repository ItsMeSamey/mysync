//! Typed native actions for the managed-folder presentation.
//! Queue identities contain no filesystem roots, drafts, approval payloads or Provider tokens.
use super::*;
use crate::app::semantics::{self, Accessibility, Metadata, Target};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RequestKey {
    app: String,
    namespace: String,
    sequence: u64,
    revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowKey {
    id: String,
    revision: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowAction {
    Sync,
    Pause,
    Resume,
    Stop,
    Recover,
    Finish,
    Acknowledge,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum PeerOperation {
    Toggle,
    Inventory,
    Details,
    Select(centeral::service::PeerManagedRunTarget),
    Check(centeral::service::PeerManagedRunTarget),
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Operation {
    Peer(RowKey, PeerOperation),
    AllApplications,
    Refresh,
    Review(RequestKey),
    Copies(RowKey),
    Access(RowKey),
    ReviewAccess(RowKey, String, bool),
    TechnicalDetails(u64),
    Decline(RequestKey),
    ResolveApproval(RequestKey),
    CancelApproval(RequestKey),
    Row(RowAction, RowKey),
    Deferred(RowAction, RowKey),
    Choose(u64),
    Direction(u64, SyncMode),
    Relinquished(u64, bool),
    Approve(u64),
    Confirm(u64),
    Cancel(u64),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticTarget {
    account: Option<(String, u64)>,
    revision: u64,
    operation: Operation,
}

// This comparison cache stays inside UiState. It is never placed in a native
// request. Exact roots/records are compared here so same-ID replacement and ABA
// changes revoke an earlier action without copying private content into it.
#[derive(PartialEq, Eq)]
pub(super) struct AdmissionState {
    context: Option<Context>,
    loaded: bool,
    rows: Vec<Attachment>,
    requests: Vec<ManagedSyncRequestRecord>,
    approvals: Vec<PendingApproval>,
    pending: Option<(u64, Context, Action)>,
    peer_pending: Option<(u64, Context, Action)>,
    peer_revision: u64,
    deferred: Option<Action>,
    held: Vec<(String, bool)>,
    error: Option<String>,
    cleanup: Option<String>,
    filter: Option<String>,
    expanded_copies: Vec<(Context, Attachment)>,
    expanded_access: Vec<(Context, Attachment)>,
    folder_access: Option<folder_access::Snapshot>,
    technical_details: Option<(Context, u64)>,
    form: Option<Form>,
    picker: Option<PickerToken>,
}
impl std::fmt::Debug for AdmissionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagedFolderAdmission")
    }
}
fn admission(ui: &UiState, state: &State) -> AdmissionState {
    let mut apps = state
        .requests()
        .iter()
        .map(|r| r.app_id.clone())
        .chain(state.attachments().iter().map(|r| r.application_id.clone()))
        .chain(
            state
                .pending_approvals()
                .iter()
                .map(|p| p.review.request.app_id.clone()),
        )
        .collect::<Vec<_>>();
    apps.sort();
    apps.dedup();
    AdmissionState {
        context: state.context().cloned(),
        loaded: state.loaded(),
        rows: state.attachments().to_vec(),
        requests: state.requests().to_vec(),
        approvals: state.pending_approvals().to_vec(),
        pending: state
            .pending()
            .map(|p| (p.serial, p.context.clone(), p.action.clone())),
        peer_pending: state
            .peer_pending()
            .map(|p| (p.serial, p.context.clone(), p.action.clone())),
        peer_revision: state.peer_revision(),
        deferred: state.deferred().cloned(),
        held: apps
            .into_iter()
            .map(|app| {
                let held = state.application_held(&app);
                (app, held)
            })
            .collect(),
        error: state.error().map(str::to_owned),
        cleanup: state.shutdown_error().map(str::to_owned),
        filter: ui.application_filter.clone(),
        expanded_copies: ui.expanded_copies.clone(),
        expanded_access: ui.expanded_access.clone(),
        folder_access: ui.folder_access.clone(),
        technical_details: ui.technical_details.clone(),
        form: ui.form.clone(),
        picker: ui.picker.clone(),
    }
}
pub(super) fn synchronize(ui: &mut UiState, state: &State) {
    let next = admission(ui, state);
    if ui.semantic_cache.as_ref() != Some(&next) {
        let Some(revision) = ui.semantic_revision.checked_add(1) else {
            ui.semantic_cache = None;
            return;
        };
        ui.semantic_revision = revision;
        ui.semantic_cache = Some(next);
    }
}
pub(super) fn invalidate(ui: &mut UiState) {
    ui.semantic_revision = ui.semantic_revision.saturating_add(1);
    ui.semantic_cache = None;
}
pub fn semantic_revision(ui: &UiState) -> u64 {
    ui.semantic_revision
}
fn account(state: &State) -> Option<(String, u64)> {
    state
        .context()
        .map(|c| (c.account_id.clone(), c.generation))
}
fn bounded(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512
}
fn request_identity(request: &ManagedSyncRequestRecord) -> Option<RequestKey> {
    (bounded(&request.app_id) && bounded(&request.operation_id.namespace)).then(|| RequestKey {
        app: request.app_id.clone(),
        namespace: request.operation_id.namespace.clone(),
        sequence: request.operation_id.sequence,
        revision: request.revision,
    })
}
fn row_identity(row: &Attachment) -> Option<RowKey> {
    bounded(&row.id).then(|| RowKey {
        id: row.id.clone(),
        revision: row.revision,
    })
}
fn unique<'a, T: 'a>(mut rows: impl Iterator<Item = &'a T>) -> Option<&'a T> {
    let value = rows.next()?;
    rows.next().is_none().then_some(value)
}
fn same_request_identity(record: &ManagedSyncRequestRecord, key: &RequestKey) -> bool {
    record.app_id == key.app
        && record.operation_id.namespace == key.namespace
        && record.operation_id.sequence == key.sequence
}
fn request<'a>(state: &'a State, key: &RequestKey) -> Option<&'a ManagedSyncRequestRecord> {
    unique(
        state
            .requests()
            .iter()
            .filter(|r| same_request_identity(r, key)),
    )
    .filter(|r| r.revision == key.revision)
}
fn approval<'a>(state: &'a State, key: &RequestKey) -> Option<&'a PendingApproval> {
    unique(
        state
            .pending_approvals()
            .iter()
            .filter(|p| same_request_identity(&p.review.request, key)),
    )
    .filter(|p| p.review.request.revision == key.revision)
}
fn row<'a>(state: &'a State, key: &RowKey) -> Option<&'a Attachment> {
    unique(state.attachments().iter().filter(|r| r.id == key.id))
        .filter(|r| r.revision == key.revision)
}
fn request_binding_current(state: &State, record: &ManagedSyncRequestRecord) -> bool {
    request_identity(record).and_then(|key| request(state, &key)) == Some(record)
}
fn action_binding_current(state: &State, action: &Action) -> bool {
    match action {
        Action::Refresh => true,
        Action::Peer(action) => state.peer_action_current(action),
        Action::Sync(r)
        | Action::Pause(r)
        | Action::Resume(r)
        | Action::Stop(r)
        | Action::Recover(r)
        | Action::FinishSetup(r)
        | Action::AcknowledgeDrain(r) => {
            row_identity(r).and_then(|key| row(state, &key)) == Some(r)
        }
        Action::Decline(r) => request_binding_current(state, r),
        Action::ResolveApproval(p) | Action::CancelApproval(p) => {
            request_identity(&p.review.request).and_then(|key| approval(state, &key)) == Some(p)
        }
        Action::Approve(_) | Action::StopApplication(_) => false,
    }
}
fn action_scope(ui: &UiState, action: &Action) -> bool {
    match action {
        Action::Refresh | Action::AcknowledgeDrain(_) => true,
        Action::Peer(action) => in_scope(ui, &action.attachment().application_id),
        Action::Sync(r)
        | Action::Pause(r)
        | Action::Resume(r)
        | Action::Stop(r)
        | Action::Recover(r)
        | Action::FinishSetup(r) => in_scope(ui, &r.application_id),
        Action::Decline(r) => in_scope(ui, &r.app_id),
        Action::ResolveApproval(p) | Action::CancelApproval(p) => {
            in_scope(ui, &p.review.request.app_id)
        }
        Action::Approve(_) | Action::StopApplication(_) => false,
    }
}
fn operation_for_action(action: &Action, deferred: bool) -> Option<Operation> {
    let pair = match action {
        Action::Peer(action) if !deferred => {
            let key = row_identity(action.attachment())?;
            let operation = match action {
                PeerAction::Toggle(_) => PeerOperation::Toggle,
                PeerAction::Inventory { .. } => PeerOperation::Inventory,
                PeerAction::Details { .. } => PeerOperation::Details,
                PeerAction::Select { target, .. } => PeerOperation::Select(target.clone()),
                PeerAction::Check { target, .. } => PeerOperation::Check(target.clone()),
            };
            return Some(Operation::Peer(key, operation));
        }
        Action::Sync(r) => (RowAction::Sync, r),
        Action::Pause(r) => (RowAction::Pause, r),
        Action::Resume(r) => (RowAction::Resume, r),
        Action::Stop(r) => (RowAction::Stop, r),
        Action::Recover(r) => (RowAction::Recover, r),
        Action::FinishSetup(r) => (RowAction::Finish, r),
        Action::AcknowledgeDrain(r) => (RowAction::Acknowledge, r),
        Action::Refresh if !deferred => return Some(Operation::Refresh),
        Action::Decline(r) if !deferred => return Some(Operation::Decline(request_identity(r)?)),
        Action::ResolveApproval(p) if !deferred => {
            return Some(Operation::ResolveApproval(request_identity(
                &p.review.request,
            )?));
        }
        Action::CancelApproval(p) if !deferred => {
            return Some(Operation::CancelApproval(request_identity(
                &p.review.request,
            )?));
        }
        _ => return None,
    };
    let key = row_identity(pair.1)?;
    Some(if deferred {
        Operation::Deferred(pair.0, key)
    } else {
        Operation::Row(pair.0, key)
    })
}
fn row_action(kind: RowAction, row: Attachment) -> Action {
    match kind {
        RowAction::Sync => Action::Sync(row),
        RowAction::Pause => Action::Pause(row),
        RowAction::Resume => Action::Resume(row),
        RowAction::Stop => Action::Stop(row),
        RowAction::Recover => Action::Recover(row),
        RowAction::Finish => Action::FinishSetup(row),
        RowAction::Acknowledge => Action::AcknowledgeDrain(row),
    }
}
fn approval_form<'a>(ui: &'a UiState, state: &State, generation: u64) -> Option<&'a Form> {
    let form @ Form::Approval {
        token,
        choosing: false,
        ..
    } = ui.form.as_ref()?
    else {
        return None;
    };
    (token.generation == generation
        && request_binding_current(state, &token.request)
        && request_current(state, &token.context, &token.request))
    .then_some(form)
}
pub(super) fn target(ui: &UiState, state: &State, message: &Message) -> Option<SemanticTarget> {
    if ui.semantic_cache.is_none() || account(state).as_ref().is_some_and(|(id, _)| !bounded(id)) {
        return None;
    }
    let idle = ui.form.is_none() && ui.picker.is_none();
    let operation = match message {
        Message::AllApplications(expected)
            if idle && ui.application_filter.is_some() && state.context() == expected.as_ref() =>
        {
            Operation::AllApplications
        }
        Message::ToggleTechnicalDetails(context, generation)
            if technical_form(ui, state, context, *generation).is_some() =>
        {
            Operation::TechnicalDetails(*generation)
        }
        Message::ToggleAccess(context, item)
            if idle
                && in_scope(ui, &item.application_id)
                && row_identity(item).and_then(|key| row(state, &key)) == Some(item)
                && folder_access::row_current(state, context, item) =>
        {
            Operation::Access(row_identity(item)?)
        }
        Message::ReviewAccess(intent)
            if idle
                && bounded(&intent.group_id)
                && folder_access::expanded(ui, &intent.context, &intent.expected_attachment)
                && access_intent_current(ui, state, intent) =>
        {
            Operation::ReviewAccess(
                row_identity(&intent.expected_attachment)?,
                intent.group_id.clone(),
                intent.revoke,
            )
        }
        Message::ToggleCopies(context, item)
            if idle
                && in_scope(ui, &item.application_id)
                && row_identity(item).and_then(|key| row(state, &key)) == Some(item)
                && copies_current(state, context, item) =>
        {
            Operation::Copies(row_identity(item)?)
        }
        Message::Review(context, record)
            if idle
                && in_scope(ui, &record.app_id)
                && request_binding_current(state, record)
                && request_current(state, context, record) =>
        {
            Operation::Review(request_identity(record)?)
        }
        Message::Run(context, action)
            if idle
                && state.context() == Some(context)
                && action_scope(ui, action)
                && action_binding_current(state, action)
                && action_current(state, action)
                && matches!(
                    action,
                    Action::Peer(_)
                        | Action::Refresh
                        | Action::Sync(_)
                        | Action::Resume(_)
                        | Action::FinishSetup(_)
                        | Action::AcknowledgeDrain(_)
                        | Action::ResolveApproval(_)
                ) =>
        {
            operation_for_action(action, false)?
        }
        Message::AskAction(context, action)
            if idle
                && state.context() == Some(context)
                && action_scope(ui, action)
                && action_binding_current(state, action)
                && action_current(state, action)
                && matches!(
                    action,
                    Action::Pause(_)
                        | Action::Stop(_)
                        | Action::Recover(_)
                        | Action::Decline(_)
                        | Action::CancelApproval(_)
                ) =>
        {
            operation_for_action(action, false)?
        }
        Message::AskDeferred(context, action)
            if idle
                && state.context() == Some(context)
                && action_binding_current(state, action)
                && deferred_current(state, action) =>
        {
            operation_for_action(action, true)?
        }
        Message::ChooseFolder(generation)
            if ui.picker.is_none() && approval_form(ui, state, *generation).is_some() =>
        {
            Operation::Choose(*generation)
        }
        Message::Direction(generation, mode) if approval_form(ui, state, *generation).is_some() => {
            Operation::Direction(*generation, *mode)
        }
        Message::Relinquished(generation, next) if matches!(approval_form(ui, state, *generation), Some(Form::Approval { relinquished, .. }) if relinquished != next) => {
            Operation::Relinquished(*generation, *next)
        }
        Message::Approve(generation)
            if matches!(
                approval_form(ui, state, *generation),
                Some(Form::Approval {
                    root: Some(_),
                    relinquished: true,
                    ..
                })
            ) =>
        {
            Operation::Approve(*generation)
        }
        Message::ConfirmAction(generation) if matches!(ui.form.as_ref(), Some(Form::Confirm { generation: current, context, action, deferred }) if current == generation && state.context() == Some(context) && action_binding_current(state, action) && if *deferred { deferred_current(state, action) } else { action_current(state, action) }) => {
            Operation::Confirm(*generation)
        }
        Message::Cancel(generation)
            if ui.form.as_ref().is_some_and(|f| {
                f.generation() == *generation && state.context() == Some(f.context())
            }) =>
        {
            Operation::Cancel(*generation)
        }
        _ => return None,
    };
    Some(SemanticTarget {
        account: account(state),
        revision: ui.semantic_revision,
        operation,
    })
}
pub fn resolve(ui: &UiState, state: &State, target: SemanticTarget) -> Option<Message> {
    if target.account != account(state)
        || target.revision != ui.semantic_revision
        || ui.semantic_cache.as_ref() != Some(&admission(ui, state))
    {
        return None;
    }
    let context = || state.context().cloned();
    let message = match &target.operation {
        Operation::Peer(key, operation) => {
            let item = row(state, key)?;
            let action = match operation {
                PeerOperation::Toggle => PeerAction::Toggle(Box::new(item.clone())),
                PeerOperation::Inventory => {
                    let peer = state.peer_view(item)?;
                    PeerAction::Inventory {
                        binding: Box::new(peer.binding.clone()),
                        generation: peer.generation,
                    }
                }
                PeerOperation::Details => {
                    let peer = state.peer_view(item)?;
                    PeerAction::Details {
                        binding: Box::new(peer.binding.clone()),
                        generation: peer.generation,
                    }
                }
                PeerOperation::Select(target) => {
                    let peer = state.peer_view(item)?;
                    PeerAction::Select {
                        binding: Box::new(peer.binding.clone()),
                        generation: peer.generation,
                        target: target.clone(),
                    }
                }
                PeerOperation::Check(target) => {
                    let peer = state.peer_view(item)?;
                    PeerAction::Check {
                        binding: Box::new(peer.binding.clone()),
                        generation: peer.generation,
                        target: target.clone(),
                    }
                }
            };
            Message::Run(context()?, Action::Peer(action))
        }
        Operation::AllApplications => Message::AllApplications(context()),
        Operation::Refresh => Message::Run(context()?, Action::Refresh),
        Operation::Review(key) => Message::Review(context()?, request(state, key)?.clone()),
        Operation::Copies(key) => Message::ToggleCopies(context()?, row(state, key)?.clone()),
        Operation::Access(key) => Message::ToggleAccess(context()?, row(state, key)?.clone()),
        Operation::ReviewAccess(key, group_id, revoke) => {
            let item = row(state, key)?;
            Message::ReviewAccess(Box::new(FolderAccessIntent {
                context: context()?,
                expected_attachment: item.clone(),
                expected_request: folder_access::request(state, item)?.clone(),
                group_id: group_id.clone(),
                revoke: *revoke,
            }))
        }
        Operation::TechnicalDetails(generation) => {
            Message::ToggleTechnicalDetails(context()?, *generation)
        }
        Operation::Decline(key) => {
            Message::AskAction(context()?, Action::Decline(request(state, key)?.clone()))
        }
        Operation::ResolveApproval(key) => Message::Run(
            context()?,
            Action::ResolveApproval(approval(state, key)?.clone()),
        ),
        Operation::CancelApproval(key) => Message::AskAction(
            context()?,
            Action::CancelApproval(approval(state, key)?.clone()),
        ),
        Operation::Row(kind, key) => {
            let action = row_action(*kind, row(state, key)?.clone());
            if matches!(
                kind,
                RowAction::Pause | RowAction::Stop | RowAction::Recover
            ) {
                Message::AskAction(context()?, action)
            } else {
                Message::Run(context()?, action)
            }
        }
        Operation::Deferred(kind, key) => {
            Message::AskDeferred(context()?, row_action(*kind, row(state, key)?.clone()))
        }
        Operation::Choose(g) => Message::ChooseFolder(*g),
        Operation::Direction(g, mode) => Message::Direction(*g, *mode),
        Operation::Relinquished(g, value) => Message::Relinquished(*g, *value),
        Operation::Approve(g) => Message::Approve(*g),
        Operation::Confirm(g) => Message::ConfirmAction(*g),
        Operation::Cancel(g) => Message::Cancel(*g),
    };
    (self::target(ui, state, &message).as_ref() == Some(&target)).then_some(message)
}
// Presentation state survives temporary disablement; action eligibility remains
// independently resolved from the current model by target().
fn control_metadata(ui: &UiState, id: &str) -> Metadata {
    if let Some(Form::Approval {
        token,
        mode,
        relinquished,
        ..
    }) = &ui.form
    {
        let generation = token.generation;
        for choice in [
            SyncMode::ReceiveOnly,
            SyncMode::SendReceive,
            SyncMode::SendOnly,
        ] {
            if id
                == control_id(
                    &token.context,
                    &format!("direction:{generation}:{choice:?}"),
                )
            {
                return Metadata::radio(*mode == choice);
            }
        }
        if id == control_id(&token.context, &format!("relinquished:{generation}")) {
            return Metadata {
                role: iced_winit::accessibility::ControlRole::CheckBox,
                toggled: Some(*relinquished),
                ..Metadata::button()
            };
        }
    }
    Metadata::button()
}
// Retain existing keyboard focus only while the same review waits for a read.
// The message and native semantic action remain disabled until it completes.
fn approval_refresh_focus(ui: &UiState, state: &State, id: &str) -> bool {
    let Some(Form::Approval {
        token,
        choosing: false,
        ..
    }) = ui.form.as_ref()
    else {
        return false;
    };
    if ui.picker.is_some()
        || !request_snapshot_current(state, &token.context, &token.request)
        || !state.pending().is_some_and(|ticket| {
            ticket.context == token.context && matches!(&ticket.action, Action::Refresh)
        })
    {
        return false;
    }
    let generation = token.generation;
    [
        format!("choose:{generation}"),
        format!("relinquished:{generation}"),
        format!("confirm:{generation}"),
        format!("direction:{generation}:ReceiveOnly"),
        format!("direction:{generation}:SendReceive"),
        format!("direction:{generation}:SendOnly"),
    ]
    .iter()
    .any(|suffix| id == control_id(&token.context, suffix))
}

pub(super) fn control(
    ui: &UiState,
    state: &State,
    owner: &Accessibility,
    id: String,
    label: &str,
    message: Option<Message>,
) -> Element<'static, Message> {
    // Emphasize the next ordinary action; decline, pause and stop stay secondary.
    // Styling never changes the exact typed admission below.
    let primary = match &message {
        Some(
            Message::Review(_, _)
            | Message::Run(_, Action::Sync(_) | Action::FinishSetup(_))
            | Message::AskAction(_, Action::Recover(_)),
        ) => true,
        Some(Message::Run(_, Action::Resume(_)) | Message::Approve(_)) => true,
        Some(Message::ChooseFolder(generation)) => matches!(ui.form.as_ref(),
            Some(Form::Approval { token, root: None, .. }) if token.generation == *generation),
        Some(Message::ToggleCopies(_, item)) => {
            !item.needs_review
                && !state.requests().iter().any(|request| {
                    request.attachment_id.as_deref() == Some(item.id.as_str())
                        && request.status == ManagedSyncStatus::NeedsReview
                })
        }
        _ => false,
    };
    let mut metadata = control_metadata(ui, &id);
    if let Some(Message::ToggleTechnicalDetails(context, generation)) = &message {
        metadata.expanded = Some(technical_expanded(ui, context, *generation));
    }
    if let Some(Message::ToggleAccess(context, item)) = &message {
        metadata.expanded = Some(folder_access::expanded(ui, context, item));
    }
    if let Some(Message::Run(_, Action::Peer(action))) = &message {
        match action {
            PeerAction::Toggle(item) => metadata.expanded = Some(state.peer_view(item).is_some()),
            PeerAction::Details { binding, .. } => {
                metadata.expanded = state
                    .peer_view(&binding.attachment)
                    .map(|peer| peer.show_identities)
            }
            PeerAction::Select {
                binding, target, ..
            } => {
                metadata = Metadata::radio(
                    state
                        .peer_view(&binding.attachment)
                        .is_some_and(|peer| peer.selected.as_ref() == Some(target)),
                )
            }
            _ => {}
        }
    }
    if let Some(Message::ToggleCopies(context, item)) = &message {
        metadata.expanded = Some(copies_expanded(ui, context, item));
    }
    let typed = message
        .as_ref()
        .and_then(|message| target(ui, state, message));
    let message = message.filter(|_| typed.is_some());
    let primary = primary && message.is_some();
    let is_direction = matches!(
        metadata.role,
        iced_winit::accessibility::ControlRole::RadioButton
    );
    let content: Element<'static, Message> = if is_direction {
        let selected = metadata.toggled == Some(true);
        let enabled = message.is_some();
        // The indicator is decorative; the existing wrapper owns the radio role,
        // selected state, stable ID and guarded keyboard/accessibility action.
        let dot = container(Space::new().width(6).height(6)).style(move |theme: &iced::Theme| {
            container::Style {
                background: selected.then(|| {
                    if enabled {
                        theme.extended_palette().primary.base.color.into()
                    } else {
                        super::super::super::ui_tones(theme).muted.into()
                    }
                }),
                border: iced::Border {
                    radius: 3.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        });
        let indicator = container(dot)
            .center_x(16)
            .center_y(16)
            .style(|theme: &iced::Theme| container::Style {
                border: iced::Border {
                    radius: 8.into(),
                    width: 1.0,
                    color: super::super::super::ui_tones(theme).muted,
                },
                ..Default::default()
            });
        row![
            indicator,
            text(label.strip_prefix("Selected: ").unwrap_or(label).to_owned())
                .size(14)
                .wrapping(text::Wrapping::WordOrGlyph)
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center)
        .into()
    } else {
        text(label.to_owned())
            .size(14)
            .wrapping(text::Wrapping::WordOrGlyph)
            .into()
    };
    let content: Element<'static, Message> = if matches!(
        metadata.role,
        iced_winit::accessibility::ControlRole::CheckBox
    ) {
        // Keep the typed wrapper as the sole keyboard/semantic action owner.
        // The stock checkbox supplies the same guarded message for pointer input.
        container(
            iced::widget::checkbox(metadata.toggled == Some(true))
                .label(label.to_owned())
                .size(16)
                .spacing(8)
                .text_size(14)
                .width(Length::Fill)
                .on_toggle_maybe(message.clone().map(|message| move |_| message.clone())),
        )
        .padding([4, 6])
        .into()
    } else {
        button(content)
            .padding(if is_direction { [3, 6] } else { [8, 10] })
            .width(if is_direction {
                Length::Fill
            } else {
                Length::Shrink
            })
            .on_press_maybe(message.clone())
            .style(move |theme, status| {
                let mut style = if primary {
                    super::super::super::primary_button_style(theme, status)
                } else {
                    super::super::super::subtle_button_style(theme, status)
                };
                if is_direction {
                    style.border.width = 0.0;
                    if matches!(status, button::Status::Active | button::Status::Disabled) {
                        style.background = None;
                    }
                }
                style
            })
            .into()
    };
    let inner = keyboard::keyboard_control_with_temporary_disable(
        id.clone(),
        message,
        approval_refresh_focus(ui, state, &id),
        content,
    );
    semantics::control(
        owner,
        iced::widget::Id::from(id),
        label.to_owned(),
        metadata,
        typed.map(Target::ManagedFolders),
        inner,
    )
}

#[cfg(test)]
#[path = "managed_files_semantics_tests.rs"]
mod tests;
