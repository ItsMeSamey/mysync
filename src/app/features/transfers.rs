//! File sending is independent of persistent folder synchronization.
//! The app must call set_context and include subscription even when this page is hidden.
use super::{
    Context,
    transfers_core::{self as core, Engine, Phase, Recipient, Snapshot},
};
use crate::app::managed_app::folder_picker as managed_folder_picker;
use crate::app::semantics::{Accessibility, Metadata};
use crate::app::{
    keyboard, primary_button_style, secondary_link_style, subtle_button_style, surface_style,
};
use iced_winit::accessibility::GroupRole;
#[path = "transfers_drop.rs"]
mod file_drop;
#[path = "transfers_semantics.rs"]
mod semantic_adapter;
#[cfg(test)]
pub(crate) use file_drop::project_drop_backend;
pub use file_drop::{inspect_drop_window, reconcile_drop_workspace, window_drop_message};
use iced::widget::{button, column, container, progress_bar, responsive, row, scrollable, text};
use iced::{Element, Length, Subscription, Task};
pub use semantic_adapter::{SemanticTarget, resolve_semantic, semantic_revision};
use std::{path::PathBuf, sync::Arc, time::Duration};

/// Process-local identity retained by both the original close and its reply.
/// An older reply keeps its allocation alive, so a retry cannot share its identity.
#[derive(Clone, Debug)]
pub struct CloseIdentity(Arc<()>);

impl CloseIdentity {
    fn new() -> Self {
        Self(Arc::new(()))
    }
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    ChooseRecipient(Recipient),
    OpenRecipients,
    OpenDevices,
    OpenPeople,
    CloseRecipients,
    ToggleRecipientDetails,
    CopyRecipientIdentity { account: bool },
    ChooseFile,
    ReviewDroppedFiles { selection: u64, scope: u64 },
    DiscardDroppedFiles { selection: u64, scope: u64 },
    SendReviewedFile { selection: u64, index: usize },
    DiscardFileSelection(u64),
    ReviewIncoming(IncomingReviewSelection),
    Receive { id: String, resume: bool },
    Reject(String),
    Cancel(String),
    Resume(String),
    Refresh,
    Retry,
    DismissError { revision: u64 },
    ToggleDetails(String),
    CopyIdentity { id: String, account: bool },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationTarget {
    Devices,
    People,
}
/// Public view identity only: never a destination, credential, or accept intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingReviewSelection {
    account_id: String,
    generation: u64,
    epoch: u64,
    revision: u64,
    id: String,
}

fn incoming_review_selection(state: &State) -> Option<IncomingReviewSelection> {
    if state.current != state.desired
        || state.engine.is_none()
        || state.retiring
        || state.recipient_menu
    {
        return None;
    }
    let context = state.current.as_ref()?;
    let transfer = state.snapshot.transfers.iter().find(|transfer| {
        transfer.incoming
            && transfer.phase == Phase::Offered
            && state
                .snapshot
                .transfers
                .iter()
                .filter(|other| other.id == transfer.id)
                .count()
                == 1
    })?;
    Some(IncomingReviewSelection {
        account_id: context.account_id.clone(),
        generation: context.generation,
        epoch: state.epoch,
        revision: state.semantic_revision,
        id: transfer.id.clone(),
    })
}

fn incoming_review_current(state: &State, selection: &IncomingReviewSelection) -> bool {
    // Context replacement advances epoch; admission revision binds the offer's
    // identity and phase even if a removed ID is later reused.
    state.ready() && incoming_review_selection(state).as_ref() == Some(selection)
}
/// The shell's current account, endpoint and profile must still own this pane.
pub fn navigation_context_current(state: &State, context: &Context) -> bool {
    state.current.as_ref() == Some(context) && state.desired.as_ref() == Some(context)
}
/// A current own-device selection intent. It cannot choose a file or create an offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRecipientSelection {
    account_id: String,
    generation: u64,
    epoch: u64,
    revision: u64,
    recipient: Recipient,
}

pub fn prepare_device_recipient(
    state: &State,
    context: &Context,
    device_id: &str,
) -> Option<DeviceRecipientSelection> {
    if !navigation_context_current(state, context)
        || !state.ready()
        || state.recipient_menu
        || state.snapshot.recipients_loading
        || semantic_adapter::visible_error(state).is_some()
        || state.send_selection.is_some()
        || state.drop_files.admission().is_some()
    {
        return None;
    }
    let target = centeral_sdk::protocol::Target::Device {
        device_id: device_id.to_owned(),
    };
    let mut matching = state
        .snapshot
        .recipients
        .iter()
        .filter(|recipient| recipient.target == target);
    let recipient = matching.next()?.clone();
    if matching.next().is_some() {
        return None;
    }
    Some(DeviceRecipientSelection {
        account_id: context.account_id.clone(),
        generation: context.generation,
        epoch: state.epoch,
        revision: state.semantic_revision,
        recipient,
    })
}

pub fn device_recipient_selection_current(
    state: &State,
    context: &Context,
    selection: &DeviceRecipientSelection,
) -> bool {
    let centeral_sdk::protocol::Target::Device { device_id } = &selection.recipient.target else {
        return false;
    };
    prepare_device_recipient(state, context, device_id).as_ref() == Some(selection)
}

pub fn select_device_recipient(
    state: &mut State,
    context: &Context,
    selection: &DeviceRecipientSelection,
) -> bool {
    if !device_recipient_selection_current(state, context, selection) {
        return false;
    }
    let before = semantic_adapter::admission_state(state);
    state.recipient = Some(selection.recipient.clone());
    state.recipient_details = false;
    state.recipient_menu = false;
    semantic_adapter::invalidate_if_changed(state, before);
    true
}

pub fn choose_file_action(state: &State) -> Message {
    state.action(Action::ChooseFile)
}

pub fn own_device_picker_cancel_focus(state: &mut State) {
    state.device_picker_cancel_focus = match state.pending {
        Some((request, Job::Picker)) => Some(request),
        _ => {
            #[cfg(target_os = "linux")]
            {
                state
                    .send_picker_parent_request
                    .as_ref()
                    .map(|(request, _)| *request)
            }
            #[cfg(not(target_os = "linux"))]
            {
                None
            }
        }
    };
}

pub fn retire_device_picker_cancel_focus(state: &mut State) {
    state.device_picker_cancel_focus = None;
    #[cfg(target_os = "linux")]
    {
        state.send_picker_parent_request = None;
    }
}

#[cfg(target_os = "linux")]
pub fn retire_send_picker_parent_reply(state: &mut State, request: u64) {
    if state
        .send_picker_parent_request
        .as_ref()
        .is_some_and(|(owner, _)| *owner == request)
    {
        retire_device_picker_cancel_focus(state);
    }
}

pub fn device_send_status_available(state: &State) -> bool {
    !matches!(state.pending, Some((_, Job::Picker)))
}

pub fn device_recipient_unavailable_reason(state: &State) -> &'static str {
    if matches!(state.pending, Some((_, Job::Picker))) {
        "Finish the open file picker before sending another file."
    } else if state.retiring || !state.orphans.is_empty() || state.shutdown_error.is_some() {
        "File sending needs attention."
    } else if state.snapshot.recipients_loading {
        "Loading available recipients…"
    } else if state.send_selection.is_some()
        || state.drop_files.admission().is_some()
        || semantic_adapter::visible_error(state).is_some()
    {
        "Review the current draft or check the file sending status."
    } else if !state.ready() {
        "File sending is not ready."
    } else {
        "This device cannot be selected right now."
    }
}

/// Only the main shell performs navigation, after its visible-pane/modal guards.
/// This validates the original transfer context and current recipient state again.
pub fn navigation_target(state: &State, message: &Message) -> Option<NavigationTarget> {
    let Message::Action { epoch, action } = message else {
        return None;
    };
    if *epoch != state.epoch || !semantic_adapter::action_enabled(state, action) {
        return None;
    }
    match action {
        Action::OpenDevices => Some(NavigationTarget::Devices),
        Action::OpenPeople => Some(NavigationTarget::People),
        _ => None,
    }
}
#[derive(Clone, Debug)]
pub enum Message {
    FileDrop(file_drop::Event),
    Action {
        epoch: u64,
        action: Action,
    },
    Tick(u64),
    Opened {
        request: u64,
        result: Result<Engine, String>,
    },
    #[cfg(target_os = "linux")]
    SendPickerReady {
        request: u64,
        epoch: u64,
        recipient: Recipient,
        parent:
            Result<managed_folder_picker::SendFileParent, managed_folder_picker::ChooserFailure>,
    },
    Picked {
        request: u64,
        epoch: u64,
        operation: PickOperation,
        result: Result<Option<PickerSelection>, managed_folder_picker::ChooserFailure>,
    },
    Completed {
        request: u64,
        result: Result<core::CommandReceipt, String>,
    },
    OrphanClosed {
        request: u64,
        result: Result<(), String>,
    },
    Closed {
        request: u64,
        owner: CloseIdentity,
        result: Result<(), String>,
    },
}
#[derive(Clone, Debug)]
pub enum PickerSelection {
    SendFiles(Vec<PathBuf>),
    ReceiveFolder(PathBuf),
}

#[derive(Clone, Debug)]
pub enum PickOperation {
    Send(Recipient),
    Receive { id: String, resume: bool },
}
#[derive(Clone)]
struct PickerErrorOrigin {
    epoch: u64,
    // Sealed after the callback's admission-state update, not before it.
    revision: Option<u64>,
    operation: PickOperation,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Open,
    Picker,
    Command,
    Close,
}
struct SendSelection {
    id: u64,
    recipient: Recipient,
    paths: Vec<PathBuf>,
    index: usize,
    request: Option<u64>,
    stopped: bool,
    previous_offer: Option<String>,
}

#[derive(Default)]
pub struct State {
    retiring: bool,
    orphans: std::collections::BTreeMap<u64, Engine>,
    desired: Option<Context>,
    current: Option<Context>,
    engine: Option<Engine>,
    pending: Option<(u64, Job)>,
    close_owner: Option<CloseIdentity>,
    sequence: u64,
    epoch: u64,
    snapshot: Snapshot,
    confirmed_receive: Option<String>,
    recipient: Option<Recipient>,
    send_selection: Option<SendSelection>,
    drop_files: file_drop::Workspace,
    error: Option<String>,
    picker_error_origin: Option<PickerErrorOrigin>,
    device_picker_cancel_focus: Option<u64>,
    #[cfg(target_os = "linux")]
    send_picker_parent_request: Option<(u64, iced::task::Handle)>,
    dismissed_error: Option<String>,
    shutdown_error: Option<String>,
    needs_retry: bool,
    expanded: std::collections::BTreeSet<String>,
    recipient_menu: bool,
    recipient_details: bool,
    semantic_revision: u64,
    identity_exhausted: bool,
    #[cfg(test)]
    pub(crate) stacked_history_fixture: bool,
}
impl State {
    fn exhaust_admission(&mut self, message: &str) {
        self.identity_exhausted = true;
        self.error = Some(message.into());
        self.desired = None;
        self.retiring |= self.current.is_some();
        self.confirmed_receive = None;
        self.recipient = None;
        self.send_selection = None;
        self.drop_files.clear_account();
        retire_device_picker_cancel_focus(self);
        self.expanded.clear();
        self.recipient_menu = false;
        self.recipient_details = false;
        self.picker_error_origin = None;
        if let Some(engine) = &self.engine {
            engine.request_stop();
        }
        for engine in self.orphans.values() {
            engine.request_stop();
        }
    }
    fn next_id(&mut self) -> Option<u64> {
        let Some(next) = self.sequence.checked_add(1) else {
            self.exhaust_admission("File transfer request identities are exhausted.");
            // Keep the pending request. Once it drains, cleanup uses its own
            // retained allocation identity rather than reusing this counter.
            return None;
        };
        self.sequence = next;
        Some(next)
    }
    fn next(&mut self, kind: Job) -> Option<u64> {
        if self.identity_exhausted {
            return None;
        }
        let id = self.next_id()?;
        self.pending = Some((id, kind));
        Some(id)
    }
    fn ready(&self) -> bool {
        !self.identity_exhausted
            && self.desired.is_some()
            && self.current == self.desired
            && self.engine.is_some()
            && self.pending.is_none()
            && self.close_owner.is_none()
            && !self.needs_retry
            && !self.retiring
            && self.orphans.is_empty()
    }
    fn action(&self, action: Action) -> Message {
        Message::Action {
            epoch: self.epoch,
            action,
        }
    }
    fn take(&mut self, request: u64, kind: Job) -> bool {
        if self.pending == Some((request, kind)) {
            self.pending = None;
            true
        } else {
            false
        }
    }
}
pub fn set_context(state: &mut State, context: Option<Context>) -> Task<Message> {
    let before = semantic_adapter::admission_state(state);
    let task = set_context_inner(state, context);
    semantic_adapter::invalidate_if_changed(state, before);
    task
}
fn set_context_inner(state: &mut State, context: Option<Context>) -> Task<Message> {
    if state.desired == context {
        return Task::none();
    }
    if state.identity_exhausted {
        return drive(state);
    }
    let Some(epoch) = state.epoch.checked_add(1) else {
        state.exhaust_admission("File transfer view identities are exhausted.");
        return drive(state);
    };
    state.epoch = epoch;
    state.retiring |= state.current.is_some();
    state.needs_retry = false;
    state.desired = context;
    state.confirmed_receive = None;
    state.recipient = None;
    state.send_selection = None;
    state.drop_files.clear_account();
    retire_device_picker_cancel_focus(state);
    state.expanded.clear();
    state.recipient_menu = false;
    state.recipient_details = false;
    state.error = None;
    state.picker_error_origin = None;
    if let Some(engine) = &state.engine {
        engine.request_stop();
    }
    drive(state)
}
pub fn suspend_context(state: &mut State) -> Task<Message> {
    set_context(state, None)
}
pub fn is_quiescent(state: &State) -> bool {
    state.engine.is_none()
        && state.pending.is_none()
        && state.close_owner.is_none()
        && state.current.is_none()
        && state.orphans.is_empty()
}
pub fn shutdown_error(state: &State) -> Option<&str> {
    state.shutdown_error.as_deref()
}
/// Parent shutdown must retain this State and Provider until quiescent.
pub fn retry_shutdown(state: &mut State) -> Task<Message> {
    let before = semantic_adapter::admission_state(state);
    let task = retry_shutdown_inner(state);
    semantic_adapter::invalidate_if_changed(state, before);
    task
}
fn retry_shutdown_inner(state: &mut State) -> Task<Message> {
    if state.pending.is_some() || state.close_owner.is_some() {
        return Task::none();
    }
    state.shutdown_error = None;
    if let Some((&request, engine)) = state.orphans.iter().next() {
        let engine = engine.clone();
        return Task::perform(async move { engine.shutdown().await }, move |result| {
            Message::OrphanClosed { request, result }
        });
    }
    drive(state)
}
pub fn incoming_count(state: &State) -> usize {
    state
        .snapshot
        .transfers
        .iter()
        .filter(|transfer| transfer.phase == Phase::Offered)
        .count()
}
pub fn active_count(state: &State) -> usize {
    state
        .snapshot
        .transfers
        .iter()
        .filter(|transfer| {
            matches!(
                transfer.phase,
                Phase::Waiting | Phase::Sending | Phase::Receiving
            )
        })
        .count()
}
/// Call from the parent's Escape handler before closing another surface.
pub fn dismiss_overlay(state: &mut State) -> Option<Task<Message>> {
    if state.recipient_menu {
        let before = semantic_adapter::admission_state(state);
        state.recipient_menu = false;
        semantic_adapter::invalidate_if_changed(state, before);
        Some(keyboard::focus(recipient_return_focus(state)))
    } else {
        None
    }
}
pub fn recipient_menu_open(state: &State) -> bool {
    state.recipient_menu
}
pub fn keyboard_focus_scope(state: &State) -> Option<iced::widget::Id> {
    state
        .recipient_menu
        .then(|| iced::widget::Id::from(format!("file-transfer-{}-recipient-menu", state.epoch)))
}
fn recipient_key(recipient: &Recipient) -> String {
    use centeral_sdk::protocol::Target;
    match &recipient.target {
        Target::Device { device_id } => format!("recipient-own-{device_id}"),
        Target::AccountDevice {
            public_key,
            device_id,
        } => format!("recipient-peer-{public_key}-{device_id}"),
        Target::Account { public_key } => format!("recipient-account-{public_key}"),
        Target::Group { group_id } => format!("recipient-group-{group_id}"),
    }
}
pub fn subscription(state: &State) -> Subscription<Message> {
    if state.engine.is_some() {
        iced::time::every(Duration::from_millis(200))
            .with(state.epoch)
            .map(|(epoch, _)| Message::Tick(epoch))
    } else {
        Subscription::none()
    }
}
fn drive(state: &mut State) -> Task<Message> {
    if state.pending.is_some()
        || state.close_owner.is_some()
        || state.shutdown_error.is_some()
        || !state.orphans.is_empty()
    {
        return Task::none();
    }
    if state.retiring || state.current != state.desired {
        if let Some(engine) = state.engine.clone() {
            let request = state.sequence;
            let owner = CloseIdentity::new();
            state.close_owner = Some(owner.clone());
            state.pending = Some((request, Job::Close));
            return Task::perform(async move { engine.shutdown().await }, move |result| {
                Message::Closed {
                    request,
                    owner: owner.clone(),
                    result,
                }
            });
        }
        state.current = None;
        state.retiring = false;
        state.snapshot = Snapshot::default();
    }
    if state.engine.is_none()
        && !state.needs_retry
        && let Some(context) = state.desired.clone()
    {
        let Some(request) = state.next(Job::Open) else {
            return Task::none();
        };
        state.current = Some(context.clone());
        return Task::perform(Engine::connect(context), move |result| Message::Opened {
            request,
            result,
        });
    }
    Task::none()
}
fn command(state: &mut State, command: core::Command) -> Task<Message> {
    let Some(engine) = state.engine.clone() else {
        return Task::none();
    };
    let Some(request) = state.next(Job::Command) else {
        return Task::none();
    };
    Task::perform(
        async move { engine.command_with_receipt(command).await },
        move |result| Message::Completed { request, result },
    )
}
pub fn update(state: &mut State, message: Message) -> Task<Message> {
    let before = semantic_adapter::admission_state(state);
    let task = update_inner(state, message);
    semantic_adapter::invalidate_if_changed(state, before);
    if let Some(origin) = state.picker_error_origin.as_mut()
        && origin.revision.is_none()
    {
        origin.revision = Some(state.semantic_revision);
    }
    task
}
fn error_return_focus(state: &State) -> Option<String> {
    if !state.ready() || state.recipient_menu {
        return None;
    }
    let key = state
        .picker_error_origin
        .as_ref()
        .filter(|origin| {
            state.error.is_some()
                && origin.epoch == state.epoch
                && origin.revision == Some(state.semantic_revision)
                && semantic_adapter::picker_operation_enabled(state, &origin.operation)
        })
        .and_then(|origin| match &origin.operation {
            PickOperation::Send(recipient)
                if semantic_adapter::selected_send_recipient(state, recipient).is_some() =>
            {
                Some("choose-file".into())
            }
            PickOperation::Receive { id, resume } => Some(format!(
                "{}-{id}",
                if *resume { "receive-resume" } else { "accept" }
            )),
            _ => None,
        })
        .unwrap_or_else(|| "refresh".into());
    Some(semantic_adapter::control_id(state, &key))
}
fn show_picker_error(
    state: &mut State,
    epoch: u64,
    operation: PickOperation,
    failure: managed_folder_picker::ChooserFailure,
) -> Task<Message> {
    state.error = Some(failure.message().to_owned());
    state.picker_error_origin = Some(PickerErrorOrigin {
        epoch,
        revision: None,
        operation,
    });
    // Reveal the announced error without moving focus from another page or modal.
    iced::advanced::widget::operate(iced::advanced::widget::operation::scrollable::scroll_to(
        iced::widget::Id::new("file-transfers-body"),
        iced::advanced::widget::operation::scrollable::AbsoluteOffset {
            x: Some(0.0),
            y: Some(0.0),
        },
    ))
}
fn review_files(
    state: &mut State,
    id: u64,
    recipient: Recipient,
    paths: Vec<PathBuf>,
) -> Task<Message> {
    state.send_selection = Some(SendSelection {
        id,
        recipient,
        paths,
        index: 0,
        request: None,
        stopped: false,
        previous_offer: None,
    });
    let key = if selected_identity(state).is_some() {
        "recipient-verify"
    } else {
        "recipient"
    };
    keyboard::focus_if_present(semantic_adapter::control_id(state, key))
}

fn update_inner(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::FileDrop(event) => return file_drop::update(state, event),
        Message::Tick(epoch) if epoch == state.epoch => {
            if let Some(engine) = &state.engine {
                state.snapshot = engine.snapshot();
            }
        }
        Message::Opened { request, result } => {
            if !state.take(request, Job::Open) {
                // A late successful owner must still be joined, never discarded silently.
                if let Ok(engine) = result {
                    engine.request_stop();
                    state.orphans.insert(request, engine.clone());
                    return Task::perform(async move { engine.shutdown().await }, move |result| {
                        Message::OrphanClosed { request, result }
                    });
                }
                return Task::none();
            }
            match result {
                Ok(engine) => {
                    if state.current != state.desired {
                        engine.request_stop();
                    }
                    state.snapshot = engine.snapshot();
                    if state.snapshot.recovery_required {
                        state.retiring = true;
                        state.shutdown_error = state.snapshot.error.clone();
                    }
                    state.engine = Some(engine);
                }
                Err(error) => {
                    state.current = None;
                    state.error = Some(error);
                    state.picker_error_origin = None;
                    state.needs_retry = true;
                }
            }
        }
        Message::OrphanClosed { request, result } => match result {
            Ok(()) => {
                state.orphans.remove(&request);
            }
            Err(error) => state.shutdown_error = Some(error),
        },
        Message::Closed {
            request,
            owner,
            result,
        } => {
            if !state
                .close_owner
                .as_ref()
                .is_some_and(|original| original.same(&owner))
                || !state.take(request, Job::Close)
            {
                return Task::none();
            }
            state.close_owner = None;
            match result {
                Ok(()) => {
                    state.engine = None;
                    state.current = None;
                    state.retiring = false;
                    state.snapshot = Snapshot::default();
                    state.confirmed_receive = None;
                    state.shutdown_error = None;
                    state.needs_retry = false;
                }
                Err(error) => {
                    state.shutdown_error = Some(error);
                }
            }
        }
        Message::Completed { request, result } => {
            if !state.take(request, Job::Command) {
                return Task::none();
            }
            let mut finished_selection = false;
            if let Some(selection) = state
                .send_selection
                .as_mut()
                .filter(|s| s.request == Some(request))
            {
                selection.request = None;
                if let Ok(core::CommandReceipt::OfferStarted { id }) = &result {
                    selection.previous_offer = Some(id.clone());
                    selection.index += 1;
                    finished_selection = selection.index == selection.paths.len();
                } else {
                    selection.stopped = true;
                }
            }
            if finished_selection {
                state.send_selection = None;
            }
            if let Err(error) = result {
                state.error = Some(error);
                state.picker_error_origin = None;
            }
            if let Some(engine) = &state.engine {
                state.snapshot = engine.snapshot();
            }
        }
        #[cfg(target_os = "linux")]
        Message::SendPickerReady {
            request,
            epoch,
            recipient,
            parent,
        } => {
            if state
                .send_picker_parent_request
                .as_ref()
                .map(|(owner, _)| *owner)
                != Some(request)
            {
                return Task::none();
            }
            state.send_picker_parent_request = None;
            let restore_focus = state.device_picker_cancel_focus.take() == Some(request);
            if epoch != state.epoch
                || state.sequence != request
                || state.recipient.as_ref() != Some(&recipient)
                || !semantic_adapter::action_enabled(state, &Action::ChooseFile)
            {
                return Task::none();
            }
            let parent = match parent {
                Ok(parent) => parent,
                Err(error) => {
                    return show_picker_error(state, epoch, PickOperation::Send(recipient), error);
                }
            };
            let Some(request) = state.next(Job::Picker) else {
                return Task::none();
            };
            state.device_picker_cancel_focus = restore_focus.then_some(request);
            return Task::perform(
                managed_folder_picker::choose_transfer_files(parent),
                move |result| Message::Picked {
                    request,
                    epoch,
                    operation: PickOperation::Send(recipient.clone()),
                    result: result.map(|paths| paths.map(PickerSelection::SendFiles)),
                },
            );
        }
        Message::Picked {
            request,
            epoch,
            operation,
            result,
        } => {
            // Matching obsolete completions still drain the original picker owner.
            if !state.take(request, Job::Picker) {
                return Task::none();
            }
            let restore_focus = state.device_picker_cancel_focus.take() == Some(request);
            if epoch != state.epoch
                || !semantic_adapter::picker_operation_enabled(state, &operation)
            {
                return drive(state);
            }
            match (operation, result) {
                (PickOperation::Send(recipient), Ok(Some(PickerSelection::SendFiles(paths))))
                    if !paths.is_empty() =>
                {
                    if state.picker_error_origin.as_ref().is_some_and(|origin| {
                        origin.epoch == epoch
                            && matches!(&origin.operation, PickOperation::Send(failed) if failed == &recipient)
                    }) {
                        state.error = None;
                        state.picker_error_origin = None;
                    }
                    state.recipient_details = false;
                    return review_files(state, request, recipient, paths);
                }
                (PickOperation::Send(_), Ok(None)) if restore_focus => {
                    return keyboard::focus_if_present(semantic_adapter::control_id(
                        state,
                        "choose-file",
                    ));
                }
                (
                    PickOperation::Receive { id, resume },
                    Ok(Some(PickerSelection::ReceiveFolder(root))),
                ) => {
                    state.confirmed_receive = Some(id.clone());
                    return command(state, core::Command::Accept { id, root, resume });
                }
                (operation, Err(failure)) => {
                    return show_picker_error(state, epoch, operation, failure);
                }
                _ => {}
            }
        }
        Message::Action { epoch, action } if epoch == state.epoch => {
            if !semantic_adapter::action_enabled(state, &action) {
                return Task::none();
            }
            if matches!(action, Action::Retry) && state.pending.is_none() {
                state.shutdown_error = None;
                if let Some((&request, engine)) = state.orphans.iter().next() {
                    let engine = engine.clone();
                    return Task::perform(async move { engine.shutdown().await }, move |result| {
                        Message::OrphanClosed { request, result }
                    });
                }
                state.needs_retry = false;
                if state.engine.is_none() {
                    state.current = None;
                }
                return drive(state);
            }
            if matches!(action, Action::DismissError { .. }) {
                let focus = error_return_focus(state);
                state.error = None;
                state.picker_error_origin = None;
                state.dismissed_error = state.snapshot.error.clone();
                return focus
                    .map(keyboard::focus_if_present)
                    .unwrap_or_else(Task::none);
            }
            match &action {
                Action::ToggleRecipientDetails => {
                    state.recipient_details = !state.recipient_details;
                    return Task::none();
                }
                Action::CopyRecipientIdentity { account } => {
                    if let Some(identity) = selected_identity(state) {
                        return iced::clipboard::write(if *account {
                            identity.account_id
                        } else {
                            identity.device_id
                        });
                    }
                    return Task::none();
                }
                Action::CloseRecipients => {
                    state.recipient_menu = false;
                    return keyboard::focus(recipient_return_focus(state));
                }
                Action::ToggleDetails(id) => {
                    if state
                        .snapshot
                        .transfers
                        .iter()
                        .any(|transfer| &transfer.id == id)
                        && !state.expanded.remove(id)
                    {
                        state.expanded.insert(id.clone());
                    }
                    return Task::none();
                }
                Action::CopyIdentity { id, account } => {
                    if let Some(identity) = state
                        .snapshot
                        .transfers
                        .iter()
                        .find(|transfer| &transfer.id == id)
                        .and_then(|transfer| transfer.peer_identity.as_ref())
                    {
                        return iced::clipboard::write(if *account {
                            identity.account_id.clone()
                        } else {
                            identity.device_id.clone()
                        });
                    }
                    return Task::none();
                }
                _ => {}
            }
            if !state.ready() {
                return Task::none();
            }
            match action {
                Action::OpenRecipients => {
                    state.recipient_menu = true;
                    return keyboard::focus(format!(
                        "file-transfer-{}-recipient-close",
                        state.epoch
                    ));
                }
                Action::ChooseRecipient(recipient) => {
                    if state.snapshot.recipients.contains(&recipient) {
                        state.recipient = Some(recipient);
                        state.recipient_details = false;
                        state.recipient_menu = false;
                        return keyboard::focus(format!("file-transfer-{}-recipient", state.epoch));
                    }
                }
                Action::ChooseFile => {
                    let Some(recipient) = state.recipient.clone() else {
                        return Task::none();
                    };
                    let epoch = state.epoch;
                    #[cfg(target_os = "linux")]
                    {
                        let Some(request) = state.next_id() else {
                            return Task::none();
                        };
                        let task = iced::window::oldest().then(move |id| {
                            let recipient = recipient.clone();
                            let failure = managed_folder_picker::file_parent_failure;
                            let Some(id) = id else {
                                return Task::done(Message::SendPickerReady {
                                    request,
                                    epoch,
                                    recipient,
                                    parent: Err(failure()),
                                });
                            };
                            iced::window::owned(id).then(move |native| {
                                let recipient = recipient.clone();
                                let Some(window) = native.and_then(|native| {
                                    native.downcast::<iced_winit::winit::window::Window>().ok()
                                }) else {
                                    return Task::done(Message::SendPickerReady {
                                        request,
                                        epoch,
                                        recipient,
                                        parent: Err(failure()),
                                    });
                                };
                                Task::perform(
                                    managed_folder_picker::export_send_file_parent(window),
                                    move |parent| Message::SendPickerReady {
                                        request,
                                        epoch,
                                        recipient: recipient.clone(),
                                        parent,
                                    },
                                )
                            })
                        });
                        let (task, cancel) = task.abortable();
                        state.send_picker_parent_request = Some((request, cancel.abort_on_drop()));
                        return task;
                    }
                    #[cfg(not(target_os = "linux"))]
                    let Some(request) = state.next(Job::Picker) else {
                        return Task::none();
                    };
                    #[cfg(not(target_os = "linux"))]
                    return Task::perform(
                        managed_folder_picker::choose_transfer_files(),
                        move |result| Message::Picked {
                            request,
                            epoch,
                            operation: PickOperation::Send(recipient.clone()),
                            result: result.map(|paths| paths.map(PickerSelection::SendFiles)),
                        },
                    );
                }
                Action::ReviewDroppedFiles { selection, .. } => {
                    return file_drop::review(state, selection);
                }
                Action::DiscardDroppedFiles { .. } => {
                    state.drop_files.discard();
                    return keyboard::focus_if_present(semantic_adapter::control_id(
                        state,
                        "choose-file",
                    ));
                }
                Action::SendReviewedFile { .. } => {
                    let Some(selection) = state.send_selection.as_ref() else {
                        return Task::none();
                    };
                    let Some(path) = selection.paths.get(selection.index).cloned() else {
                        return Task::none();
                    };
                    let Some(recipient) =
                        semantic_adapter::selected_send_recipient(state, &selection.recipient)
                            .cloned()
                    else {
                        return Task::none();
                    };
                    let task = command(state, core::Command::Send { path, recipient });
                    let request = state.pending.map(|(request, _)| request);
                    if let Some(selection) = state.send_selection.as_mut() {
                        selection.request = request;
                    }
                    return task;
                }
                Action::DiscardFileSelection(_) => {
                    state.send_selection = None;
                    return keyboard::focus_if_present(semantic_adapter::control_id(
                        state,
                        "choose-file",
                    ));
                }
                Action::Receive { id, resume } => {
                    let Some(request) = state.next(Job::Picker) else {
                        return Task::none();
                    };
                    let epoch = state.epoch;
                    return Task::perform(
                        managed_folder_picker::choose_transfer_folder(),
                        move |result| Message::Picked {
                            request,
                            epoch,
                            operation: PickOperation::Receive {
                                id: id.clone(),
                                resume,
                            },
                            result: result.map(|root| root.map(PickerSelection::ReceiveFolder)),
                        },
                    );
                }
                Action::Reject(id) => return command(state, core::Command::Reject(id)),
                Action::Cancel(id) => return command(state, core::Command::Cancel(id)),
                Action::Resume(id) => return command(state, core::Command::Resume(id)),
                Action::Refresh => return command(state, core::Command::Refresh),
                Action::ReviewIncoming(selection) => {
                    return keyboard::focus(semantic_adapter::control_id(
                        state,
                        &format!("accept-{}", selection.id),
                    ));
                }
                Action::OpenDevices
                | Action::OpenPeople
                | Action::ToggleRecipientDetails
                | Action::CopyRecipientIdentity { .. }
                | Action::CloseRecipients
                | Action::Retry
                | Action::DismissError { .. }
                | Action::ToggleDetails(_)
                | Action::CopyIdentity { .. } => {}
            }
        }
        _ => {}
    }
    drive(state)
}

fn transfer_progress_style(theme: &iced::Theme) -> iced::widget::progress_bar::Style {
    let palette = theme.extended_palette();
    let track = palette.background.strong;
    let accent = palette.primary.base.color;
    let contrast = |fill| crate::app::quantized_text_contrast(fill, track.color);
    let fill = if contrast(accent) >= 3.0 {
        accent
    } else {
        let tinted = crate::app::mix_color(accent, track.text, 0.25);
        if contrast(tinted) >= 3.0 {
            tinted
        } else {
            track.text
        }
    };
    iced::widget::progress_bar::Style {
        bar: fill.into(),
        ..iced::widget::progress_bar::primary(theme)
    }
}

pub fn view<'a>(state: &'a State, owner: &'a Accessibility) -> Element<'a, Message> {
    responsive(move |size| view_at_width(state, owner, size.width >= 900.0)).into()
}

fn recipient_return_focus(state: &State) -> String {
    let target = if known_empty_recipient_setup(state) {
        "refresh"
    } else {
        "recipient"
    };
    format!("file-transfer-{}-{target}", state.epoch)
}

fn known_empty_recipient_setup(state: &State) -> bool {
    state.ready()
        && state.recipient.is_none()
        && !state.recipient_menu
        && !state.snapshot.recipients_loading
        && state.snapshot.recipients.is_empty()
        && state.snapshot.error.is_none()
        && state.error.is_none()
        && state.shutdown_error.is_none()
}

fn view_at_width<'a>(
    state: &'a State,
    owner: &'a Accessibility,
    wide: bool,
) -> Element<'a, Message> {
    let ready = state.ready();
    let empty_setup = known_empty_recipient_setup(state);
    let staged = (state.engine.is_some() && state.send_selection.is_none())
        .then(|| file_drop::staged_view(state, owner))
        .flatten();
    let compact_idle = !wide
        && !empty_setup
        && state.engine.is_some()
        && state.send_selection.is_none()
        && staged.is_none();
    let selection = if wide {
        None
    } else {
        incoming_review_selection(state)
    };
    let count = if selection.is_some() {
        state
            .snapshot
            .transfers
            .iter()
            .filter(|transfer| {
                transfer.incoming
                    && transfer.phase == Phase::Offered
                    && state
                        .snapshot
                        .transfers
                        .iter()
                        .filter(|other| other.id == transfer.id)
                        .count()
                        == 1
            })
            .count()
    } else {
        0
    };
    let (heading, guidance) = match (empty_setup, count) {
        (true, 1) => (
            "Incoming file",
            "Choose a destination to accept. Nothing is saved automatically.",
        ),
        (true, 2..) => (
            "Incoming files",
            "Choose a destination to accept. Nothing is saved automatically.",
        ),
        (true, 0) => (
            "Connect a device to send files",
            "Send once. The recipient chooses where to save it.",
        ),
        (false, _) if compact_idle => (
            "Recipient",
            "Review files before sending. The recipient chooses where to save.",
        ),
        (false, _) => (
            "Recipient",
            "Send once. The recipient chooses where to save it.",
        ),
    };
    let mut content = column![text(heading).size(18), text(guidance).size(14)].spacing(8);
    if let Some(error) = semantic_adapter::visible_error(state) {
        content = content.push(
            container(
                column![
                    semantic_adapter::readable(
                        state,
                        "error",
                        error.to_owned(),
                        true,
                        text(error).size(14).wrapping(text::Wrapping::WordOrGlyph)
                    ),
                    control(
                        state,
                        owner,
                        "error-action",
                        if state.shutdown_error.is_some() {
                            "Retry cleanup"
                        } else if state.needs_retry {
                            "Retry connection"
                        } else {
                            "Dismiss"
                        },
                        Some(if state.shutdown_error.is_some() || state.needs_retry {
                            Action::Retry
                        } else {
                            Action::DismissError {
                                revision: state.semantic_revision,
                            }
                        }),
                        false
                    )
                ]
                .spacing(8),
            )
            .padding(12)
            .width(Length::Fill)
            .style(surface_style),
        );
    }
    if let Some(selection) = selection {
        let label = if count == 1 {
            "Review incoming file".into()
        } else {
            format!("Review incoming files ({count})")
        };
        content = content.push(control(
            state,
            owner,
            "review-incoming",
            &label,
            Some(Action::ReviewIncoming(selection)),
            false,
        ));
    }
    if state.engine.is_none() {
        content = content.push(
            text(if state.pending.is_some() {
                "Preparing file transfers…"
            } else if state.desired.is_some() {
                "File transfers are unavailable. Retry the connection to continue."
            } else {
                "File sending is unavailable until your account connection is ready."
            })
            .size(15),
        );
    } else {
        let recipient_label = state
            .recipient
            .as_ref()
            .map(|recipient| recipient_display_label(recipient, true))
            .unwrap_or_else(|| "Choose a person or device".into());
        if !empty_setup {
            content = content.push(control(
                state,
                owner,
                "recipient",
                &recipient_label,
                ready.then_some(Action::OpenRecipients),
                false,
            ));
        }
        if state.recipient_menu {
            let mut choices = column![control(
                state,
                owner,
                "recipient-close",
                "Close recipients",
                Some(Action::CloseRecipients),
                false
            )]
            .spacing(6);
            for recipient in &state.snapshot.recipients {
                choices = choices.push(control(
                    state,
                    owner,
                    &recipient_key(recipient),
                    &recipient_display_label(recipient, true),
                    ready.then(|| Action::ChooseRecipient(recipient.clone())),
                    false,
                ));
            }
            if state.snapshot.recipients.is_empty() {
                choices = choices.push(text("No recipient devices available yet.").size(14));
            }
            content = content.push(semantic_adapter::group(
                state,
                "recipient-options",
                GroupRole::RadioGroup,
                "Recipient devices".into(),
                container(scrollable(choices).height(Length::Shrink))
                    .max_height(216.0)
                    .id(format!("file-transfer-{}-recipient-menu", state.epoch))
                    .padding(8)
                    .width(Length::Fill)
                    .style(surface_style),
            ));
        }
        if state.snapshot.recipients_loading {
            content = content.push(text("Loading your devices and connected people…").size(14));
        } else if state.snapshot.recipients.is_empty() && state.snapshot.error.is_none() {
            if empty_setup {
                content = content.push(
                    row![
                        control(
                            state,
                            owner,
                            "open-devices",
                            "Your devices",
                            Some(Action::OpenDevices),
                            false
                        ),
                        control(
                            state,
                            owner,
                            "open-people",
                            "People",
                            Some(Action::OpenPeople),
                            false
                        ),
                        control(
                            state,
                            owner,
                            "refresh",
                            "Refresh recipients",
                            ready.then_some(Action::Refresh),
                            false
                        ),
                    ]
                    .spacing(8)
                    .wrap()
                    .vertical_spacing(8),
                );
            } else {
                content = content.push(
                    column![
                        text("No recipient devices are available. Connect a device, then refresh this list.")
                            .size(14)
                            .wrapping(text::Wrapping::WordOrGlyph),
                        row![
                            control(state, owner, "open-devices", "Your devices", Some(Action::OpenDevices), false),
                            control(state, owner, "open-people", "People", Some(Action::OpenPeople), false),
                        ].spacing(8),
                    ].spacing(8),
                );
                content = content.push(text("Files are sent to one specific device.").size(13));
            }
        }
        let identity = selected_identity(state);
        let verify = identity.as_ref().map(|_| {
            control(
                state,
                owner,
                "recipient-verify",
                if state.recipient_details {
                    "Hide destination details"
                } else {
                    "Verify destination"
                },
                Some(Action::ToggleRecipientDetails),
                false,
            )
        });
        if compact_idle {
            if let Some(guidance) = file_drop::compact_guidance(state) {
                content = content.push(guidance);
            }
            content = content.push(send_picker_controls(state, owner, verify));
        } else if let Some(verify) = verify {
            content = content.push(verify);
        }
        if let Some(identity) = identity.filter(|_| state.recipient_details) {
            let identity_text = format!(
                "Selected destination\nAccount\n{}\nDevice\n{}",
                identity.account_id, identity.device_id
            );
            let details = column![
                semantic_adapter::readable(
                    state,
                    "recipient-identity",
                    identity_text.clone(),
                    false,
                    text(identity_text).size(12).wrapping(text::Wrapping::Glyph)
                ),
                control(
                    state,
                    owner,
                    "recipient-copy-account",
                    "Copy destination account ID",
                    Some(Action::CopyRecipientIdentity { account: true }),
                    false
                ),
                control(
                    state,
                    owner,
                    "recipient-copy-device",
                    "Copy destination device ID",
                    Some(Action::CopyRecipientIdentity { account: false }),
                    false
                )
            ]
            .spacing(8);
            content = content.push(semantic_adapter::group(
                state,
                "recipient-verification",
                GroupRole::Group,
                "Selected destination identity".into(),
                container(details)
                    .padding(12)
                    .width(Length::Fill)
                    .style(surface_style),
            ));
        }
        if let Some(selection) = &state.send_selection {
            let filename = selection.paths[selection.index]
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let selected = semantic_adapter::selected_send_recipient(state, &selection.recipient);
            content = content.push(
                text(format!(
                    "File {} of {} for {}",
                    selection.index + 1,
                    selection.paths.len(),
                    selected.unwrap_or(&selection.recipient)
                ))
                .size(14),
            );
            content =
                content.push(text(filename.into_owned()).wrapping(text::Wrapping::WordOrGlyph));
            if selection.stopped {
                content = content.push(text("Could not confirm this offer. Check transfer history before choosing files again. Later files were not offered.").size(13));
            } else if selected.is_none() {
                content = content.push(
                    text("Select the original recipient to continue this selection.").size(13),
                );
            } else if let Some(id) = selection.previous_offer.as_ref() {
                match semantic_adapter::previous_offer_phase(state, id) {
                    Some(Phase::Complete)
                        if semantic_adapter::previous_offer_settled(state, id) => {}
                    Some(Phase::Complete) => {
                        content = content.push(text("The recipient saved the previous file, but its transfer needs attention. Check history before choosing the remaining files again.").size(13));
                    }
                    Some(Phase::Cancelled) => {
                        content = content.push(text("The previous transfer was cancelled. Discard this selection to choose the remaining files again.").size(13));
                    }
                    Some(Phase::Failed | Phase::Interrupted) => {
                        content = content.push(text("Resume the previous transfer in history, or discard the remaining selection.").size(13));
                    }
                    _ => {
                        content = content.push(
                            text("Waiting for the previous file to finish before sending another.")
                                .size(13),
                        );
                    }
                }
            }
            content = content.push(
                row![
                    control(
                        state,
                        owner,
                        "send-reviewed-file",
                        "Send this file",
                        Some(Action::SendReviewedFile {
                            selection: selection.id,
                            index: selection.index
                        }),
                        true
                    ),
                    control(
                        state,
                        owner,
                        "discard-files",
                        "Discard remaining selection",
                        Some(Action::DiscardFileSelection(selection.id)),
                        false
                    ),
                ]
                .spacing(8)
                .wrap()
                .vertical_spacing(8),
            );
        } else if let Some(review) = staged {
            content = content.push(review);
        } else if !empty_setup && !compact_idle {
            content = content.push(file_drop::guidance(state));
            content = content.push(send_picker_controls(state, owner, None));
        }
    }
    if state.pending.is_some() && state.engine.is_some() {
        content = content.push(text("Finishing the current action…").size(13));
    }
    let mut history = column![text("Transfers").size(18)].spacing(8);
    let mut history_keys = vec![crate::app::ManagementRowKey::Header];
    if state.snapshot.transfers.is_empty() {
        history_keys.push(crate::app::ManagementRowKey::Empty);
        history = history.push(text("No files sent or received yet. Incoming files wait here until you choose where to save them.").size(14));
    }
    for transfer in receive_continuity_order(state) {
        let receipt = transfer.phase == Phase::Complete;
        let requested = waiting_requested_device(transfer);
        let size_and_device = format!(
            "{}{}",
            human_size(transfer.size),
            transfer
                .peer_identity
                .as_ref()
                .map(|identity| format!(" · device {}", short_identity(&identity.device_id)))
                .unwrap_or_default()
        );
        let progress = match (&transfer.phase, transfer.incoming) {
            (Phase::Sending, false) => Some(("Received by recipient", "received by recipient")),
            (Phase::Receiving, true) => Some(("Received", "received here")),
            _ => None,
        };
        let progress = progress
            .filter(|_| transfer.size > 0 && transfer.offset <= transfer.size)
            .map(|(bytes_label, heading_label)| {
                let fraction = (transfer.offset as f64 / transfer.size as f64) as f32;
                let percent = u128::from(transfer.offset) * 100 / u128::from(transfer.size);
                (bytes_label, heading_label, percent, fraction)
            });
        let active = matches!(transfer.phase, Phase::Sending | Phase::Receiving);
        let waiting_cancel = !wide
            && !transfer.incoming
            && transfer.phase == Phase::Waiting
            && semantic_adapter::action_enabled(state, &Action::Cancel(transfer.id.clone()));
        let header_cancel = active || waiting_cancel;
        let cancel = move |compact_header| {
            control_with_visible_label(
                state,
                owner,
                &format!("cancel-{}", transfer.id),
                "Cancel transfer",
                if compact_header {
                    "Cancel"
                } else {
                    "Cancel transfer"
                },
                ready.then(|| Action::Cancel(transfer.id.clone())),
                false,
            )
        };
        let mut heading = row![
            text(&transfer.name)
                .size(17)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
            text(if transfer.incoming {
                "Incoming"
            } else {
                "Outgoing"
            })
            .size(12),
        ]
        .spacing(8);
        if !wide && let Some((_, heading_label, percent, _)) = progress {
            let label = format!("{percent}% {heading_label}");
            heading = heading.push(semantic_adapter::readable(
                state,
                &format!("progress-{}", transfer.id),
                label.clone(),
                false,
                text(label).size(14).wrapping(text::Wrapping::WordOrGlyph),
            ));
        }
        let status_first = !wide
            && transfer.incoming
            && matches!(
                transfer.phase,
                Phase::Interrupted | Phase::Failed | Phase::Cancelled | Phase::Complete
            );
        let status_text = move || {
            semantic_adapter::readable(
                state,
                &format!("status-{}", transfer.id),
                format!("{}: {}", transfer.name, transfer.detail),
                false,
                text(&transfer.detail)
                    .size(14)
                    .wrapping(text::Wrapping::WordOrGlyph),
            )
        };
        let reference = repeated_transfer_reference(transfer, &state.snapshot.transfers);
        let transfer_reference = move |reference: &str| {
            semantic_adapter::readable(
                state,
                &format!("reference-{}", transfer.id),
                reference.to_owned(),
                false,
                text(reference.to_owned())
                    .size(12)
                    .wrapping(text::Wrapping::Glyph),
            )
        };
        // Keep both content slots and the action subtree. Compact passive rows
        // read the same status before their peer, size and optional reference.
        let metadata_reference = reference.clone().filter(|_| requested.is_none());
        let transfer_metadata = move || {
            let mut metadata = column![].spacing(4);
            if progress.is_some() {
                let direction = if transfer.incoming { "From" } else { "To" };
                let peer = text(format!("{direction} {}", transfer.peer))
                    .size(14)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph);
                let mut destination = row![peer].spacing(8);
                if let Some(identity) = &transfer.peer_identity {
                    let device = short_identity(&identity.device_id);
                    let visible = if wide {
                        format!("Device {device}")
                    } else {
                        device.to_owned()
                    };
                    destination = destination.push(semantic_adapter::readable(
                        state,
                        &format!("destination-device-{}", transfer.id),
                        format!("Device ID {device}"),
                        false,
                        text(visible).size(14).wrapping(text::Wrapping::WordOrGlyph),
                    ));
                }
                metadata = metadata.push(destination);
            } else if let Some((account, device)) = requested {
                let short = waiting_requested_label(device, &state.snapshot.transfers);
                let size = human_size(transfer.size);
                let presentation = format!("{} · {size} · {short}", transfer.peer);
                let spoken = format!(
                    "{} · {size} · {}",
                    transfer.peer,
                    requested_device_details(account, device)
                );
                metadata = metadata.push(semantic_adapter::readable(
                    state,
                    &format!("requested-device-{}", transfer.id),
                    spoken,
                    false,
                    text(presentation)
                        .size(15)
                        .wrapping(text::Wrapping::WordOrGlyph),
                ));
            } else {
                metadata = metadata.push(
                    text(format!("{} · {size_and_device}", transfer.peer))
                        .size(15)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            if let Some(reference) = metadata_reference.as_deref() {
                metadata = metadata.push(transfer_reference(reference));
            }
            metadata
        };
        // Keep the active control in the same child position in both widths.
        // Keep the following Details subtree at the same index across phases.
        let mut card = if header_cancel {
            let mut title_and_meter = column![heading].spacing(2).width(Length::Fill);
            if let Some((_, _, _, fraction)) = progress {
                title_and_meter = title_and_meter.push(
                    progress_bar(0.0..=1.0, fraction)
                        .girth(if wide { 8 } else { 6 })
                        .style(transfer_progress_style),
                );
            }
            let header = row![title_and_meter, cancel(!wide)].spacing(8);
            column![column![header, transfer_metadata()].spacing(8)].spacing(8)
        } else if status_first {
            column![column![heading, status_text()].spacing(8)].spacing(8)
        } else {
            column![column![heading, transfer_metadata()].spacing(8)].spacing(8)
        };
        card = card.push(
            responsive(move |size| {
                let width = size.width;
                // Complete can still carry a pending acknowledgment or cleanup caveat.
                // Keep the full status visible instead of replacing it with a success label.
                let mut status = if status_first {
                    column![transfer_metadata()]
                } else {
                    column![status_text()]
                }
                .spacing(8);
                if requested.is_some()
                    && let Some(reference) = reference.as_deref()
                {
                    status = status.push(transfer_reference(reference));
                }
                if let Some((bytes_label, _, percent, _)) = progress {
                    let bytes = format!(
                        "{bytes_label} · {} of {}",
                        human_size(transfer.offset),
                        human_size(transfer.size),
                    );
                    let (key, label) = if wide {
                        ("progress", format!("{bytes} · {percent}%"))
                    } else {
                        ("progress-bytes", bytes)
                    };
                    status = status.push(semantic_adapter::readable(
                        state,
                        &format!("{key}-{}", transfer.id),
                        label.clone(),
                        false,
                        text(label).size(12).wrapping(text::Wrapping::WordOrGlyph),
                    ));
                }
                if !receipt && let Some(path) = &transfer.destination {
                    status = status.push(
                        text(format!("Saved to {}", path.display()))
                            .size(13)
                            .wrapping(text::Wrapping::WordOrGlyph),
                    );
                }
                let mut actions = Vec::new();
                let mut action_keys = Vec::new();
                let mut push_action = |role, element| {
                    action_keys.push(crate::app::ManagementRowKey::Transfer(
                        state.epoch,
                        String::from(role),
                    ));
                    actions.push(element);
                };
                match transfer.phase {
                    Phase::Offered => {
                        push_action(
                            "accept",
                            control(
                                state,
                                owner,
                                &format!("accept-{}", transfer.id),
                                "Choose destination…",
                                ready.then(|| Action::Receive {
                                    id: transfer.id.clone(),
                                    resume: false,
                                }),
                                true,
                            ),
                        );
                        push_action(
                            "receive-resume",
                            control(
                                state,
                                owner,
                                &format!("receive-resume-{}", transfer.id),
                                "Resume partial file…",
                                ready.then(|| Action::Receive {
                                    id: transfer.id.clone(),
                                    resume: true,
                                }),
                                false,
                            ),
                        );
                        push_action(
                            "decline",
                            control(
                                state,
                                owner,
                                &format!("decline-{}", transfer.id),
                                "Decline",
                                ready.then(|| Action::Reject(transfer.id.clone())),
                                false,
                            ),
                        );
                    }
                    Phase::Interrupted | Phase::Failed if !transfer.incoming => {
                        push_action(
                            "resume",
                            control(
                                state,
                                owner,
                                &format!("resume-{}", transfer.id),
                                "Resume",
                                ready.then(|| Action::Resume(transfer.id.clone())),
                                false,
                            ),
                        );
                        push_action(
                            "cancel-failed",
                            control(
                                state,
                                owner,
                                &format!("cancel-failed-{}", transfer.id),
                                "Cancel transfer",
                                ready.then(|| Action::Cancel(transfer.id.clone())),
                                false,
                            ),
                        );
                    }
                    Phase::Waiting | Phase::Sending | Phase::Receiving | Phase::Failed
                        if !header_cancel =>
                    {
                        push_action("cancel", cancel(false));
                    }
                    _ => {}
                }
                push_action(
                    "details",
                    control(
                        state,
                        owner,
                        &format!("details-{}", transfer.id),
                        if state.expanded.contains(&transfer.id) {
                            "Hide details"
                        } else if receipt && transfer.destination.is_some() {
                            "Saved location and details"
                        } else {
                            "Transfer details"
                        },
                        Some(Action::ToggleDetails(transfer.id.clone())),
                        false,
                    ),
                );
                let only_details = actions.len() == 1;
                let action_row = iced::widget::Row::with_children(actions)
                    .spacing(8)
                    .wrap()
                    .vertical_spacing(8);
                let actions: Element<'a, Message> = Element::new(crate::app::ManagementRows {
                    account: state
                        .current
                        .as_ref()
                        .map(|context| context.account_id.as_str())
                        .unwrap_or(""),
                    tab: crate::app::Tab::Files,
                    keys: action_keys,
                    content: action_row.into(),
                });
                // Keep the active progress full-width. Only a passive status with one
                // Details control may share the row when the actual card offers room.
                let long_label = receipt && transfer.destination.is_some();
                let details_width = if long_label { 210.0 } else { 138.0 };
                let can_share = wide
                    && only_details
                    && progress.is_none()
                    && (receipt || transfer.destination.is_none());
                #[cfg(test)]
                let can_share = can_share && !state.stacked_history_fixture;
                let summary_width = width - details_width - 8.0;
                let width = if can_share && summary_width >= 350.0 {
                    Length::Fixed(summary_width)
                } else {
                    Length::Fill
                };
                row![status.width(width), actions]
                    .width(Length::Fill)
                    .spacing(8)
                    .wrap()
                    .vertical_spacing(8)
                    .into()
            })
            .height(Length::Shrink),
        );
        if state.expanded.contains(&transfer.id) {
            if transfer.phase == Phase::Complete
                && let Some(path) = &transfer.destination
            {
                card = card.push(
                    text(format!("Saved to {}", path.display()))
                        .size(13)
                        .wrapping(text::Wrapping::WordOrGlyph),
                );
            }
            card = card.push(
                text(format!("Transfer ID: {}", transfer.id))
                    .size(12)
                    .wrapping(text::Wrapping::Glyph),
            );
            card = card.push(text(format!("Exact size: {} bytes", transfer.size)).size(12));
            if let Some((account, device)) = requested {
                let label = requested_device_details(account, device);
                card = card.push(semantic_adapter::readable(
                    state,
                    &format!("requested-target-{}", transfer.id),
                    label.clone(),
                    false,
                    text(label).size(12).wrapping(text::Wrapping::Glyph),
                ));
            }
            if let Some(identity) = &transfer.peer_identity {
                card = card.push(
                    text(if transfer.incoming {
                        "Authenticated sender"
                    } else {
                        "Bound recipient"
                    })
                    .size(13),
                );
                card = card.push(
                    text(format!("Account\n{}", identity.account_id))
                        .size(12)
                        .wrapping(text::Wrapping::Glyph),
                );
                card = card.push(control(
                    state,
                    owner,
                    &format!("copy-account-{}", transfer.id),
                    "Copy account ID",
                    Some(Action::CopyIdentity {
                        id: transfer.id.clone(),
                        account: true,
                    }),
                    false,
                ));
                card = card.push(
                    text(format!("Device\n{}", identity.device_id))
                        .size(12)
                        .wrapping(text::Wrapping::Glyph),
                );
                card = card.push(control(
                    state,
                    owner,
                    &format!("copy-device-{}", transfer.id),
                    "Copy device ID",
                    Some(Action::CopyIdentity {
                        id: transfer.id.clone(),
                        account: false,
                    }),
                    false,
                ));
            } else {
                card = card.push(
                    text("The receiving device identity will appear after it accepts.").size(13),
                );
            }
        }
        history_keys.push(crate::app::ManagementRowKey::Transfer(
            state.epoch,
            transfer.id.clone(),
        ));
        history = history.push(semantic_adapter::group(
            state,
            &format!("transfer-{}", transfer.id),
            GroupRole::Group,
            format!(
                "{} {}",
                if transfer.incoming {
                    "Incoming file"
                } else {
                    "Outgoing file"
                },
                transfer.name
            ),
            container(card)
                .width(Length::Fill)
                .padding(16)
                .style(surface_style),
        ));
    }
    // Reuse exact-key child reconciliation so new offers anywhere in ID order do
    // not take the retained transfer's focus or pressed state. IDs stay opaque.
    let history: Element<'a, Message> = Element::new(crate::app::ManagementRows {
        account: state
            .current
            .as_ref()
            .map(|context| context.account_id.as_str())
            .unwrap_or(""),
        tab: crate::app::Tab::Files,
        keys: history_keys,
        content: history.width(Length::Fill).into(),
    });
    let content: Element<'a, Message> = if wide {
        row![content.width(360), history,].spacing(24).into()
    } else {
        column![content.width(Length::Fill), history]
            .spacing(if empty_setup { 16 } else { 8 })
            .into()
    };
    scrollable(content)
        // Reserve the actual scrollbar width plus a readable gap, as on Devices.
        .spacing(4)
        .id("file-transfers-body")
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn receive_continuity_order(state: &State) -> impl Iterator<Item = &core::Transfer> {
    let rows = &state.snapshot.transfers;
    let first_history = rows.partition_point(|row| row.incoming && row.phase == Phase::Offered);
    let (offers, history) = rows.split_at(first_history);
    let confirmed = state
        .confirmed_receive
        .as_deref()
        .filter(|_| state.current.is_some() && state.current == state.desired && !state.retiring)
        .and_then(|id| semantic_adapter::unique_transfer(state, id))
        .filter(|row| row.incoming && row.phase != Phase::Offered);
    offers.iter().chain(confirmed).chain(
        history
            .iter()
            .filter(move |row| !confirmed.is_some_and(|promoted| std::ptr::eq(promoted, *row))),
    )
}

fn send_picker_controls(
    state: &State,
    owner: &Accessibility,
    verify: Option<Element<'static, Message>>,
) -> Element<'static, Message> {
    let ready = state.ready();
    let mut controls = iced::widget::Row::new().spacing(8);
    if let Some(verify) = verify {
        controls = controls.push(verify);
    }
    controls
        .push(control(
            state,
            owner,
            "choose-file",
            "Choose files…",
            (ready && state.recipient.is_some()).then_some(Action::ChooseFile),
            true,
        ))
        .push(control(
            state,
            owner,
            "refresh",
            "Refresh recipients",
            ready.then_some(Action::Refresh),
            false,
        ))
        .wrap()
        .vertical_spacing(8)
        .into()
}

fn selected_identity(state: &State) -> Option<core::PeerIdentity> {
    use centeral_sdk::protocol::Target;
    let selected = state.recipient.as_ref()?;
    if !state.snapshot.recipients.contains(selected) {
        return None;
    }
    match &selected.target {
        Target::Device { device_id } => Some(core::PeerIdentity {
            account_id: state.current.as_ref()?.account_id.clone(),
            device_id: device_id.clone(),
        }),
        Target::AccountDevice {
            public_key,
            device_id,
        } => Some(core::PeerIdentity {
            account_id: public_key.clone(),
            device_id: device_id.clone(),
        }),
        _ => None,
    }
}

// Account context matches People; the full account/device pair remains in Verify.
fn recipient_display_label(recipient: &Recipient, full_name: bool) -> String {
    use centeral_sdk::protocol::Target;
    let mut label = if full_name {
        match &recipient.target {
            Target::Device { device_id } | Target::AccountDevice { device_id, .. } => {
                format!("{} · {}", recipient.name, short_identity(device_id))
            }
            _ => recipient.to_string(),
        }
    } else {
        recipient.to_string()
    };
    if let Target::AccountDevice { public_key, .. } = &recipient.target {
        label.push_str(&format!(" · Account {}", crate::app::short_key(public_key)));
    }
    label
}

// Offer IDs survive restoration; neither row position nor an absent timestamp is an attempt date.
fn repeated_transfer_reference(
    transfer: &core::Transfer,
    rows: &[core::Transfer],
) -> Option<String> {
    let ids: std::collections::BTreeSet<&str> = rows
        .iter()
        .filter(|other| {
            other.incoming == transfer.incoming
                && other.name == transfer.name
                && other.peer_identity == transfer.peer_identity
        })
        .map(|other| other.id.as_str())
        .collect();
    if ids.len() < 2 {
        return None;
    }
    let prefix: String = transfer.id.chars().take(8).collect();
    let reference = if transfer.id.chars().count() > 8
        && ids.iter().filter(|id| id.starts_with(&prefix)).count() == 1
    {
        format!("{prefix}…")
    } else {
        transfer.id.clone()
    };
    Some(format!("Transfer {reference}"))
}

#[cfg(test)]
pub(crate) fn assert_repeated_transfer_reference_fixture(state: &State) {
    let first = state.snapshot.transfers[0].clone();
    assert_eq!(
        repeated_transfer_reference(&first, std::slice::from_ref(&first)),
        None
    );
    let mut second = first.clone();
    second.id = "cc".repeat(16);
    let mut rows = vec![first.clone(), second.clone()];
    assert_eq!(
        repeated_transfer_reference(&second, &rows),
        Some("Transfer cccccccc…".into())
    );
    second.id = format!("{}{}", &first.id[..8], "d".repeat(24));
    rows[1] = second.clone();
    assert_eq!(
        repeated_transfer_reference(&first, &rows),
        Some(format!("Transfer {}", first.id))
    );
    assert_eq!(
        repeated_transfer_reference(&second, &rows),
        Some(format!("Transfer {}", second.id))
    );
    rows[1] = first.clone();
    assert_eq!(
        repeated_transfer_reference(&first, &rows),
        None,
        "duplicate identity is not another transfer"
    );
    for change in 0..3 {
        rows[1] = second.clone();
        match change {
            0 => rows[1].incoming = !first.incoming,
            1 => rows[1].name.push('!'),
            _ => rows[1].peer_identity.as_mut().unwrap().account_id.push('f'),
        }
        assert_eq!(repeated_transfer_reference(&first, &rows), None);
    }
    rows = vec![first.clone(), second];
    for row in &mut rows {
        row.peer_identity = None;
    }
    assert!(
        repeated_transfer_reference(&rows[0], &rows).is_some(),
        "unknown peer identity conservatively retains a discriminator, never infers identity"
    );
}

// The requested target is the saved offer intent. The authenticated peer may
// still be unknown, or may come from an earlier accepted attempt on resume.
fn waiting_requested_device(transfer: &core::Transfer) -> Option<(Option<&str>, &str)> {
    use centeral_sdk::protocol::Target;
    if transfer.incoming || transfer.phase != Phase::Waiting {
        return None;
    }
    match transfer.requested_target.as_ref()? {
        Target::Device { device_id } => Some((None, device_id)),
        Target::AccountDevice {
            public_key,
            device_id,
        } => Some((Some(public_key), device_id)),
        _ => None,
    }
}

// Preserve a compact discriminator for ordinary collisions. If both visible
// ends collide, the per-offer Details provide the exact value.
fn waiting_requested_label(device: &str, transfers: &[core::Transfer]) -> String {
    let short = short_identity(device);
    let collisions = || {
        transfers
            .iter()
            .filter_map(waiting_requested_device)
            .map(|(_, other)| other)
            .filter(|other| *other != device && short_identity(other) == short)
    };
    if collisions().next().is_none() {
        return format!("Requested device {short}");
    }
    fn ends(id: &str) -> Option<(&str, &str)> {
        Some((id.get(..6)?, id.get(id.len().checked_sub(6)?..)?))
    }
    if let Some((head, tail)) = ends(device)
        && collisions().all(|other| ends(other) != Some((head, tail)))
    {
        format!("Requested device {head}…{tail}")
    } else {
        "Requested device in Details".into()
    }
}

fn requested_device_details(account: Option<&str>, device: &str) -> String {
    let mut label = format!("Requested device ID: {device}");
    if let Some(account) = account {
        label.push_str(&format!("\nRequested account ID: {account}"));
    }
    label
}

fn short_identity(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}
pub(super) fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn control(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: &str,
    action: Option<Action>,
    primary: bool,
) -> Element<'static, Message> {
    control_with_visible_label(state, owner, key, label, label, action, primary)
}

fn control_with_visible_label(
    state: &State,
    owner: &Accessibility,
    key: &str,
    label: &str,
    visible_label: &str,
    action: Option<Action>,
    primary: bool,
) -> Element<'static, Message> {
    let selected_recipient = matches!(&action, Some(Action::ChooseRecipient(recipient))
        if state.recipient.as_ref() == Some(recipient));
    let metadata = match &action {
        Some(Action::OpenRecipients) | Some(Action::CloseRecipients) => {
            Metadata::menu(state.recipient_menu)
        }
        Some(Action::ChooseRecipient(_)) => Metadata::radio(selected_recipient),
        Some(Action::ToggleRecipientDetails) => Metadata::menu(state.recipient_details),
        Some(Action::ToggleDetails(id)) => Metadata::menu(state.expanded.contains(id)),
        _ => Metadata::button(),
    };
    let action = action.filter(|action| semantic_adapter::action_enabled(state, action));
    let message = action.map(|action| state.action(action));
    let label_text = text(visible_label.to_owned())
        .size(14)
        .wrapping(text::Wrapping::WordOrGlyph);
    let expanded = match key {
        "recipient" => Some(state.recipient_menu),
        "recipient-verify" => Some(state.recipient_details),
        _ => None,
    };
    let body: Element<'static, Message> = if let Some(expanded) = expanded {
        use iced::advanced::text::Renderer as _;
        let caret = if expanded {
            iced::Renderer::SCROLL_UP_ICON
        } else {
            iced::Renderer::SCROLL_DOWN_ICON
        };
        row![
            label_text.width(if key == "recipient" {
                Length::Fill
            } else {
                Length::Shrink
            }),
            text(caret.to_string())
                .font(iced::Renderer::ICON_FONT)
                .size(12),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center)
        .into()
    } else {
        label_text.into()
    };
    let empty_refresh = key == "refresh" && known_empty_recipient_setup(state);
    let paint_selected = selected_recipient && message.is_some();
    let mut button = button(body)
        .padding([9, 12])
        .on_press_maybe(message.clone())
        .style(move |theme, status| {
            if primary {
                primary_button_style(theme, status)
            } else if paint_selected {
                crate::app::people_selected_row_style(theme, status)
            } else if empty_refresh {
                secondary_link_style(theme, status)
            } else {
                subtle_button_style(theme, status)
            }
        });
    if key == "recipient" || (key.starts_with("recipient-") && key != "recipient-verify") {
        button = button.width(Length::Fill);
    }
    semantic_adapter::annotated(
        state,
        owner,
        key,
        label.to_owned(),
        message.as_ref(),
        metadata,
        keyboard::keyboard_control(
            semantic_adapter::control_id(state, key),
            message.clone(),
            button,
        ),
    )
}

#[cfg(test)]
pub(crate) fn pending_picker_fixture() -> (State, Message) {
    (
        State {
            pending: Some((4, Job::Picker)),
            epoch: 1,
            ..State::default()
        },
        Message::Picked {
            request: 4,
            epoch: 1,
            operation: PickOperation::Receive {
                id: "owned".into(),
                resume: false,
            },
            result: Ok(None),
        },
    )
}

// Project only a completed ordinary chooser request. Never launch an OS dialog.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn picker_completion_fixture(
    state: &mut State,
    receive: Option<&str>,
    failed: bool,
) -> (Message, &'static str) {
    let operation = match receive {
        Some(id) => PickOperation::Receive {
            id: id.into(),
            resume: false,
        },
        None => PickOperation::Send(state.recipient.clone().expect("selected fixture recipient")),
    };
    assert!(semantic_adapter::picker_operation_enabled(
        state, &operation
    ));
    let failure = managed_folder_picker::transfer_failure_fixture(receive.is_some());
    let request = state.next(Job::Picker).expect("fixture request identity");
    (
        Message::Picked {
            request,
            epoch: state.epoch,
            operation,
            result: if failed { Err(failure) } else { Ok(None) },
        },
        failure.message(),
    )
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn finish_send_parent_preparation_fixture(state: &State) -> Message {
    let (request, _) = state
        .send_picker_parent_request
        .as_ref()
        .expect("current parent preparation");
    assert_eq!(*request, state.sequence);
    assert!(
        state.pending.is_none(),
        "preparing the window parent must not admit a portal job"
    );
    Message::SendPickerReady {
        request: *request,
        epoch: state.epoch,
        recipient: state.recipient.clone().expect("captured fixture recipient"),
        parent: Ok(managed_folder_picker::inert_send_file_parent_fixture()),
    }
}

#[cfg(test)]
pub(crate) fn cancel_admitted_send_picker_fixture(state: &State) -> Message {
    let Some((request, Job::Picker)) = state.pending else {
        panic!("expected an admitted picker")
    };
    let recipient = state
        .recipient
        .clone()
        .expect("expected the admitted recipient");
    Message::Picked {
        request,
        epoch: state.epoch,
        operation: PickOperation::Send(recipient),
        result: Ok(None),
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn admitted_send_picker_result_fixture(state: &State, incomplete: bool) -> Message {
    let mut message = cancel_admitted_send_picker_fixture(state);
    let Message::Picked { result, .. } = &mut message else {
        unreachable!()
    };
    *result = if incomplete {
        Err(managed_folder_picker::incomplete_file_selection_fixture())
    } else {
        Ok(Some(PickerSelection::SendFiles(vec![
            "First field photograph.jpg".into(),
            "Second field photograph.jpg".into(),
        ])))
    };
    message
}

#[cfg(test)]
pub(crate) fn send_review_picker_fixture(state: &mut State) -> Message {
    let operation =
        PickOperation::Send(state.recipient.clone().expect("selected fixture recipient"));
    assert!(semantic_adapter::picker_operation_enabled(
        state, &operation
    ));
    let request = state.next(Job::Picker).expect("fixture request identity");
    Message::Picked {
        request,
        epoch: state.epoch,
        operation,
        result: Ok(Some(PickerSelection::SendFiles(vec![
            "First field photograph.jpg".into(),
            "Second field photograph.jpg".into(),
        ]))),
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn assert_picker_fencing_fixture(state: &mut State, receive: Option<&str>) {
    let recipients = state.snapshot.recipients.clone();
    let history = state.snapshot.transfers.clone();
    let selected = state.recipient.clone();
    let attempts = (0..3).flat_map(|invalidation| [(invalidation, false), (invalidation, true)]);
    for (invalidation, successful) in
        attempts.filter(|(_, successful)| receive.is_none() || !*successful)
    {
        let (mut message, _) = picker_completion_fixture(state, receive, true);
        if successful && let Message::Picked { result, .. } = &mut message {
            *result = Ok(Some(PickerSelection::SendFiles(vec![
                "stale photograph.jpg".into(),
            ])));
        }
        let pending = state.pending;
        let disclosed = state.recipient_details;
        assert!(state.send_selection.is_none());
        state.error = Some("Current feedback must survive an obsolete chooser".into());
        match invalidation {
            0 => {
                state.pending = Some((state.sequence + 1, Job::Picker));
            }
            1 => {
                state.epoch += 1;
            }
            2 => {
                if receive.is_some() {
                    state.snapshot.transfers.clear();
                } else {
                    state.snapshot.recipients.clear();
                }
            }
            _ => unreachable!(),
        }
        let _ = update(state, message);
        assert_eq!(
            state.error.as_deref(),
            Some("Current feedback must survive an obsolete chooser")
        );
        assert_eq!(state.recipient_details, disclosed);
        assert!(state.send_selection.is_none());
        if invalidation == 0 {
            assert_eq!(
                state.pending,
                Some((state.sequence + 1, Job::Picker)),
                "another request's pending owner must remain intact"
            );
            state.pending = pending;
            let operation = match receive {
                Some(id) => PickOperation::Receive {
                    id: id.into(),
                    resume: false,
                },
                None => PickOperation::Send(selected.clone().unwrap()),
            };
            let _ = update(
                state,
                Message::Picked {
                    request: pending.unwrap().0,
                    epoch: state.epoch,
                    operation,
                    result: Ok(None),
                },
            );
        } else {
            assert!(
                state.pending.is_none(),
                "obsolete exact owner drains without command work"
            );
        }
        if invalidation == 1 {
            state.epoch -= 1;
        }
        state.error = None;
        state.snapshot.recipients = recipients.clone();
        state.snapshot.transfers = history.clone();
        assert_eq!(state.recipient, selected);
        assert!(state.ready());
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn picker_fixture_is_idle(state: &State) -> bool {
    state.pending.is_none() && state.error.is_none() && state.ready()
}

#[cfg(test)]
pub(crate) fn cleanup_semantic_fixture(owned: bool, failed: bool) -> State {
    // Presentation-only retained ownership/error projection: no Engine, endpoint,
    // task, or permission capability is created, and no retry is dispatched.
    State {
        current: owned.then(|| Context {
            account_id: "ab".repeat(32),
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-cleanup-projection".into(),
            },
            config_dir: std::path::PathBuf::from("/unused/cleanup-projection"),
        }),
        retiring: owned,
        shutdown_error: failed.then(|| "Owned cleanup could not finish".into()),
        ..State::default()
    }
}
#[cfg(test)]
pub(crate) fn send_draft_fixture_snapshot(
    state: &State,
) -> Option<(Recipient, Option<Recipient>, Vec<PathBuf>, usize)> {
    let draft = state.send_selection.as_ref()?;
    Some((
        draft.recipient.clone(),
        state.recipient.clone(),
        draft.paths.clone(),
        draft.index,
    ))
}

#[cfg(test)]
pub(crate) fn operation_fixture_snapshot(state: &State) -> (u64, bool, usize) {
    (
        state.sequence,
        state.pending.is_some(),
        state.snapshot.transfers.len(),
    )
}
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn assert_error_return_focus_fixture(state: &mut State, receive: Option<&str>) {
    let origin = state
        .picker_error_origin
        .clone()
        .expect("typed current picker error");
    let error = state.error.clone();
    let context = state.current.clone();
    let selected = state.recipient.clone();
    let snapshot = state.snapshot.clone();
    let epoch = state.epoch;
    let revision = state.semantic_revision;
    let before = operation_fixture_snapshot(state);
    let original = state.action(Action::DismissError { revision });
    let expected = semantic_adapter::control_id(
        state,
        &receive
            .map(|id| format!("accept-{id}"))
            .unwrap_or_else(|| "choose-file".into()),
    );
    assert_eq!(error_return_focus(state), Some(expected));
    for issue in 0..5 {
        let admission = semantic_adapter::admission_state(state);
        match issue {
            0 => state.pending = Some((state.sequence + 1, Job::Command)),
            1 => state.desired.as_mut().unwrap().endpoint.port += 1,
            2 => {
                if let Some(id) = receive {
                    state
                        .snapshot
                        .transfers
                        .iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .name
                        .push('!');
                } else {
                    state.recipient = None;
                }
            }
            3 => {
                if let Some(id) = receive {
                    let duplicate = state
                        .snapshot
                        .transfers
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    state.snapshot.transfers.push(duplicate);
                } else {
                    state.snapshot.recipients.push(selected.clone().unwrap());
                }
            }
            4 => {
                state.error = Some("A later error must stay visible".into());
                state.picker_error_origin = None;
            }
            _ => unreachable!(),
        }
        semantic_adapter::invalidate_if_changed(state, admission);
        let later_error = state.error.clone();
        assert_eq!(update(state, original.clone()).units(), 0);
        assert_eq!(
            state.error, later_error,
            "queued Dismiss cannot clear a replacement view's error"
        );
        assert_eq!(
            error_return_focus(state),
            if issue < 2 {
                None
            } else {
                Some(semantic_adapter::control_id(state, "refresh"))
            },
            "obsolete picker origin never focuses a replacement offer or recipient"
        );
        state.current = context.clone();
        state.desired = context.clone();
        state.recipient = selected.clone();
        state.snapshot = snapshot.clone();
        state.pending = None;
        state.epoch = epoch;
        state.semantic_revision = revision;
        state.error = error.clone();
        state.picker_error_origin = Some(origin.clone());
        assert_eq!(operation_fixture_snapshot(state), before);
    }
    // Even an identical-looking offer after an intervening change cannot regain
    // the old origin: the admission revision is monotonic in ordinary reduction.
    state.semantic_revision += 1;
    assert_eq!(
        error_return_focus(state),
        Some(semantic_adapter::control_id(state, "refresh"))
    );
    assert_eq!(update(state, original).units(), 0);
    assert_eq!(state.error, error);
    state.semantic_revision = revision;
}
#[cfg(test)]
pub(crate) fn assert_incoming_review_fencing_fixture(state: &mut State) {
    let selection = incoming_review_selection(state).expect("current incoming offer");
    let history = state.snapshot.transfers.clone();
    let context = state.current.clone();
    let selected = state.recipient.clone();
    let before = operation_fixture_snapshot(state);
    let message = state.action(Action::ReviewIncoming(selection.clone()));
    for issue in 0..9 {
        match issue {
            0 => state.recipient_menu = true,
            1 => {
                state.pending = Some((state.sequence + 1, Job::Command));
                assert_eq!(
                    incoming_review_selection(state).as_ref(),
                    Some(&selection),
                    "refresh work retains the disabled shortcut's layout slot"
                );
            }
            2 => state.retiring = true,
            3 => state.epoch += 1,
            4 => {
                state.current.as_mut().unwrap().account_id.push('f');
                state.desired = state.current.clone();
            }
            5 => {
                state.current.as_mut().unwrap().generation += 1;
                state.desired = state.current.clone();
            }
            6 => state.desired.as_mut().unwrap().endpoint.port += 1,
            7 => {
                let duplicate = history
                    .iter()
                    .find(|row| row.id == selection.id)
                    .unwrap()
                    .clone();
                state.snapshot.transfers.push(duplicate);
            }
            8 => {
                // A changed offer and then an identical-looking replacement are
                // two admission revisions; the original click stays obsolete.
                project_history_fixture(state, |rows| {
                    rows.iter_mut()
                        .find(|row| row.id == selection.id)
                        .unwrap()
                        .name
                        .push('!');
                });
                project_history_fixture(state, |rows| *rows = history.clone());
            }
            _ => unreachable!(),
        }
        assert!(!semantic_adapter::action_enabled(
            state,
            &Action::ReviewIncoming(selection.clone())
        ));
        assert_eq!(
            update(state, message.clone()).units(),
            0,
            "obsolete review schedules no focus or picker"
        );
        state.recipient_menu = false;
        state.pending = None;
        state.retiring = false;
        state.epoch = selection.epoch;
        state.semantic_revision = selection.revision;
        state.current = context.clone();
        state.desired = context.clone();
        state.snapshot.transfers = history.clone();
        assert_eq!(state.recipient, selected);
        assert_eq!(operation_fixture_snapshot(state), before);
    }
    assert!(semantic_adapter::action_enabled(
        state,
        &Action::ReviewIncoming(selection)
    ));
}
#[cfg(test)]
pub(crate) fn recipient_fixture_control_id(state: &State, key: &str) -> String {
    semantic_adapter::control_id(state, key)
}
#[cfg(test)]
pub(crate) async fn empty_recipient_fixture(context: Context) -> Result<State, String> {
    // Presentation-only empty recipient snapshot over a genuine owned history
    // handle. Connection failure creates no worker/IPC; no backend-ready claim.
    let engine = Engine::connect_with(context.clone(), async {
        Err("Owned presentation fixture has no Provider connection".into())
    })
    .await?;
    Ok(State {
        desired: Some(context.clone()),
        current: Some(context),
        engine: Some(engine),
        epoch: 1,
        snapshot: Snapshot::default(),
        ..State::default()
    })
}
#[cfg(test)]
pub(crate) async fn finish_recipient_fixture(state: &State) -> Result<(), String> {
    let engine = state
        .engine
        .as_ref()
        .ok_or("Missing owned presentation engine")?;
    engine
        .shutdown_with(async { panic!("Empty presentation history must not request Provider IPC") })
        .await
}
#[cfg(test)]
pub(crate) fn project_recipient_fixture(state: &mut State, loading: bool, error: Option<String>) {
    let before = semantic_adapter::admission_state(state);
    state.snapshot.recipients_loading = loading;
    state.snapshot.error = error;
    semantic_adapter::invalidate_if_changed(state, before);
}

#[cfg(test)]
pub(crate) fn project_recipient_availability_fixture(state: &mut State, available: bool) {
    let before = semantic_adapter::admission_state(state);
    state.snapshot.recipients = if available {
        vec![Recipient {
            name: "Owned available device".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "cd".repeat(32),
            },
        }]
    } else {
        Vec::new()
    };
    semantic_adapter::invalidate_if_changed(state, before);
}

#[cfg(test)]
pub(crate) fn project_recipient_list_fixture(
    state: &mut State,
    project: impl FnOnce(&mut Vec<Recipient>),
) {
    let before = semantic_adapter::admission_state(state);
    project(&mut state.snapshot.recipients);
    semantic_adapter::invalidate_if_changed(state, before);
}

#[cfg(test)]
pub(crate) use super::transfers_core::{Phase as FixturePhase, Transfer as FixtureTransfer};

#[cfg(test)]
pub(crate) fn project_history_fixture(
    state: &mut State,
    project: impl FnOnce(&mut Vec<core::Transfer>),
) {
    let before = semantic_adapter::admission_state(state);
    project(&mut state.snapshot.transfers);
    state.snapshot.order_incoming_offers_first();
    semantic_adapter::invalidate_if_changed(state, before);
}

#[cfg(test)]
pub(crate) fn project_waiting_cancel_fixture(state: &mut State) {
    let before = semantic_adapter::admission_state(state);
    let recipient = Recipient {
        name: "Unnamed person".into(),
        target: centeral_sdk::protocol::Target::AccountDevice {
            public_key: format!("765133{}f29c", "0".repeat(54)),
            device_id: format!("0c47783ac978{}", "0".repeat(52)),
        },
    };
    state.recipient = Some(recipient.clone());
    state.snapshot.recipients = vec![recipient.clone()];
    state.snapshot.transfers = vec![core::Transfer {
        id: "11".repeat(16),
        name: "centeral-receive-compact-20261119-7b81df.txt".into(),
        peer: recipient.name,
        requested_target: None,
        peer_identity: None,
        size: 49153,
        offset: 0,
        incoming: false,
        locally_settled: false,
        phase: Phase::Waiting,
        detail: "Request queued. Waiting for the receiving device to accept".into(),
        destination: None,
    }];
    semantic_adapter::invalidate_if_changed(state, before);
}

#[cfg(test)]
pub(crate) async fn populated_recipient_fixture(context: Context) -> Result<State, String> {
    let saved_path = context
        .config_dir
        .join("received")
        .join("train-tickets.pdf");
    let mut state = empty_recipient_fixture(context).await?;
    // Explicit presentation projection only. The genuine empty history owner
    // creates no transfer, destination file, session, permission or Provider task.
    let identity = core::PeerIdentity {
        account_id: "bc".repeat(32),
        device_id: "de".repeat(32),
    };
    let recipient = Recipient {
        name: "Mira's travel laptop for photography projects".into(),
        target: centeral_sdk::protocol::Target::AccountDevice {
            public_key: identity.account_id.clone(),
            device_id: identity.device_id.clone(),
        },
    };
    let before = semantic_adapter::admission_state(&state);
    state.snapshot.recipients = vec![
        recipient.clone(),
        Recipient {
            name: "Studio desktop".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "ef".repeat(32),
            },
        },
    ];
    state.recipient = Some(recipient.clone());
    state.snapshot.transfers = vec![
        core::Transfer {
            id: "11".repeat(16),
            name: "Trip notes.md".into(),
            peer: recipient.name.clone(),
            requested_target: None,
            peer_identity: Some(identity.clone()),
            size: 8192,
            offset: 4096,
            incoming: false,
            locally_settled: false,
            phase: Phase::Sending,
            detail: "Sending file chunks".into(),
            destination: None,
        },
        core::Transfer {
            id: "22".repeat(16),
            name: "Train tickets.pdf".into(),
            peer: recipient.name,
            requested_target: None,
            peer_identity: Some(identity),
            size: 246784,
            offset: 246784,
            incoming: true,
            locally_settled: false,
            phase: Phase::Complete,
            detail:
                "Previously received and saved. This receipt does not resend or modify the file."
                    .into(),
            destination: Some(saved_path),
        },
    ];
    semantic_adapter::invalidate_if_changed(&mut state, before);
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn exhausted_view_identities_reject_stale_actions_and_join_original_engine() {
        use futures::StreamExt;
        for revision in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut context = context(1);
            context.config_dir = directory.path().into();
            let mut state = empty_recipient_fixture(context.clone()).await.unwrap();
            let task = if revision {
                state.semantic_revision = u64::MAX;
                let before = semantic_adapter::admission_state(&state);
                state.error = Some("changed admission".into());
                semantic_adapter::invalidate_if_changed(&mut state, before);
                let epoch = state.epoch;
                update(&mut state, Message::Tick(epoch))
            } else {
                state.epoch = u64::MAX;
                set_context(&mut state, None)
            };
            assert!(state.identity_exhausted);
            assert!(!state.ready() && !is_quiescent(&state));
            assert!(state.engine.is_some());
            assert!(!semantic_adapter::action_enabled(&state, &Action::Refresh));
            let mut outputs = iced_runtime::task::into_stream(task).expect("ordinary shutdown");
            let message = tokio::time::timeout(Duration::from_secs(5), outputs.next())
                .await
                .unwrap()
                .unwrap();
            let iced_runtime::Action::Output(message @ Message::Closed { result: Ok(()), .. }) =
                message
            else {
                panic!("original engine must return a successful shutdown receipt");
            };
            drop(update(&mut state, message));
            assert!(is_quiescent(&state));
            assert_eq!(set_context(&mut state, Some(context)).units(), 0);
            assert!(state.desired.is_none() && state.engine.is_none());
        }
    }

    #[tokio::test]
    async fn exhausted_request_ids_preserve_pending_receipt_and_original_owner() {
        use futures::StreamExt;
        let directory = tempfile::tempdir().unwrap();
        let mut context = context(1);
        context.config_dir = directory.path().into();
        let mut state = empty_recipient_fixture(context).await.unwrap();
        state.sequence = u64::MAX;
        state.pending = Some((17, Job::Command));
        assert_eq!(state.next(Job::Command), None);
        assert_eq!(state.sequence, u64::MAX);
        assert_eq!(state.pending, Some((17, Job::Command)));
        assert!(state.identity_exhausted && state.error.is_some());
        assert!(state.engine.is_some() && !is_quiescent(&state));
        drop(update(
            &mut state,
            Message::Closed {
                request: u64::MAX,
                owner: CloseIdentity::new(),
                result: Ok(()),
            },
        ));
        assert_eq!(state.pending, Some((17, Job::Command)));
        assert!(state.engine.is_some() && !is_quiescent(&state));
        let task = update(
            &mut state,
            Message::Completed {
                request: 17,
                result: Ok(core::CommandReceipt::Applied),
            },
        );
        let original_close = state
            .close_owner
            .clone()
            .expect("retained shutdown identity");
        let mut outputs =
            iced_runtime::task::into_stream(task).expect("normal shutdown after drain");
        let Some(iced_runtime::Action::Output(message @ Message::Closed { result: Ok(()), .. })) =
            tokio::time::timeout(Duration::from_secs(5), outputs.next())
                .await
                .unwrap()
        else {
            panic!("original engine shutdown must complete normally")
        };
        // Exercise an error/retry transition while keeping the older successful
        // callback alive. Even its identical numeric marker cannot close a retry.
        drop(update(
            &mut state,
            Message::Closed {
                request: u64::MAX,
                owner: original_close.clone(),
                result: Err("injected uncertain close reply".into()),
            },
        ));
        assert!(state.engine.is_some() && !is_quiescent(&state));
        let retry = retry_shutdown(&mut state);
        let retry_owner = state.close_owner.clone().expect("fresh retry ownership");
        assert!(!retry_owner.same(&original_close));
        drop(update(&mut state, message));
        assert!(state.close_owner.as_ref().unwrap().same(&retry_owner));
        assert!(state.engine.is_some() && !is_quiescent(&state));
        let mut outputs = iced_runtime::task::into_stream(retry).expect("normal retry");
        let Some(iced_runtime::Action::Output(message @ Message::Closed { result: Ok(()), .. })) =
            tokio::time::timeout(Duration::from_secs(5), outputs.next())
                .await
                .unwrap()
        else {
            panic!("normal retry must join its original engine")
        };
        drop(update(&mut state, message));
        assert!(is_quiescent(&state));
        assert_eq!(state.sequence, u64::MAX);
    }

    #[tokio::test]
    async fn incoming_offer_actions_open_picker_and_cancellation_preserves_offer() {
        let directory = tempfile::tempdir().unwrap();
        let mut context = context(1);
        context.config_dir = directory.path().to_path_buf();
        let mut state = empty_recipient_fixture(context).await.unwrap();
        let id = "33".repeat(16);
        project_history_fixture(&mut state, |rows| {
            rows.push(core::Transfer {
                id: id.clone(),
                name: "Notes.txt".into(),
                peer: "Laptop".into(),
                requested_target: None,
                peer_identity: None,
                size: 12,
                offset: 0,
                incoming: true,
                locally_settled: false,
                phase: Phase::Offered,
                detail: "Incoming file offer".into(),
                destination: None,
            });
        });
        assert!(state.ready());
        let original = operation_fixture_snapshot(&state);
        for resume in [false, true] {
            let action = Action::Receive {
                id: id.clone(),
                resume,
            };
            let operation = PickOperation::Receive {
                id: id.clone(),
                resume,
            };
            assert!(semantic_adapter::action_enabled(&state, &action));
            assert!(semantic_adapter::picker_operation_enabled(
                &state, &operation
            ));
            let message = state.action(action);
            assert!(update(&mut state, message).units() > 0);
            let (request, _) = state.pending.expect("picker scheduled");
            let epoch = state.epoch;
            let _ = update(
                &mut state,
                Message::Picked {
                    request,
                    epoch,
                    operation,
                    result: Ok(None),
                },
            );
            assert!(state.pending.is_none());
            assert_eq!(state.snapshot.transfers.len(), original.2);
            assert_eq!(state.snapshot.transfers[0].phase, Phase::Offered);
        }
        let selection = incoming_review_selection(&state).unwrap();
        assert!(semantic_adapter::action_enabled(
            &state,
            &Action::Reject(id.clone())
        ));
        assert!(semantic_adapter::action_enabled(
            &state,
            &Action::ToggleDetails(id)
        ));
        let before_review = operation_fixture_snapshot(&state);
        let review = Action::ReviewIncoming(selection);
        assert!(semantic_adapter::action_enabled(&state, &review));
        let message = state.action(review);
        assert!(update(&mut state, message).units() > 0);
        assert_eq!(operation_fixture_snapshot(&state), before_review);
        finish_recipient_fixture(&state).await.unwrap();
        drop(state);
        directory.close().unwrap();
    }

    #[tokio::test]
    async fn unavailable_startup_owner_blocks_logout_until_actual_shutdown_result() {
        let directory = std::env::temp_dir().join(format!(
            "centeral-files-recovery-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut context = context(1);
        context.config_dir = directory.clone();
        let engine = Engine::connect_with(context.clone(), async {
            Err("fixture Provider unavailable".into())
        })
        .await
        .unwrap();
        let mut state = State {
            desired: Some(context.clone()),
            current: Some(context),
            pending: Some((7, Job::Open)),
            ..State::default()
        };
        let _ = update(
            &mut state,
            Message::Opened {
                request: 7,
                result: Ok(engine.clone()),
            },
        );
        assert!(state.retiring);
        assert!(state.shutdown_error.is_some());
        assert!(!is_quiescent(&state));
        let _ = set_context(&mut state, None);
        assert!(!is_quiescent(&state));
        assert!(state.engine.is_some());
        let _ = retry_shutdown(&mut state);
        let (request, job) = state.pending.unwrap();
        assert_eq!(job, Job::Close);
        assert!(!is_quiescent(&state));
        // This fixture has no pending operation; core owner tests cover genuine
        // retained admissions. The lazy connection must not be polled here.
        let result = engine
            .shutdown_with(async { panic!("No Provider RPC required") })
            .await;
        assert!(result.is_ok());
        let owner = state.close_owner.clone().unwrap();
        let _ = update(
            &mut state,
            Message::Closed {
                request,
                owner,
                result,
            },
        );
        assert!(is_quiescent(&state));
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }
    fn context(generation: u64) -> Context {
        Context {
            account_id: "a".repeat(64),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 12345,
                token: "b".repeat(64),
            },
            config_dir: PathBuf::from("owned-test-profile"),
        }
    }
    #[test]
    fn stale_file_picker_cannot_queue_work_after_provider_replacement() {
        let mut state = State {
            desired: Some(context(1)),
            current: Some(context(1)),
            pending: Some((4, Job::Picker)),
            epoch: 1,
            ..State::default()
        };
        let _ = set_context(&mut state, Some(context(2)));
        let _ = update(
            &mut state,
            Message::Picked {
                request: 4,
                epoch: 1,
                operation: PickOperation::Send(Recipient {
                    name: "Own device".into(),
                    target: centeral_sdk::protocol::Target::Device {
                        device_id: "c".repeat(64),
                    },
                }),
                result: Ok(Some(PickerSelection::SendFiles(vec![PathBuf::from(
                    "private-file",
                )]))),
            },
        );
        assert_ne!(state.pending.map(|(_, job)| job), Some(Job::Command));
        #[cfg(target_os = "linux")]
        {
            state.pending = Some((5, Job::Picker));
            state.error = Some("Current account feedback".into());
            let _ = update(
                &mut state,
                Message::Picked {
                    request: 5,
                    epoch: 1,
                    operation: PickOperation::Send(Recipient {
                        name: "Old device".into(),
                        target: centeral_sdk::protocol::Target::Device {
                            device_id: "c".repeat(64),
                        },
                    }),
                    result: Err(managed_folder_picker::transfer_failure_fixture(false)),
                },
            );
            assert_eq!(state.error.as_deref(), Some("Current account feedback"));
            assert_ne!(state.pending.map(|(_, job)| job), Some(Job::Command));
        }
    }
    #[test]
    fn stale_actions_do_not_modify_new_account_selection() {
        let mut state = State {
            epoch: 8,
            ..State::default()
        };
        let _ = update(
            &mut state,
            Message::Action {
                epoch: 7,
                action: Action::ChooseRecipient(Recipient {
                    name: "Old account".into(),
                    target: centeral_sdk::protocol::Target::Account {
                        public_key: "d".repeat(64),
                    },
                }),
            },
        );
        assert!(state.recipient.is_none());
    }
    #[test]
    fn returning_to_same_context_does_not_revive_a_retiring_owner() {
        let mut state = State {
            desired: Some(context(1)),
            current: Some(context(1)),
            pending: Some((9, Job::Command)),
            ..State::default()
        };
        let _ = set_context(&mut state, None);
        let _ = set_context(&mut state, Some(context(1)));
        assert_eq!(state.current, state.desired);
        assert!(state.retiring);
        assert!(!state.ready());
        assert_eq!(state.pending, Some((9, Job::Command)));
    }
}

#[cfg(test)]
mod recipient_navigation_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn send_picker_requires_the_current_window_resolution() {
        let directory = tempfile::tempdir().unwrap();
        let context = Context {
            account_id: "ab".repeat(32),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-recipient-fixture".into(),
            },
            config_dir: directory.path().into(),
        };
        let mut state = empty_recipient_fixture(context).await.unwrap();
        let recipient = Recipient {
            name: "Owned device".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "cd".repeat(32),
            },
        };
        state.recipient = Some(recipient.clone());
        state.snapshot.recipients.push(recipient.clone());
        let choose = state.action(Action::ChooseFile);
        let picker = update(&mut state, choose.clone());
        let stale = state
            .send_picker_parent_request
            .as_ref()
            .expect("window resolution requested")
            .0;
        assert!(state.pending.is_none());
        assert!(picker.units() > 0);
        retire_device_picker_cancel_focus(&mut state);
        let epoch = state.epoch;
        let ready = |request| Message::SendPickerReady {
            request,
            epoch,
            recipient: recipient.clone(),
            parent: Err(managed_folder_picker::file_parent_failure()),
        };
        assert_eq!(update(&mut state, ready(stale)).units(), 0);
        assert!(state.error.is_none() && state.pending.is_none());
        drop(update(&mut state, choose));
        let current = state
            .send_picker_parent_request
            .as_ref()
            .expect("replacement window resolution requested")
            .0;
        assert_ne!(stale, current);
        assert_eq!(update(&mut state, ready(stale)).units(), 0);
        let failure = update(&mut state, ready(current));
        assert!(failure.units() > 0);
        assert!(state.pending.is_none() && state.send_selection.is_none());
        assert_eq!(
            state.error.as_deref(),
            Some(managed_folder_picker::file_parent_failure().message())
        );
        assert_eq!(update(&mut state, ready(current)).units(), 0);
        finish_recipient_fixture(&state).await.unwrap();
        drop(state);
        directory.close().unwrap();
    }

    #[tokio::test]
    async fn multiple_picker_reviews_without_sending_and_stops_after_an_ambiguous_offer() {
        let directory = tempfile::tempdir().unwrap();
        let context = Context {
            account_id: "ab".repeat(32),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-recipient-fixture".into(),
            },
            config_dir: directory.path().into(),
        };
        let mut state = empty_recipient_fixture(context).await.unwrap();
        let recipient = Recipient {
            name: "Owned device".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "cd".repeat(32),
            },
        };
        state.recipient = Some(recipient.clone());
        state.snapshot.recipients.push(recipient.clone());
        let epoch = state.epoch;
        let cancelled = state.next(Job::Picker).expect("fixture request identity");
        drop(update(
            &mut state,
            Message::Picked {
                request: cancelled,
                epoch,
                operation: PickOperation::Send(recipient.clone()),
                result: Ok(None),
            },
        ));
        assert!(state.pending.is_none() && state.send_selection.is_none());
        let single = state.next(Job::Picker).expect("fixture request identity");
        drop(update(
            &mut state,
            Message::Picked {
                request: single,
                epoch,
                operation: PickOperation::Send(recipient.clone()),
                result: Ok(Some(PickerSelection::SendFiles(vec!["only.txt".into()]))),
            },
        ));
        assert!(state.pending.is_none());
        assert!(semantic_adapter::action_enabled(
            &state,
            &Action::SendReviewedFile {
                selection: single,
                index: 0
            }
        ));
        let message = state.action(Action::DiscardFileSelection(single));
        drop(update(&mut state, message));
        assert!(state.pending.is_none() && state.send_selection.is_none());
        let request = state.next(Job::Picker).expect("fixture request identity");
        drop(update(
            &mut state,
            Message::Picked {
                request,
                epoch,
                operation: PickOperation::Send(recipient.clone()),
                result: Ok(Some(PickerSelection::SendFiles(vec![
                    "one.txt".into(),
                    "two.txt".into(),
                    "three.txt".into(),
                ]))),
            },
        ));
        assert!(
            state.pending.is_none(),
            "picker completion only stages a review"
        );
        let first = Action::SendReviewedFile {
            selection: request,
            index: 0,
        };
        assert!(semantic_adapter::action_enabled(&state, &first));
        assert!(!semantic_adapter::action_enabled(
            &state,
            &Action::ChooseFile
        ));
        state.recipient = None;
        assert!(!semantic_adapter::action_enabled(&state, &first));
        let foreign = Recipient {
            name: recipient.name.clone(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "de".repeat(32),
            },
        };
        state.snapshot.recipients.push(foreign.clone());
        state.recipient = Some(foreign);
        assert!(
            !semantic_adapter::action_enabled(&state, &first),
            "similar name cannot replace exact target"
        );
        let renamed = Recipient {
            name: "Renamed device".into(),
            ..recipient
        };
        state.snapshot.recipients[0] = renamed.clone();
        state.recipient = Some(renamed.clone());
        assert!(
            semantic_adapter::action_enabled(&state, &first),
            "rename preserves exact target"
        );
        let message = state.action(first.clone());
        drop(update(&mut state, message));
        let (offer, Job::Command) = state.pending.unwrap() else {
            panic!("expected Send command")
        };
        // The task is dropped before execution. Exercise only its result reducer.
        drop(update(
            &mut state,
            Message::Completed {
                request: offer,
                result: Ok(core::CommandReceipt::OfferStarted {
                    id: "owned-first-offer".into(),
                }),
            },
        ));
        assert!(
            state.pending.is_none(),
            "an offer must not send the next file"
        );
        assert!(!semantic_adapter::action_enabled(&state, &first));
        // Completed refreshes from the dormant Engine. Project the owned recipient
        // again before testing the real outgoing-history admission conditions.
        assert!(state.snapshot.recipients.is_empty());
        state.snapshot.recipients = vec![renamed];
        let second = Action::SendReviewedFile {
            selection: request,
            index: 1,
        };
        assert!(
            !semantic_adapter::action_enabled(&state, &second),
            "offer receipt is not completion"
        );
        state.snapshot.transfers = vec![core::Transfer {
            id: "other-completed-offer".into(),
            name: "one.txt".into(),
            peer: "Owned device".into(),
            requested_target: None,
            peer_identity: None,
            size: 5,
            offset: 5,
            incoming: false,
            locally_settled: true,
            phase: Phase::Complete,
            destination: None,
            detail: String::new(),
        }];
        assert!(
            !semantic_adapter::action_enabled(&state, &second),
            "another completed row cannot unlock this draft"
        );
        state.snapshot.transfers[0].id = "owned-first-offer".into();
        state.snapshot.transfers[0].locally_settled = false;
        assert!(
            !semantic_adapter::action_enabled(&state, &second),
            "saved content with unresolved cleanup must stop the batch"
        );
        state.snapshot.transfers[0].locally_settled = true;
        assert!(semantic_adapter::action_enabled(&state, &second));
        let message = state.action(second.clone());
        drop(update(&mut state, message));
        let (offer, Job::Command) = state.pending.unwrap() else {
            panic!("expected Send command")
        };
        drop(update(
            &mut state,
            Message::Completed {
                request: offer,
                result: Err("ambiguous offer".into()),
            },
        ));
        assert_eq!(state.send_selection.as_ref().unwrap().index, 1);
        assert!(!semantic_adapter::action_enabled(&state, &second));
        let message = state.action(Action::DiscardFileSelection(request));
        drop(update(&mut state, message));
        assert!(state.send_selection.is_none());
        assert!(
            state.pending.is_none(),
            "discard must never cancel an earlier offer"
        );
        finish_recipient_fixture(&state).await.unwrap();
    }

    #[tokio::test]
    async fn empty_recipient_navigation_rejects_stale_context_and_busy_or_replaced_state() {
        let directory = tempfile::tempdir().unwrap();
        let context = Context {
            account_id: "ab".repeat(32),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-recipient-fixture".into(),
            },
            config_dir: directory.path().into(),
        };
        let mut state = empty_recipient_fixture(context.clone()).await.unwrap();
        let context_current = navigation_context_current(&state, &context);
        let mut changed_endpoint = context.clone();
        changed_endpoint.endpoint.port += 1;
        let foreign_context_rejected = !navigation_context_current(&state, &changed_endpoint);
        let devices = state.action(Action::OpenDevices);
        let people = state.action(Action::OpenPeople);
        let valid = [
            navigation_target(&state, &devices),
            navigation_target(&state, &people),
        ];
        let mut rejected = Vec::new();
        state.recipient_menu = true;
        rejected.push(navigation_target(&state, &devices).is_none());
        state.recipient_menu = false;
        state.pending = Some((1, Job::Picker));
        rejected.push(navigation_target(&state, &people).is_none());
        state.pending = None;
        state.retiring = true;
        rejected.push(navigation_target(&state, &devices).is_none());
        state.retiring = false;
        state.epoch += 1;
        rejected.push(navigation_target(&state, &people).is_none());
        state.epoch -= 1;
        let mut replacement = context.clone();
        replacement.generation += 1;
        state.desired = Some(replacement);
        rejected.push(navigation_target(&state, &devices).is_none());
        state.desired = Some(context.clone());
        state.snapshot.recipients.push(Recipient {
            name: "Owned synthetic device".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "cd".repeat(32),
            },
        });
        rejected.push(navigation_target(&state, &people).is_none());
        state.snapshot.recipients.clear();
        let picker_disabled = !semantic_adapter::action_enabled(&state, &Action::ChooseFile);
        let device_id = "cd".repeat(32);
        let recipient = Recipient {
            name: "Owned device".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: device_id.clone(),
            },
        };
        state.snapshot.recipients.push(recipient.clone());
        let selection = prepare_device_recipient(&state, &context, &device_id).unwrap();
        let before = operation_fixture_snapshot(&state);
        let mut device_rejections = Vec::new();
        for issue in 0..10 {
            match issue {
                0 => state.epoch += 1,
                1 => state.semantic_revision += 1,
                2 => state.pending = Some((4, Job::Picker)),
                3 => state.retiring = true,
                4 => state.snapshot.recipients_loading = true,
                5 => state.snapshot.recipients.push(recipient.clone()),
                6 => state.snapshot.recipients.clear(),
                7 => state.desired = Some(changed_endpoint.clone()),
                8 => state.error = Some("Picker recovery needs attention".into()),
                9 => {
                    drop(review_files(
                        &mut state,
                        99,
                        recipient.clone(),
                        vec!["retained.txt".into()],
                    ));
                }
                _ => unreachable!(),
            }
            device_rejections.push(
                !select_device_recipient(&mut state, &context, &selection)
                    && state.recipient.is_none(),
            );
            state.epoch = selection.epoch;
            state.semantic_revision = selection.revision;
            if issue == 9 {
                assert_eq!(
                    state.send_selection.as_ref().unwrap().paths,
                    [PathBuf::from("retained.txt")]
                );
            }
            state.send_selection = None;
            state.error = None;
            state.pending = None;
            state.retiring = false;
            state.snapshot.recipients_loading = false;
            state.snapshot.recipients = vec![recipient.clone()];
            state.desired = Some(context.clone());
        }
        // A similarly named account/device route cannot substitute an own-device target.
        state.snapshot.recipients = vec![Recipient {
            name: recipient.name.clone(),
            target: centeral_sdk::protocol::Target::AccountDevice {
                public_key: context.account_id.clone(),
                device_id: device_id.clone(),
            },
        }];
        device_rejections.push(!select_device_recipient(&mut state, &context, &selection));
        state.snapshot.recipients = vec![recipient.clone()];
        state.snapshot.error = Some("Recipient refresh failed once".into());
        assert!(prepare_device_recipient(&state, &context, &device_id).is_none());
        let dismiss = state.action(Action::DismissError {
            revision: state.semantic_revision,
        });
        drop(update(&mut state, dismiss));
        assert_eq!(state.dismissed_error, state.snapshot.error);
        let selection = prepare_device_recipient(&state, &context, &device_id)
            .expect("dismissed snapshot warning must not block the shortcut");
        let selected = select_device_recipient(&mut state, &context, &selection);
        let selected_exactly = state.recipient.as_ref() == Some(&recipient);
        let no_operation = operation_fixture_snapshot(&state) == before;
        finish_recipient_fixture(&state).await.unwrap();
        assert!(selected && selected_exactly && no_operation);
        assert!(device_rejections.into_iter().all(|rejected| rejected));
        assert_eq!(
            valid,
            [
                Some(NavigationTarget::Devices),
                Some(NavigationTarget::People)
            ]
        );
        assert!(context_current && foreign_context_rejected);
        assert!(rejected.into_iter().all(|rejected| rejected));
        assert!(
            picker_disabled,
            "navigation never substitutes a specific recipient"
        );
    }

    #[tokio::test]
    async fn empty_recipient_assistive_navigation_rejects_loading_error_and_aba() {
        let directory = tempfile::tempdir().unwrap();
        let context = Context {
            account_id: "ab".repeat(32),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-owned-recipient-fixture".into(),
            },
            config_dir: directory.path().into(),
        };
        let mut state = empty_recipient_fixture(context).await.unwrap();
        let message = state.action(Action::OpenPeople);
        let target = semantic_adapter::control_target(&state, &message).unwrap();
        assert!(known_empty_recipient_setup(&state));
        state.recipient = Some(Recipient {
            name: "Retained selected device".into(),
            target: centeral_sdk::protocol::Target::Device {
                device_id: "cd".repeat(32),
            },
        });
        assert!(
            !known_empty_recipient_setup(&state),
            "A stale selection keeps its original recovery presentation"
        );
        state.recipient = None;
        state.recipient_menu = true;
        assert!(
            !known_empty_recipient_setup(&state),
            "An already-open menu keeps its Close action"
        );
        state.recipient_menu = false;
        state.error = Some("File chooser needs attention".into());
        assert!(!known_empty_recipient_setup(&state));
        state.error = None;
        state.shutdown_error = Some("Cleanup needs attention".into());
        assert!(!known_empty_recipient_setup(&state));
        state.shutdown_error = None;
        project_recipient_fixture(&mut state, true, None);
        assert!(!known_empty_recipient_setup(&state));
        let loading_rejected = navigation_target(&state, &message).is_none()
            && resolve_semantic(&state, target.clone()).is_none();
        project_recipient_fixture(
            &mut state,
            false,
            Some("Owned recipient lookup failed".into()),
        );
        let error_rejected = navigation_target(&state, &message).is_none();
        assert!(!known_empty_recipient_setup(&state));
        project_recipient_fixture(&mut state, false, None);
        assert!(known_empty_recipient_setup(&state));
        let aba_rejected = resolve_semantic(&state, target).is_none();
        let current = semantic_adapter::control_target(&state, &message).unwrap();
        let current_resolves = resolve_semantic(&state, current).is_some();
        finish_recipient_fixture(&state).await.unwrap();
        assert!(loading_rejected && error_rejected && aba_rejected && current_resolves);
    }
}
